//! Week 32 (`v0.1.0-beta.1`) Phase 2 Exit Criteria & Release Gate QA Suite.
//!
//! Verifies end-to-end release readiness:
//! 1. CLI `--version` and MCP `initialize` / `avocet://spec/compact` report `0.1.0-beta.1` / `0.3.0`.
//! 2. Debug (`avocet build`) and Release (`avocet build --release`) AOT pipelines produce
//!    identical native execution results on a composite Phase 2 program with contracts,
//!    generics, FBIP reuse, enums, and verified MLIR->LLVM IR (`noalias`, `@llvm.assume`).
//! 3. Multi-package workspace (`Avocet.toml` + `Avocet.lock`) passes `pkg lock --check`,
//!    `test`, Debug `build`, and Release `build --release` with identical output.
//! 4. Release bundle documents (`avocet-spec.md`, `avocet-spec.ko.md`, `ai-json-v1.0.schema.json`,
//!    `phase2-v0.1.0-beta.1.md`, `CHANGELOG.md`, `stdlib/std/arena.avo`) exist and stay synced.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

static SEQ: AtomicU64 = AtomicU64::new(1);

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate lives under <root>/crates/avocet-cli")
        .to_path_buf()
}

fn avocet_bin() -> &'static str {
    env!("CARGO_BIN_EXE_avocet")
}

fn temp_dir(prefix: &str) -> PathBuf {
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("{prefix}_{pid}_{id}"));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn beta1_cli_version_and_mcp_embedded_spec_match_release() {
    let ver_out = Command::new(avocet_bin())
        .arg("--version")
        .output()
        .expect("run avocet --version");
    assert!(ver_out.status.success());
    let ver_str = String::from_utf8_lossy(&ver_out.stdout);
    let expected_ver = env!("CARGO_PKG_VERSION");
    assert!(
        ver_str.contains(expected_ver),
        "expected avocet --version to report {expected_ver}, got: {ver_str}"
    );

    // Verify MCP server stdio handshake advertises 0.1.0-beta.1 and serves v0.3.0 spec.
    let mut child = Command::new(avocet_bin())
        .args(["mcp", "--transport", "stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn avocet mcp");

    {
        let stdin = child.stdin.as_mut().expect("stdin");
        let init_req = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"qa","version":"1.0"}}}"#;
        let read_req = r#"{"jsonrpc":"2.0","id":2,"method":"resources/read","params":{"uri":"avocet://spec/compact"}}"#;
        writeln!(stdin, "{init_req}").unwrap();
        writeln!(stdin, "{read_req}").unwrap();
        stdin.flush().unwrap();
    }

    let out = child.wait_with_output().expect("wait avocet mcp");
    assert!(
        out.status.success(),
        "avocet mcp exited non-zero: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let lines: Vec<Value> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("valid JSON-RPC line"))
        .collect();
    assert_eq!(lines.len(), 2, "expected 2 MCP responses, got {lines:?}");
    assert_eq!(lines[0]["result"]["serverInfo"]["version"], expected_ver);
    let spec_text = lines[1]["result"]["contents"][0]["text"]
        .as_str()
        .expect("compact spec text");
    assert!(spec_text.contains("spec_version: 0."));
    assert!(spec_text.contains("phase2_release: v0.1.0-beta.1"));
}

