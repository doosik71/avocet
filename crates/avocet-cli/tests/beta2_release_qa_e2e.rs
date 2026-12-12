//! Week 40 (`v0.1.0-beta.2`) Release 5 Exit Criteria, MCP/LSP Latency & Memory Regression,
//! VS Code `.vsix` Preview Packaging, and 4-Target Release Gate QA Suite.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use avocet_lsp::LspServer;
use avocet_mcp::McpServer;
use serde_json::{Value, json};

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

fn temp_file(name: &str, ext: &str) -> PathBuf {
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    std::env::temp_dir().join(format!("avocet_beta2_{name}_{pid}_{seq}{ext}"))
}

fn generate_10k_module_set(num_modules: usize, funcs_per_mod: usize) -> Vec<(String, String)> {
    let mut files = Vec::with_capacity(num_modules);
    for m in 0..num_modules {
        let mut src = String::with_capacity(16 * 1024);
        if m > 0 {
            src.push_str(&format!("use mod_{}\n\n", m - 1));
        }
        src.push_str(&format!(
            "pub struct Record{m} {{\n    pub id: i64\n    pub score: i64\n    invariant score >= 0\n}}\n\n"
        ));
        for f in 0..funcs_per_mod {
            let extra_call = if m > 0 && f == 0 {
                format!("    let prev = mod_{}.compute_{}_{}(x)\n", m - 1, m - 1, 0)
            } else {
                "    let prev: i64 = 0\n".to_string()
            };
            src.push_str(&format!(
                "pub fn compute_{m}_{f}(x: i64) -> i64\n\
                 \x20   requires x >= 0\n\
                 {{\n\
                 {extra_call}\
                 \x20   let a = x + {}\n\
                 \x20   let b = a * 2 + prev\n\
                 \x20   let c = b - {}\n\
                 \x20   let d = c + a\n\
                 \x20   let e = d + 1\n\
                 \x20   let g = e + 2\n\
                 \x20   return g\n\
                 }}\n\n",
                f + 1,
                f % 5
            ));
        }
        files.push((format!("src/mod_{m}.avo"), src));
    }
    files
}

fn frame_lsp(msg: &Value) -> String {
    let body = serde_json::to_string(msg).unwrap();
    format!("Content-Length: {}\r\n\r\n{}", body.len(), body)
}

