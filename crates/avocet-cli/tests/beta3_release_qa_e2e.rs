//! Week 48 (`v0.1.0-beta.3`) Release 6 gate: Phase 3 integrated regression through the shipped
//! `avocet` binary.
//!
//! The per-crate suites test each Phase 3 feature in isolation. This suite drives the CLI and
//! the stdio MCP server the way a user or an AI agent does, against the Release 6 gates in
//! `docs/milestone.md`:
//!
//! 1. Wrapper-free C (`sqlite3.h`) and Python (NumPy, PyTorch DLPack) calls under `avocet test`,
//!    `avocet run`, and `avocet run --release`.
//! 2. A Fat Binary run with CPU fallback whose `AVOCET_HAL_TRACE=1` output feeds MCP
//!    `avocet_profile_hal`.
//! 3. `E6010` / `E6022` / `W6030` / `E5010` AI-JSON diagnostics: every diagnostic carries a patch,
//!    and the self-healing loop (`avocet_check` → `avocet_apply_patch`) applies every safe patch.
//!
//! Host-dependent checks skip with a message when their dependency is missing:
//! - SQLite: `AVOCET_TEST_SQLITE_INCLUDE` (+ `AVOCET_TEST_SQLITE_LIB`), else the Windows SDK's
//!   `winsqlite3.h`.
//! - Python: `AVOCET_PYTHON`, else `python3` / `python`, with NumPy (and PyTorch for DLPack).

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio};

use serde_json::{Value, json};

mod support;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate lives under <root>/crates/avocet-cli")
        .to_path_buf()
}

fn avocet() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_avocet"));
    command.current_dir(workspace_root());
    command
}

fn stdout_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n")
}

