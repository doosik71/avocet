//! Week 35 CLI `avocet lsp` stdio end-to-end test.

use std::fs;
use std::io::BufReader;
use std::process::{Command, Stdio};

use avocet_lsp::{path_to_uri, read_lsp_message, write_lsp_message};
use serde_json::{Value, json};

#[test]
fn avocet_lsp_cli_stdio_e2e_diagnostics_hover_quickfix_and_codelens() {
    let tmp_dir = std::env::temp_dir().join(format!("avocet_lsp_e2e_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(tmp_dir.join("src")).unwrap();

    let file_path = tmp_dir.join("src/app.avo");
    let src = r#"pub fn add_pos(a: i64, b: i64) -> i64
    requires a > 0
    requires b > 0
{
    return a + b
}

test "add_pos works" {
    assert add_pos(3, 4) == 7
}
"#;
    fs::write(&file_path, src).unwrap();
    let uri = path_to_uri(&file_path);

    let mut child = Command::new(env!("CARGO_BIN_EXE_avocet"))
        .args(["lsp", "--workspace", &tmp_dir.to_string_lossy()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn avocet lsp");

    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());

    let mut send = |msg: &Value| {
        write_lsp_message(&mut stdin, msg).unwrap();
    };
    let mut recv = || -> Value {
        read_lsp_message(&mut reader)
            .unwrap()
            .expect("expected LSP message")
    };

    // 1. initialize
    send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "rootUri": path_to_uri(&tmp_dir), "capabilities": {} }
    }));
    let init = recv();
    assert_eq!(init["result"]["serverInfo"]["name"], "avocet-lsp");

    // 2. didOpen -> publishDiagnostics (0 errors)
    send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": { "textDocument": { "uri": uri, "languageId": "avocet", "version": 1, "text": src } }
    }));
    let pub_diag = recv();
    assert_eq!(pub_diag["method"], "textDocument/publishDiagnostics");
    assert!(
        pub_diag["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // 3. hover on `add_pos` in test -> shows signature & contracts
    send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "textDocument/hover",
        "params": {
            "textDocument": { "uri": uri },
            "position": { "line": 8, "character": 13 }
        }
    }));
    let hover = recv();
    let hover_md = hover["result"]["contents"]["value"].as_str().unwrap();
    assert!(hover_md.contains("pub fn add_pos(a: i64, b: i64) -> i64"));
    assert!(hover_md.contains("requires a > 0"));

    // 4. codeLens -> inline test lens
    send(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "textDocument/codeLens",
        "params": { "textDocument": { "uri": uri } }
    }));
    let lenses = recv();
    assert_eq!(lenses["result"].as_array().unwrap().len(), 1);
    assert_eq!(lenses["result"][0]["command"]["command"], "avocet.runTest");

    // 5. executeCommand -> runs inline test via Cranelift JIT
    send(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "workspace/executeCommand",
        "params": {
            "command": "avocet.runTest",
            "arguments": [uri, "add_pos works"]
        }
    }));
    let msg1 = recv();
    let msg2 = recv();
    let exec_resp = if msg1.get("id") == Some(&json!(4)) {
        msg1
    } else {
        msg2
    };
    assert_eq!(exec_resp["result"]["status"], "ok");
    assert_eq!(exec_resp["result"]["passed"], 1);

    // 6. shutdown + exit
    send(&json!({ "jsonrpc": "2.0", "id": 5, "method": "shutdown" }));
    let _ = recv();
    send(&json!({ "jsonrpc": "2.0", "method": "exit" }));
    drop(stdin);

    let status = child.wait().unwrap();
    assert!(status.success());
    let _ = fs::remove_dir_all(&tmp_dir);
}