#[test]
fn version_handshakes_and_release_artifacts_are_synced() {
    let root = workspace_root();
    let version = env!("CARGO_PKG_VERSION");

    // 1. CLI `--version`
    let ver = Command::new(avocet_bin())
        .arg("--version")
        .output()
        .expect("run avocet --version");
    assert!(ver.status.success());
    assert!(
        String::from_utf8_lossy(&ver.stdout)
            .trim()
            .ends_with(version),
        "unexpected --version: {}",
        String::from_utf8_lossy(&ver.stdout)
    );

    // 2. MCP stdio `initialize` + `avocet://spec/compact`
    let mut mcp_child = Command::new(avocet_bin())
        .args(["mcp", "--transport", "stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn avocet mcp");
    {
        let stdin = mcp_child.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2024-11-05","capabilities":{{}},"clientInfo":{{"name":"beta2-qa","version":"1.0"}}}}}}"#
        )
        .unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":2,"method":"resources/read","params":{{"uri":"avocet://spec/compact"}}}}"#
        )
        .unwrap();
        stdin.flush().unwrap();
    }
    let mcp_out = mcp_child.wait_with_output().unwrap();
    assert!(mcp_out.status.success());
    let mcp_lines: Vec<Value> = String::from_utf8_lossy(&mcp_out.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(mcp_lines[0]["result"]["serverInfo"]["version"], version);
    let spec_txt = mcp_lines[1]["result"]["contents"][0]["text"]
        .as_str()
        .unwrap();
    // The compact spec keeps its 0.4.x line through the beta.3 cycle (0.4.2 adds RFC-0004 FFI).
    assert!(spec_txt.contains("spec_version: 0.4."));
    assert!(spec_txt.contains("phase3a_release: v0.1.0-beta.2"));

    // 3. LSP stdio `initialize`
    let mut lsp_child = Command::new(avocet_bin())
        .arg("lsp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn avocet lsp");
    {
        let stdin = lsp_child.stdin.as_mut().unwrap();
        let init = frame_lsp(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "capabilities": {} }
        }));
        let shutdown = frame_lsp(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "shutdown",
            "params": null
        }));
        let exit = frame_lsp(&json!({
            "jsonrpc": "2.0",
            "method": "exit",
            "params": null
        }));
        stdin.write_all(init.as_bytes()).unwrap();
        stdin.write_all(shutdown.as_bytes()).unwrap();
        stdin.write_all(exit.as_bytes()).unwrap();
        stdin.flush().unwrap();
    }
    let lsp_out = lsp_child.wait_with_output().unwrap();
    assert!(lsp_out.status.success());
    let lsp_stdout = String::from_utf8_lossy(&lsp_out.stdout);
    assert!(
        lsp_stdout.contains(&format!("\"version\":\"{version}\"")),
        "expected LSP serverInfo version {version} in: {lsp_stdout}"
    );

    // 4. Release 5 artifacts & VS Code manifest sync
    let required = [
        "docs/spec/avocet-spec.md",
        "docs/spec/avocet-spec.ko.md",
        "docs/reports/phase3a-v0.1.0-beta.2.md",
        "tests/benchmarks/ai_self_healing_v1_report.md",
        "tests/benchmarks/simd_report.md",
        "stdlib/std/par.avo",
        "stdlib/std/arena.avo",
        "tools/vscode-avocet/package.json",
        "tools/vscode-avocet/package-vsix.mjs",
        "tests/wasm/math_wallet.avo",
        "tests/wasm/host_node.mjs",
        "tests/wasm/host_python_wasmtime.py",
        "CHANGELOG.md",
    ];
    for rel in required {
        assert!(
            root.join(rel).is_file(),
            "missing required v0.1.0-beta.2 release artifact: {rel}"
        );
    }

    let vscode_pkg: Value = serde_json::from_str(
        &fs::read_to_string(root.join("tools/vscode-avocet/package.json")).unwrap(),
    )
    .unwrap();
    // The Marketplace accepts only `MAJOR.MINOR.PATCH` with numeric parts, so the extension
    // keeps its own version instead of the toolchain's (`0.1.0-beta.3`).
    assert_marketplace_version(&vscode_pkg["version"]);

    let changelog = fs::read_to_string(root.join("CHANGELOG.md")).unwrap();
    assert!(changelog.contains("## [0.1.0-beta.2]"));
    assert!(changelog.contains(&format!("## [{version}]")));
}