fn assert_success(output: &Output, what: &str) {
    assert!(
        output.status.success(),
        "{what} failed ({:?})\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Runs `avocet test`, `avocet run`, and `avocet run --release` on one example and returns the
/// two `run` outputs, which must agree.
fn run_all_modes(example: &str, extra: &[&str], env: &[(&str, &str)]) -> String {
    let invoke = |args: &[&str]| {
        let mut command = avocet();
        command.args(args).arg(example).args(extra);
        for (key, value) in env {
            command.env(key, value);
        }
        command.output().expect("spawn avocet")
    };
    let test = invoke(&["test"]);
    assert_success(&test, &format!("avocet test {example}"));
    let summary = stdout_of(&test);
    assert!(
        summary.contains("test result: ok.") && summary.contains(" 0 failed"),
        "{summary}"
    );

    let debug = invoke(&["run"]);
    assert_success(&debug, &format!("avocet run {example}"));
    let release = invoke(&["run", "--release"]);
    assert_success(&release, &format!("avocet run --release {example}"));
    assert_eq!(
        stdout_of(&debug),
        stdout_of(&release),
        "Debug (Cranelift) and Release (MLIR/LLVM) builds of {example} disagree"
    );
    stdout_of(&debug)
}

// ---------------------------------------------------------------------------------------------
// MCP over stdio
// ---------------------------------------------------------------------------------------------

struct Mcp {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Mcp {
    fn start(env: &[(&str, &Path)]) -> Mcp {
        let mut command = avocet();
        command
            .args(["mcp", "--transport", "stdio"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        for (key, value) in env {
            command.env(key, value);
        }
        let mut child = command.spawn().expect("spawn `avocet mcp`");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut mcp = Mcp {
            child,
            stdin,
            stdout,
            next_id: 1,
        };
        let init = mcp.request(
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "beta3-release-gate", "version": "1.0" }
            }),
        );
        assert_eq!(
            init["result"]["serverInfo"]["version"],
            env!("CARGO_PKG_VERSION")
        );
        mcp.notify("notifications/initialized");
        mcp
    }

    fn notify(&mut self, method: &str) {
        let msg = json!({ "jsonrpc": "2.0", "method": method });
        writeln!(self.stdin, "{msg}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(self.stdin, "{msg}").unwrap();
        self.stdin.flush().unwrap();
        let mut line = String::new();
        assert!(
            self.stdout.read_line(&mut line).unwrap() > 0,
            "`avocet mcp` closed stdout while answering {method}"
        );
        let response: Value = serde_json::from_str(&line).expect("JSON-RPC response");
        assert_eq!(response["id"], id, "{response}");
        response
    }

    /// Calls a tool and returns its JSON payload; panics on a tool error.
    fn tool(&mut self, name: &str, arguments: Value) -> Value {
        let response = self.request(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        );
        let result = &response["result"];
        assert_eq!(result["isError"], false, "{name}: {response}");
        let text = result["content"][0]["text"].as_str().expect("text content");
        serde_json::from_str(text).unwrap_or_else(|_| panic!("{name} returned non-JSON: {text}"))
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---------------------------------------------------------------------------------------------
// Host dependencies
// ---------------------------------------------------------------------------------------------

/// The directory holding `sqlite3.h` and the library to link, or `None` without SQLite headers.
fn system_sqlite() -> Option<(PathBuf, String)> {
    let lib = std::env::var("AVOCET_TEST_SQLITE_LIB").ok();
    if let Ok(dir) = std::env::var("AVOCET_TEST_SQLITE_INCLUDE") {
        return Some((PathBuf::from(dir), lib.unwrap_or_else(|| "sqlite3".into())));
    }
    let sdk = Path::new(r"C:\Program Files (x86)\Windows Kits\10\Include");
    let mut versions: Vec<PathBuf> = fs::read_dir(sdk)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    versions.sort();
    let header = versions
        .into_iter()
        .rev()
        .map(|v| v.join("um").join("winsqlite").join("winsqlite3.h"))
        .find(|p| p.is_file())?;
    let dir = std::env::temp_dir().join(format!("avocet_beta3_sqlite_{}", std::process::id()));
    fs::create_dir_all(&dir).ok()?;
    fs::copy(&header, dir.join("sqlite3.h")).ok()?;
    Some((dir, lib.unwrap_or_else(|| "winsqlite3".into())))
}

/// The first host interpreter that can import every module, as the runtime probes them.
fn python_with(modules: &[&str]) -> Option<String> {
    let candidates = std::env::var("AVOCET_PYTHON")
        .ok()
        .into_iter()
        .chain(["python3".to_string(), "python".to_string()]);
    let script = format!("import {}", modules.join(", "));
    for python in candidates {
        let ok = Command::new(&python)
            .args(["-c", &script])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            return Some(python);
        }
    }
    support::missing_dependency(&format!(
        "no Python interpreter with {} (set AVOCET_PYTHON)",
        modules.join(", ")
    ));
    None
}

// ---------------------------------------------------------------------------------------------
// Release 6 artifacts
// ---------------------------------------------------------------------------------------------

fn front_matter(text: &str) -> BTreeMap<String, String> {
    text.split("---")
        .nth(1)
        .expect("spec front matter")
        .lines()
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect()
}

#[test]
fn release6_artifacts_and_served_spec_are_synced() {
    let root = workspace_root();
    // Pinned to the release this gate shipped; later releases keep the beta.3 artifacts.
    let version = "0.1.0-beta.3";
    let tag = format!("v{version}");

    let spec = fs::read_to_string(root.join("docs/spec/avocet-spec.md")).unwrap();
    let spec_ko = fs::read_to_string(root.join("docs/spec/avocet-spec.ko.md")).unwrap();
    let (en, ko) = (front_matter(&spec), front_matter(&spec_ko));
    assert_eq!(
        Some(en["spec_version"].as_str()),
        ko["spec_version"].strip_suffix("-ko"),
        "the Korean spec must track the English spec version"
    );
    assert_eq!(en["phase3b_release"], tag);
    assert_eq!(ko["phase3b_release"], tag);

    let report_rel = format!("docs/reports/phase3b-{tag}.md");
    let report = fs::read_to_string(root.join(&report_rel)).expect("Phase 3B report");
    assert!(report.contains(&tag));
    // The report pins the spec shipped with the release (`v0.4.7`); later 0.4.x patch
    // revisions of the spec keep the same minor version.
    assert!(
        report.contains("**Language spec**: `v0.4."),
        "{report_rel} must name a v0.4.x language spec"
    );
    assert!(report.contains("beta3_release_qa_e2e"));
    assert!(
        fs::read_to_string(root.join("README.md"))
            .unwrap()
            .contains(&report_rel)
    );
    let changelog = fs::read_to_string(root.join("CHANGELOG.md")).unwrap();
    assert!(changelog.contains(&format!("## [{version}]")));

    // `avocet mcp` serves the same compact spec that ships in the repository.
    let mut mcp = Mcp::start(&[]);
    let served = mcp.request("resources/read", json!({ "uri": "avocet://spec/compact" }));
    let text = served["result"]["contents"][0]["text"].as_str().unwrap();
    assert_eq!(front_matter(text)["spec_version"], en["spec_version"]);
}

// ---------------------------------------------------------------------------------------------
// Gate 1 — wrapper-free C and Python FFI
// ---------------------------------------------------------------------------------------------

#[test]
fn c_ffi_libc_fixture_passes_under_the_cli_jit() {
    let out = avocet()
        .args([
            "test",
            "tests/ui/pass/jit_ffi_libc.avo",
            "-I",
            "tests/ui/include",
        ])
        .output()
        .unwrap();
    assert_success(&out, "avocet test jit_ffi_libc.avo");
    assert!(
        stdout_of(&out).contains("6 passed; 0 failed"),
        "{}",
        stdout_of(&out)
    );
}

#[test]
fn c_ffi_sqlite_runs_without_wrappers_in_every_build_mode() {
    let Some((include, lib)) = system_sqlite() else {
        support::missing_dependency("no sqlite3.h (set AVOCET_TEST_SQLITE_INCLUDE)");
        return;
    };
    let include_arg = include.to_string_lossy().into_owned();
    let stdout = run_all_modes(
        "docs/examples/ffi/sqlite_query.avo",
        &["-I", &include_arg, "-l", &lib],
        &[],
    );
    let lines: Vec<&str> = stdout.lines().collect();
    assert!(lines[0].starts_with("sqlite 3."), "{stdout}");
    assert_eq!(&lines[1..], ["total score = 100", "best player = grace"]);

    // An agent can look the same C symbol up without reading the header.
    let mut mcp = Mcp::start(&[("AVOCET_C_INCLUDE_PATH", &include)]);
    let symbol = mcp.tool(
        "avocet_query_symbol",
        json!({ "query": "c:sqlite3.h:sqlite3_open" }),
    );
    let rendered = symbol.to_string();
    assert!(rendered.contains("sqlite3_open"), "{rendered}");
    assert!(
        rendered.contains("sqlite3_close"),
        "paired release: {rendered}"
    );
}

#[test]
fn python_ffi_numpy_zero_copy_runs_in_every_build_mode() {
    let Some(python) = python_with(&["numpy"]) else {
        return;
    };
    let stdout = run_all_modes(
        "docs/examples/ffi/numpy_normalize.avo",
        &[],
        &[("AVOCET_PYTHON", &python)],
    );
    let lines: Vec<&str> = stdout.lines().collect();
    assert!(lines[0].starts_with("python 3."), "{stdout}");
    assert_eq!(
        &lines[1..],
        ["8", "-1.5", "-0.5", "-0.5", "-0.5", "0", "0", "1", "2"]
    );
}

#[test]
fn python_ffi_writable_snapshot_runs_in_every_build_mode() {
    let Some(python) = python_with(&["operator"]) else {
        return;
    };
    let stdout = run_all_modes(
        "docs/examples/ffi/writable_buffer.avo",
        &[],
        &[("AVOCET_PYTHON", &python)],
    );
    assert_eq!(stdout.trim(), "writable snapshot passed");
}

#[test]
fn python_ffi_torch_dlpack_round_trips_on_the_cpu_backend() {
    let Some(python) = python_with(&["numpy", "torch"]) else {
        return;
    };
    let stdout = run_all_modes(
        "docs/examples/ffi/torch_dlpack.avo",
        &[],
        &[("AVOCET_PYTHON", &python), ("AVOCET_BACKEND", "cpu")],
    );
    assert_eq!(stdout.trim(), "DLPack GELU round-trip passed");
}

// ---------------------------------------------------------------------------------------------
// Gate 2 — Fat Binary CPU fallback observed through the HAL trace and MCP
// ---------------------------------------------------------------------------------------------

#[test]
fn fat_binary_cpu_fallback_trace_feeds_mcp_profile_hal() {
    let run = avocet()
        .args(["run", "--fat", "docs/examples/gpu/scale_add.avo"])
        .env("AVOCET_BACKEND", "cpu")
        .env("AVOCET_HAL_TRACE", "1")
        .output()
        .unwrap();
    assert_success(&run, "avocet run --fat scale_add.avo");
    assert_eq!(stdout_of(&run), "4\n2.5\n4.5\n6.5\n8.5\n".repeat(3));

    let trace = String::from_utf8_lossy(&run.stderr).into_owned();
    let mut mcp = Mcp::start(&[]);
    let profile = mcp.tool("avocet_profile_hal", json!({ "trace": trace }));
    assert_eq!(profile["events"], 3, "{profile}");
    let cpu = &profile["backends"]["cpu"];
    assert_eq!(cpu["fallbacks"]["no_selected_gpu"], 3, "{profile}");
    assert_eq!(cpu["h2d_bytes"], 0);
    assert_eq!(cpu["d2h_bytes"], 0);
    // A CPU-only run has no device round trips to report.
    assert_eq!(
        profile["report"]["diagnostics"].as_array().map(Vec::len),
        Some(0),
        "{profile}"
    );

    // `--strict-gpu` turns the same fallback into a hard failure.
    let strict = avocet()
        .args(["run", "--strict-gpu", "docs/examples/gpu/scale_add.avo"])
        .env("AVOCET_BACKEND", "cpu")
        .output()
        .unwrap();
    assert_eq!(strict.status.code(), Some(102));
}

// ---------------------------------------------------------------------------------------------
// Gate 3 — FFI and GPU kernel diagnostics: patches and the self-healing loop
// ---------------------------------------------------------------------------------------------

struct HealCase {
    fixture: &'static str,
    code: &'static str,
    diagnostics: usize,
    safe_patches: usize,
}

const HEAL_CASES: [HealCase; 4] = [
    HealCase {
        fixture: "tests/ui/fail_ffi/err_ffi_null_unchecked.avo",
        code: "E6022",
        diagnostics: 4,
        safe_patches: 3,
    },
    HealCase {
        fixture: "tests/ui/fail_ffi/err_ffi_view_escape.avo",
        code: "E6010",
        diagnostics: 5,
        safe_patches: 3,
    },
    HealCase {
        fixture: "tests/ui/fail_ffi/warn_ffi_missing_defer.avo",
        code: "W6030",
        diagnostics: 3,
        safe_patches: 1,
    },
    HealCase {
        fixture: "tests/ui/fail_gpu/err_kernel_dynamic_rc.avo",
        code: "E5010",
        diagnostics: 8,
        safe_patches: 2,
    },
];

fn diagnostics(report: &Value) -> &Vec<Value> {
    assert_eq!(report["schema_version"], "1.0", "{report}");
    report["diagnostics"].as_array().expect("diagnostics array")
}

fn safe_patch(diagnostic: &Value) -> Option<&Value> {
    diagnostic["patches"].as_array()?.iter().find(|p| {
        p["safe_auto_apply"] == true && p["edits"].as_array().is_some_and(|e| !e.is_empty())
    })
}

/// Every diagnostic is actionable: a mechanical edit, or a review hint for an agent.
fn assert_every_diagnostic_has_a_patch(report: &Value, case: &HealCase) {
    for d in diagnostics(report) {
        assert_eq!(d["code"], case.code, "{}: {d}", case.fixture);
        let patches = d["patches"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        assert!(!patches.is_empty(), "{}: no patch on {d}", case.fixture);
        for p in patches {
            let has_edits = p["edits"].as_array().is_some_and(|e| !e.is_empty());
            let has_hint = p["hint"].as_str().is_some_and(|h| !h.trim().is_empty());
            assert!(has_edits || has_hint, "{}: empty patch {p}", case.fixture);
        }
    }
}

#[test]
fn ffi_and_gpu_diagnostics_carry_patches_on_the_cli() {
    let include = workspace_root().join("tests/ui/include");
    for case in &HEAL_CASES {
        let out = avocet()
            .args(["check", "--error-format=ai-json", case.fixture])
            .env("AVOCET_C_INCLUDE_PATH", &include)
            .output()
            .unwrap();
        let report: Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{}: AI-JSON parse error {e}", case.fixture));
        let is_warning = case.code.starts_with('W');
        assert_eq!(out.status.success(), is_warning, "{}", case.fixture);
        assert_eq!(diagnostics(&report).len(), case.diagnostics, "{report}");
        assert_every_diagnostic_has_a_patch(&report, case);
        let safe = diagnostics(&report)
            .iter()
            .filter(|d| safe_patch(d).is_some())
            .count();
        assert_eq!(safe, case.safe_patches, "{}", case.fixture);
    }
}

#[test]
fn mcp_self_healing_loop_applies_every_safe_ffi_and_gpu_patch() {
    let include = workspace_root().join("tests/ui/include");
    let mut mcp = Mcp::start(&[("AVOCET_C_INCLUDE_PATH", &include)]);
    for case in &HEAL_CASES {
        let path = workspace_root().join(case.fixture);
        let path = path.to_string_lossy().into_owned();
        let content = fs::read_to_string(&path).unwrap();
        let mut report = mcp.tool(
            "avocet_check",
            json!({ "files": [{ "path": path, "content": content }] }),
        );
        assert_eq!(diagnostics(&report).len(), case.diagnostics, "{report}");

        let mut applied = 0;
        while let Some((id, patch_id)) = diagnostics(&report).iter().find_map(|d| {
            let patch = safe_patch(d)?;
            Some((
                d["id"].as_str()?.to_string(),
                patch["patch_id"].as_str()?.to_string(),
            ))
        }) {
            let before = diagnostics(&report).len();
            let result = mcp.tool(
                "avocet_apply_patch",
                json!({ "file": path, "patch_id": format!("{id}:{patch_id}") }),
            );
            assert_eq!(result["applied"], true, "{result}");
            report = result["check"].clone();
            assert!(
                diagnostics(&report).len() < before,
                "{}: patch {id}:{patch_id} did not remove its diagnostic\n{report}",
                case.fixture
            );
            assert_every_diagnostic_has_a_patch(&report, case);
            applied += 1;
            assert!(
                applied <= case.safe_patches,
                "{}: loop diverged",
                case.fixture
            );
        }
        assert_eq!(applied, case.safe_patches, "{}", case.fixture);
        // What remains needs a design decision; each still names its fix as a hint.
        assert_eq!(
            diagnostics(&report).len(),
            case.diagnostics - case.safe_patches,
            "{}: {report}",
            case.fixture
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Phase 3 regression over the shipped examples
// ---------------------------------------------------------------------------------------------

#[test]
fn shipped_examples_report_native_and_wasm_support() {
    let root = workspace_root();
    let mut checked = 0;
    for dir in ["tutorials", "recipes", "gpu"] {
        for entry in fs::read_dir(root.join("docs/examples").join(dir)).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|e| e != "avo") {
                continue;
            }
            let out = avocet()
                .args(["check", "--error-format", "ai-json"])
                .arg(&path)
                .output()
                .unwrap();
            assert_success(&out, &format!("avocet check {}", path.display()));
            checked += 1;
        }
    }
    assert!(checked >= 20, "only {checked} examples found");

    let wasm = std::env::temp_dir().join(format!("avocet_beta3_{}.wasm", std::process::id()));
    let out = avocet()
        .args([
            "build",
            "--target",
            "wasm32-wasip2",
            "docs/examples/tutorials/hello.avo",
            "-o",
        ])
        .arg(&wasm)
        .output()
        .unwrap();
    assert_success(&out, "avocet build hello.avo for wasm32-wasip2");
    let component = wasm.with_extension("component.wasm");
    let wit = wasm.with_extension("wit");
    assert!(
        fs::read(&wasm)
            .unwrap()
            .starts_with(b"\0asm\x01\x00\x00\x00")
    );
    assert!(
        fs::read(&component)
            .unwrap()
            .starts_with(b"\0asm\x0d\x00\x01\x00")
    );
    assert!(fs::read_to_string(&wit).unwrap().contains("world hello {"));
    for path in [wasm, component, wit] {
        fs::remove_file(path).unwrap();
    }
}
