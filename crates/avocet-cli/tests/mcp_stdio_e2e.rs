use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::{env, fs};

use serde_json::{Value, json};

#[test]
fn avocet_mcp_cli_stdio_end_to_end_self_healing_loop() {
    let starter = env::temp_dir().join(format!("avocet_quickstart_{}", std::process::id()));
    let initialized = Command::new(env!("CARGO_BIN_EXE_avocet"))
        .args(["pkg", "init"])
        .arg(&starter)
        .status()
        .unwrap();
    assert!(initialized.success());
    let tested = Command::new(env!("CARGO_BIN_EXE_avocet"))
        .arg("test")
        .current_dir(&starter)
        .output()
        .unwrap();
    assert!(tested.status.success(), "{tested:?}");
    assert!(String::from_utf8_lossy(&tested.stdout).contains("1 passed"));

    let mut child = Command::new(env!("CARGO_BIN_EXE_avocet"))
        .args(["mcp", "--transport", "stdio", "--workspace", "."])
        .current_dir(&starter)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("failed to spawn `avocet mcp`");

    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    let mut send = |msg: Value| -> Option<Value> {
        let expects_reply = msg.get("id").is_some();
        writeln!(stdin, "{}", serde_json::to_string(&msg).unwrap()).unwrap();
        stdin.flush().unwrap();
        if expects_reply {
            let mut line = String::new();
            let n = reader.read_line(&mut line).unwrap();
            assert!(n > 0, "expected JSON-RPC response from `avocet mcp`");
            Some(serde_json::from_str(&line).unwrap())
        } else {
            None
        }
    };

    // 1. Initialize
    let init = send(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": { "name": "claude-code", "version": "1.0" } }
    }))
    .unwrap();
    assert_eq!(init["result"]["serverInfo"]["name"], "avocet-mcp");
    send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));

    // 2. Read compact spec resource
    let spec = send(json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "resources/read",
        "params": { "uri": "avocet://spec/compact" }
    }))
    .unwrap();
    let spec = spec["result"]["contents"][0]["text"].as_str().unwrap();
    assert!(spec.contains("# Avocet Language Compact Specification"));
    let offline = Command::new(env!("CARGO_BIN_EXE_avocet"))
        .arg("spec")
        .output()
        .unwrap();
    assert!(offline.status.success(), "{offline:?}");
    assert_eq!(offline.stdout, spec.as_bytes());
    assert!(offline.stderr.is_empty());

    let starter_symbol = send(json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "tools/call",
        "params": { "name": "avocet_query_symbol", "arguments": { "query": "answer" } }
    }))
    .unwrap();
    let starter_symbol: Value = serde_json::from_str(
        starter_symbol["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(starter_symbol["status"], "ok");

    // 3. Check broken virtual file (`let b = 1000` missing `mut`)
    let check = send(json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "avocet_check",
            "arguments": {
                "files": [{
                    "path": "src/bank.avo",
                    "content": "#!/example/avocet-script\npub fn withdraw(balance: mut i64, amount: i64) -> i64\n  requires amount > 0\n  requires balance >= amount\n  ensures balance == old(balance) - amount\n{\n  balance -= amount\n  return balance\n}\ntest \"ok\" {\n  let b = 1000\n  assert withdraw(b, 400) == 600\n  assert b == 600\n  let stdin_is_unavailable = match std.io.read_line() {\n    Ok(_) => false\n    Err(error) => error.message.starts_with(\"Unsupported: stdin:\")\n  }\n  assert stdin_is_unavailable\n}\n"
                }],
                "include_patches": true
            }
        }
    }))
    .unwrap();
    let check_body: Value =
        serde_json::from_str(check["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(check_body["diagnostics"][0]["code"], "E2042");
    assert_eq!(check_body["diagnostics"][0]["spans"][0]["line"], 12);
    assert_eq!(
        check_body["diagnostics"][0]["patches"][0]["safe_auto_apply"],
        true
    );

    // 4. Apply deterministic patch and verify Cranelift JIT tests pass
    let applied = send(json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {
            "name": "avocet_apply_patch",
            "arguments": {
                "file": "src/bank.avo",
                "patch_id": "p1",
                "run_tests": true
            }
        }
    }))
    .unwrap();
    let applied_body: Value =
        serde_json::from_str(applied["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(applied_body["applied"], true);
    assert_eq!(applied_body["check"]["status"], "ok");
    assert_eq!(applied_body["tests"]["status"], "ok");
    assert_eq!(applied_body["tests"]["passed"], 1);

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success());
    fs::remove_dir_all(starter).unwrap();
}

#[test]
fn avocet_mcp_cli_stdio_workspace_query_symbol_and_slice_context() {
    let tmp_dir = std::env::temp_dir().join(format!("avocet_mcp_ws_w33_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(tmp_dir.join("src")).unwrap();

    fs::write(
        tmp_dir.join("src/pricing.avo"),
        r#"pub struct Quote {
    pub cents: i64
    invariant cents >= 0
}

pub fn apply_discount(cents: i64, pct: i64) -> i64
    requires cents >= 0
    requires pct >= 0
{
    return cents - (cents * pct) / 100
}
"#,
    )
    .unwrap();

    fs::write(
        tmp_dir.join("src/checkout.avo"),
        r#"use pricing

pub fn finalize_quote(q: pricing.Quote, pct: i64) -> i64
    requires pct >= 0
    ensures result >= 0
{
    return pricing.apply_discount(q.cents, pct)
}

test "checkout discounts quote" {
    let q = pricing.Quote { cents: 1000 }
    assert finalize_quote(q, 10) == 900
}
"#,
    )
    .unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_avocet"))
        .args([
            "mcp",
            "--transport",
            "stdio",
            "--workspace",
            &tmp_dir.to_string_lossy(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("failed to spawn `avocet mcp --workspace`");

    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    let mut send = |msg: Value| -> Value {
        writeln!(stdin, "{}", serde_json::to_string(&msg).unwrap()).unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        let n = reader.read_line(&mut line).unwrap();
        assert!(n > 0, "expected JSON-RPC response");
        serde_json::from_str(&line).unwrap()
    };

    // 1. Query symbol pre-indexed from `--workspace`
    let q_resp = send(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "avocet_query_symbol",
            "arguments": { "query": "checkout.finalize_quote", "depth": 2 }
        }
    }));
    let q_body: Value =
        serde_json::from_str(q_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(q_body["status"], "ok");
    assert_eq!(
        q_body["matches"][0]["qualified_name"],
        "checkout.finalize_quote"
    );
    assert!(
        q_body["related_symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["qualified_name"] == "pricing.apply_discount")
    );

    // 2. Slice context with strict token budget
    let s_resp = send(json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "avocet_slice_context",
            "arguments": {
                "file": "src/checkout.avo",
                "symbol_name": "finalize_quote",
                "max_tokens": 500
            }
        }
    }));
    let s_body: Value =
        serde_json::from_str(s_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(s_body["qualified_name"], "checkout.finalize_quote");
    assert!(s_body["estimated_tokens"].as_u64().unwrap() <= 500);
    let ctx = s_body["context_code"].as_str().unwrap();
    assert!(ctx.contains("pub fn finalize_quote("));
    assert!(ctx.contains("pub fn apply_discount("));
    assert!(ctx.contains("invariant cents >= 0"));

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success());
    let _ = fs::remove_dir_all(&tmp_dir);
}