#[test]
fn beta2_mcp_and_lsp_latency_and_memory_regression_10k() {
    let files = generate_10k_module_set(25, 32);
    let total_lines: usize = files.iter().map(|(_, s)| s.lines().count()).sum();
    let total_bytes: usize = files.iter().map(|(_, s)| s.len()).sum();
    assert!(
        total_lines >= 10_000,
        "expected >= 10,000 lines, got {total_lines}"
    );

    // ------------------------------------------------------------------------
    // 1. MCP Server 10k-line Latency & Guardrail Regression
    // ------------------------------------------------------------------------
    let mut mcp = McpServer::new();
    let files_json: Vec<Value> = files
        .iter()
        .map(|(p, c)| json!({ "path": p, "content": c }))
        .collect();

    let t_warm = Instant::now();
    let warm_resp = mcp
        .handle_request(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "avocet_check",
                "arguments": { "files": files_json, "include_patches": true }
            }
        }))
        .expect("mcp warm check response");
    let mcp_warm_ms = t_warm.elapsed().as_secs_f64() * 1000.0;
    assert!(warm_resp["error"].is_null());

    // Measure cached `avocet_query_symbol` & `avocet_slice_context`
    let t_q = Instant::now();
    let q_resp = mcp
        .handle_request(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "avocet_query_symbol",
                "arguments": { "query": "compute_24_0", "depth": 1 }
            }
        }))
        .expect("mcp query_symbol response");
    let mcp_query_ms = t_q.elapsed().as_secs_f64() * 1000.0;
    assert!(q_resp["error"].is_null());

    let t_s = Instant::now();
    let s_resp = mcp
        .handle_request(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "avocet_slice_context",
                "arguments": { "target": "compute_24_0", "token_budget": 1500 }
            }
        }))
        .expect("mcp slice_context response");
    let mcp_slice_ms = t_s.elapsed().as_secs_f64() * 1000.0;
    assert!(s_resp["error"].is_null());

    // Single-file incremental edit + `avocet_check` across 20 iterations (steady-state check)
    let mut mcp_edit_times = Vec::with_capacity(20);
    for iter in 0..20usize {
        let edited = files[24]
            .1
            .replace("let e = d + 1", &format!("let e = d + {}", iter + 2));
        let t0 = Instant::now();
        let r = mcp
            .handle_request(&json!({
                "jsonrpc": "2.0",
                "id": 10 + iter,
                "method": "tools/call",
                "params": {
                    "name": "avocet_check",
                    "arguments": {
                        "files": [{ "path": "src/mod_24.avo", "content": edited }],
                        "include_patches": true
                    }
                }
            }))
            .expect("mcp incremental check response");
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(r["error"].is_null());
        mcp_edit_times.push(ms);
    }
    mcp_edit_times.sort_by(|a, b| a.total_cmp(b));
    let mcp_edit_median_ms = mcp_edit_times[mcp_edit_times.len() / 2];

    // Verify all 3 MCP resources (`spec/compact`, `project/api-index`, `diagnostics/live`)
    for uri in [
        "avocet://spec/compact",
        "avocet://project/api-index",
        "avocet://diagnostics/live",
    ] {
        let r = mcp
            .handle_request(&json!({
                "jsonrpc": "2.0",
                "id": 99,
                "method": "resources/read",
                "params": { "uri": uri }
            }))
            .expect("mcp resource response");
        assert!(r["error"].is_null(), "resource {uri} failed: {r}");
    }

    // ------------------------------------------------------------------------
    // 2. LSP Server 10k-line Latency & Memory Stability Regression
    // ------------------------------------------------------------------------
    let mut lsp = LspServer::new();
    let _ = lsp.handle_message(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "capabilities": {} }
    }));

    for (path, content) in &files {
        let uri = format!("file:///workspace/{path}");
        let _ = lsp.handle_message(&json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri,
                    "languageId": "avocet",
                    "version": 1,
                    "text": content
                }
            }
        }));
    }

    let target_uri = "file:///workspace/src/mod_24.avo";
    let mut lsp_hover_times = Vec::with_capacity(20);
    let mut lsp_change_times = Vec::with_capacity(20);
    for iter in 0..20usize {
        let edited = files[24]
            .1
            .replace("let e = d + 1", &format!("let e = d + {}", iter + 3));
        let t_chg = Instant::now();
        let _ = lsp.handle_message(&json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": { "uri": target_uri, "version": (iter + 2) as i64 },
                "contentChanges": [{ "text": edited }]
            }
        }));
        lsp_change_times.push(t_chg.elapsed().as_secs_f64() * 1000.0);

        let t_hov = Instant::now();
        let h = lsp.handle_message(&json!({
            "jsonrpc": "2.0",
            "id": 100 + iter,
            "method": "textDocument/hover",
            "params": {
                "textDocument": { "uri": target_uri },
                "position": { "line": 8, "character": 10 }
            }
        }));
        lsp_hover_times.push(t_hov.elapsed().as_secs_f64() * 1000.0);
        assert!(!h.is_empty());
    }
    lsp_change_times.sort_by(|a, b| a.total_cmp(b));
    lsp_hover_times.sort_by(|a, b| a.total_cmp(b));
    let lsp_change_median_ms = lsp_change_times[lsp_change_times.len() / 2];
    let lsp_hover_median_ms = lsp_hover_times[lsp_hover_times.len() / 2];

    eprintln!(
        "\n=== Week 40 MCP/LSP 10k-Line Regression ({total_lines} lines, 25 modules, {} KB source) ===",
        total_bytes / 1024
    );
    eprintln!(
        "  MCP: warm={mcp_warm_ms:.2}ms | query_symbol={mcp_query_ms:.3}ms | slice_context={mcp_slice_ms:.3}ms | inc_edit_median={mcp_edit_median_ms:.3}ms"
    );
    eprintln!(
        "  LSP: didChange_median={lsp_change_median_ms:.3}ms | hover_median={lsp_hover_median_ms:.3}ms"
    );

    // Release KPI gate: < 10 ms (Debug builds get a 10x debug headroom allowance).
    let budget_ms = if cfg!(debug_assertions) { 100.0 } else { 10.0 };
    assert!(
        mcp_query_ms < budget_ms,
        "MCP query_symbol regression: {mcp_query_ms:.2}ms >= {budget_ms}ms"
    );
    assert!(
        mcp_slice_ms < budget_ms,
        "MCP slice_context regression: {mcp_slice_ms:.2}ms >= {budget_ms}ms"
    );
    assert!(
        mcp_edit_median_ms < budget_ms,
        "MCP incremental edit check regression: {mcp_edit_median_ms:.2}ms >= {budget_ms}ms"
    );
    assert!(
        lsp_hover_median_ms < budget_ms,
        "LSP hover regression: {lsp_hover_median_ms:.2}ms >= {budget_ms}ms"
    );
}