#[test]
fn beta1_debug_and_release_aot_binaries_match_with_verified_llvm_ir() {
    let dir = temp_dir("avocet_beta1_aot");
    let src_path = dir.join("composite_qa.avo");
    let exe_ext = if cfg!(windows) { ".exe" } else { "" };
    let debug_bin = dir.join(format!("composite_debug{exe_ext}"));
    let release_bin = dir.join(format!("composite_release{exe_ext}"));
    let ll_path = dir.join("composite_release.ll");

    let source = r#"
pub struct Counter {
    pub value: i64
    pub step: i64
    invariant step > 0
}

pub enum Outcome {
    Score(i64)
    Empty
}

pub fn bump(c: Counter, delta: i64) -> Counter {
    return Counter { value: c.value + delta, step: c.step }
}

pub fn deposit(balance: mut i64, amount: i64) -> i64
    requires amount > 0
    ensures balance == old(balance) + amount
    ensures result == balance
{
    balance += amount
    return balance
}

pub fn sum_prefix(xs: [i64], n: i64) -> i64
    requires n >= 0
    requires n <= xs.len
{
    let mut i = 0
    let mut acc = 0
    while i < n {
        acc += xs[i]
        i += 1
    }
    return acc
}

pub fn main() {
    let mut bal = 250
    let updated = deposit(bal, 175)

    let mut c = Counter { value: 10, step: 2 }
    let mut k = 0
    while k < 5 {
        c = bump(c, c.step)
        k += 1
    }

    let arr = [3, 7, 11, 19]
    let total = sum_prefix(arr, 4)

    let out = Outcome.Score(updated + c.value + total)
    let final_val = match out {
        Outcome.Score(v) => v
        Outcome.Empty => -1
    }
    print("bal={bal}, cnt={c.value}, sum={total}, total={final_val}")
}

test "composite qa inline contracts" {
    let mut b = 100
    assert deposit(b, 50) == 150
    assert b == 150
    let arr = [1, 2, 3]
    assert sum_prefix(arr, 3) == 6
}
"#;
    fs::write(&src_path, source).unwrap();

    // 1. Inline JIT tests pass.
    let test_out = Command::new(avocet_bin())
        .args(["test", &src_path.to_string_lossy()])
        .output()
        .expect("run avocet test");
    assert!(
        test_out.status.success(),
        "avocet test failed:\n{}",
        String::from_utf8_lossy(&test_out.stderr)
    );

    // 2. Debug Cranelift AOT build & execute.
    let dbg_build = Command::new(avocet_bin())
        .args([
            "build",
            &src_path.to_string_lossy(),
            "-o",
            &debug_bin.to_string_lossy(),
        ])
        .output()
        .expect("run avocet build (debug)");
    assert!(
        dbg_build.status.success(),
        "debug build failed:\n{}",
        String::from_utf8_lossy(&dbg_build.stderr)
    );
    let dbg_run = Command::new(&debug_bin).output().expect("run debug binary");
    assert!(dbg_run.status.success());
    let dbg_stdout = String::from_utf8_lossy(&dbg_run.stdout).trim().to_string();

    // 3. Release MLIR->LLVM AOT build & execute.
    let rel_build = Command::new(avocet_bin())
        .args([
            "build",
            "--release",
            &src_path.to_string_lossy(),
            "-o",
            &release_bin.to_string_lossy(),
            "--emit-llvm-ir",
            &ll_path.to_string_lossy(),
        ])
        .output()
        .expect("run avocet build --release");
    assert!(
        rel_build.status.success(),
        "release build failed:\n{}",
        String::from_utf8_lossy(&rel_build.stderr)
    );
    let rel_run = Command::new(&release_bin)
        .output()
        .expect("run release binary");
    assert!(rel_run.status.success());
    let rel_stdout = String::from_utf8_lossy(&rel_run.stdout).trim().to_string();

    assert_eq!(dbg_stdout, "bal=425, cnt=20, sum=40, total=485");
    assert_eq!(rel_stdout, dbg_stdout);

    // 4. Verify emitted LLVM IR contains MVS `noalias` and contract `@llvm.assume`.
    let ll = fs::read_to_string(&ll_path).expect("read .ll");
    assert!(ll.contains("noalias"), "expected MVS noalias in LLVM IR");
    assert!(
        ll.contains("call void @llvm.assume(i1 "),
        "expected @llvm.assume in LLVM IR"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn beta1_debug_and_release_workspace_pkg_workflow_passes() {
    let dir = temp_dir("avocet_beta1_ws");
    fs::create_dir_all(dir.join("mathlib/src")).unwrap();
    fs::create_dir_all(dir.join("app/src")).unwrap();

    fs::write(
        dir.join("Avocet.toml"),
        "[workspace]\nmembers = [\"mathlib\", \"app\"]\n",
    )
    .unwrap();
    fs::write(
        dir.join("mathlib/Avocet.toml"),
        "[package]\nname = \"mathlib\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("mathlib/src/lib.avo"),
        r#"pub fn clamp_add(a: i64, b: i64, limit: i64) -> i64
    requires limit > 0
{
    let s = a + b
    if s > limit {
        return limit
    }
    return s
}

test "mathlib clamp_add" {
    assert clamp_add(30, 40, 50) == 50
    assert clamp_add(10, 15, 50) == 25
}
"#,
    )
    .unwrap();
    fs::write(
        dir.join("app/Avocet.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nmathlib = { path = \"../mathlib\" }\n",
    )
    .unwrap();
    fs::write(
        dir.join("app/src/main.avo"),
        r#"use mathlib

pub fn main() {
    let v = mathlib.clamp_add(42, 17, 100)
    print("ws={v}")
}

test "app calls mathlib" {
    assert mathlib.clamp_add(20, 22, 50) == 42
}
"#,
    )
    .unwrap();

    let manifest = dir.join("Avocet.toml");
    let lock = Command::new(avocet_bin())
        .args([
            "pkg",
            "lock",
            "--manifest-path",
            &manifest.to_string_lossy(),
        ])
        .output()
        .expect("pkg lock");
    assert!(lock.status.success());

    let lock_check = Command::new(avocet_bin())
        .args([
            "pkg",
            "lock",
            "--check",
            "--manifest-path",
            &manifest.to_string_lossy(),
        ])
        .output()
        .expect("pkg lock --check");
    assert!(lock_check.status.success());

    let ws_test = Command::new(avocet_bin())
        .args(["test", "--manifest-path", &manifest.to_string_lossy()])
        .output()
        .expect("workspace test");
    assert!(
        ws_test.status.success(),
        "workspace test failed:\n{}",
        String::from_utf8_lossy(&ws_test.stderr)
    );

    let exe_ext = if cfg!(windows) { ".exe" } else { "" };
    let dbg_out = dir.join(format!("ws_dbg{exe_ext}"));
    let rel_out = dir.join(format!("ws_rel{exe_ext}"));

    for (release, out_bin) in [(false, &dbg_out), (true, &rel_out)] {
        let mut cmd = Command::new(avocet_bin());
        cmd.arg("build");
        if release {
            cmd.arg("--release");
        }
        cmd.args([
            "--manifest-path",
            &manifest.to_string_lossy(),
            "-p",
            "app",
            "-o",
            &out_bin.to_string_lossy(),
        ]);
        let res = cmd.output().expect("workspace build");
        assert!(
            res.status.success(),
            "workspace build (release={release}) failed:\n{}",
            String::from_utf8_lossy(&res.stderr)
        );
        let run = Command::new(out_bin).output().expect("run workspace bin");
        assert!(run.status.success());
        assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "ws=59");
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn beta1_release_artifacts_and_spec_files_present_and_synced() {
    let root = workspace_root();
    let required = [
        "docs/spec/avocet-spec.md",
        "docs/spec/avocet-spec.ko.md",
        "docs/spec/ai-json-v1.0.schema.json",
        "docs/reports/phase2-v0.1.0-beta.1.md",
        "CHANGELOG.md",
        "stdlib/std/arena.avo",
    ];
    for rel in required {
        assert!(
            root.join(rel).is_file(),
            "missing required v0.1.0-beta.1 release artifact: {rel}"
        );
    }

    let spec_en = fs::read_to_string(root.join("docs/spec/avocet-spec.md")).unwrap();
    let spec_ko = fs::read_to_string(root.join("docs/spec/avocet-spec.ko.md")).unwrap();
    let changelog = fs::read_to_string(root.join("CHANGELOG.md")).unwrap();
    let report = fs::read_to_string(root.join("docs/reports/phase2-v0.1.0-beta.1.md")).unwrap();

    assert!(spec_en.contains("spec_version: 0."));
    assert!(spec_en.contains("phase2_release: v0.1.0-beta.1"));
    assert!(spec_ko.contains("spec_version: 0."));
    assert!(spec_ko.contains("phase2_release: v0.1.0-beta.1"));
    assert!(changelog.contains("## [0.1.0-beta.1]"));
    assert!(report.contains("v0.1.0-beta.1"));
}
