use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

use serde_json::{Value, json};

#[test]
fn avocet_mcp_cli_stdio_end_to_end_self_healing_loop() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_avocet"))
        .args(["mcp", "--transport", "stdio"])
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
    assert!(
        spec["result"]["contents"][0]["text"]
            .as_str()
            .unwrap()
            .contains("# Avocet Language Compact Specification")
    );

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
                    "content": "pub fn withdraw(balance: mut i64, amount: i64) -> i64\n  requires amount > 0\n  requires balance >= amount\n  ensures balance == old(balance) - amount\n{\n  balance -= amount\n  return balance\n}\ntest \"ok\" {\n  let b = 1000\n  assert withdraw(b, 400) == 600\n  assert b == 600\n}\n"
                }],
                "include_patches": true
            }
        }
    }))
    .unwrap();
    let check_body: Value =
        serde_json::from_str(check["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(check_body["diagnostics"][0]["code"], "E2042");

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
}