/// A Marketplace version: three numeric parts, no pre-release suffix.
fn assert_marketplace_version(version: &Value) {
    let version = version.as_str().expect("extension version is a string");
    let parts: Vec<&str> = version.split('.').collect();
    assert!(
        parts.len() == 3
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())),
        "extension version {version:?} is not MAJOR.MINOR.PATCH"
    );
}

#[test]
fn beta2_vscode_vsix_preview_package_builds_valid_opc_archive() {
    let root = workspace_root();
    let packager = root.join("tools/vscode-avocet/package-vsix.mjs");
    let vsix_out = temp_file("avocet_lang_preview", ".vsix");

    let node_ok = Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !node_ok {
        return;
    }

    let out = Command::new("node")
        .arg(&packager)
        .arg(&vsix_out)
        .output()
        .expect("run package-vsix.mjs");
    assert!(
        out.status.success(),
        "package-vsix.mjs failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let info: Value = serde_json::from_str(String::from_utf8_lossy(&out.stdout).trim())
        .expect("valid JSON from package-vsix.mjs");
    let pkg: Value = serde_json::from_str(
        &fs::read_to_string(root.join("tools/vscode-avocet/package.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(pkg["name"], "avocet");
    let id = format!(
        "{}.{}",
        pkg["publisher"].as_str().unwrap(),
        pkg["name"].as_str().unwrap()
    );
    assert_eq!(info["package"], id.as_str());
    assert_eq!(info["version"], pkg["version"]);
    assert_marketplace_version(&info["version"]);
    assert_eq!(info["entries"], 9);

    let bytes = fs::read(&vsix_out).expect("read .vsix bytes");
    assert!(bytes.len() > 2048, "expected non-trivial .vsix archive");
    // Standard ZIP local file header signature (`PK\x03\x04`)
    assert_eq!(&bytes[0..4], b"PK\x03\x04");
    assert!(
        bytes.windows(19).any(|w| w == b"[Content_Types].xml"),
        "missing [Content_Types].xml entry"
    );
    assert!(
        bytes.windows(22).any(|w| w == b"extension.vsixmanifest"),
        "missing extension.vsixmanifest entry"
    );
    assert!(
        bytes.windows(22).any(|w| w == b"extension/package.json"),
        "missing extension/package.json entry"
    );
    let mcp_config_path = b"extension/src/mcp-config.js";
    assert!(
        bytes
            .windows(mcp_config_path.len())
            .any(|w| w == mcp_config_path),
        "missing extension/src/mcp-config.js entry"
    );

    let _ = fs::remove_file(&vsix_out);
}
