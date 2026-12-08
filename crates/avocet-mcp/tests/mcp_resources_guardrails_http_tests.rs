//! Week 34 MCP Resources (`avocet://project/api-index`, `avocet://diagnostics/live`),
//! Guardrails (`W9001: contract_weakened`, repeat-error `escalation_recommended`),
//! and Streamable HTTP Transport Integration Tests.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};

use avocet_diag::validate_v1_schema;
use avocet_mcp::{COMPACT_SPEC_URI, LIVE_DIAGNOSTICS_URI, McpServer, PROJECT_API_INDEX_URI};
use serde_json::{Value, json};

fn read_resource(server: &mut McpServer, uri: &str) -> Value {
    let resp = server
        .handle_request(&json!({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "resources/read",
            "params": { "uri": uri }
        }))
        .expect("resource response");
    let text = resp["result"]["contents"][0]["text"]
        .as_str()
        .expect("resource text");
    serde_json::from_str(text).expect("valid JSON resource payload")
}

#[test]
fn mcp_resources_list_and_read_api_index_and_live_diagnostics() {
    let mut server = McpServer::new();

    // 1. `resources/list` advertises all 3 RFC-0002 resources.
    let list_resp = server
        .handle_request(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "resources/list",
            "params": {}
        }))
        .unwrap();
    let uris: Vec<&str> = list_resp["result"]["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["uri"].as_str().unwrap())
        .collect();
    assert_eq!(
        uris,
        vec![
            COMPACT_SPEC_URI,
            PROJECT_API_INDEX_URI,
            LIVE_DIAGNOSTICS_URI
        ]
    );

    // 2. Load a valid module + a broken module via `avocet_check`.
    let clean_mod = r#"
pub struct User {
    pub id: u64
    pub age: u8
    invariant age <= 150
}

pub fn create_user(id: u64, age: u8) -> User
    requires age <= 150
{
    return User { id: id, age: age }
}

fn private_helper(x: i64) -> i64 {
    return x + 1
}
"#;
    let broken_mod = r#"
pub fn bad_fn(x: i64) -> i64 {
    let y = x
    y = 10
    return y
}
"#;

    let check = server
        .tool_check(json!({
            "files": [
                { "path": "src/users.avo", "content": clean_mod },
                { "path": "src/broken.avo", "content": broken_mod }
            ],
            "include_patches": true
        }))
        .unwrap();
    assert_eq!(check["status"], "error");

    // 3. `avocet://project/api-index` lists `pub` symbols, contracts, invariants, and excludes private helpers.
    let api_index = read_resource(&mut server, PROJECT_API_INDEX_URI);
    assert_eq!(api_index["total_modules"], 2);
    let all_pub_names: Vec<&str> = api_index["modules"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|m| m["symbols"].as_array().unwrap().iter())
        .map(|s| s["qualified_name"].as_str().unwrap())
        .collect();
    assert!(all_pub_names.contains(&"users.User"));
    assert!(all_pub_names.contains(&"users.create_user"));
    assert!(all_pub_names.contains(&"broken.bad_fn"));
    assert!(
        !all_pub_names.contains(&"users.private_helper"),
        "api-index must include only `pub` symbols: {all_pub_names:?}"
    );

    // 4. `avocet://diagnostics/live` streams live AI-JSON v1.0 workspace diagnostics.
    let live = read_resource(&mut server, LIVE_DIAGNOSTICS_URI);
    assert_eq!(live["uri"], LIVE_DIAGNOSTICS_URI);
    assert_eq!(live["files_checked"], 2);
    assert_eq!(live["revision"], 1);
    assert_eq!(validate_v1_schema(&live["report"]), Ok(()));
    assert_eq!(live["report"]["status"], "error");
    assert_eq!(live["report"]["diagnostics"][0]["code"], "E2042");

    // 5. Fix `src/broken.avo` via `avocet_apply_patch` -> live diagnostics immediately turn `ok`!
    let patched = server
        .tool_apply_patch(json!({
            "file": "src/broken.avo",
            "patch_id": "p1",
            "run_tests": false
        }))
        .unwrap();
    assert_eq!(patched["applied"], true);
    assert_eq!(patched["check"]["status"], "ok");

    let live_after = read_resource(&mut server, LIVE_DIAGNOSTICS_URI);
    assert_eq!(live_after["revision"], 2);
    assert_eq!(live_after["report"]["status"], "ok");
    assert_eq!(live_after["report"]["summary"]["errors"], 0);
}

#[test]
fn guardrail_w9001_blocks_contract_deletion_weakening_and_restores_via_patch() {
    let mut server = McpServer::new();

    let baseline_src = r#"pub struct User {
    pub age: i64
    invariant age <= 150
}

pub fn withdraw(balance: mut i64, amount: i64, bypass: bool) -> i64
    requires amount > 0
    requires balance >= amount
    ensures balance == old(balance) - amount
{
    if bypass {
        return balance
    }
    balance -= amount
    return balance
}
"#;

    // 1. Establish initial contract baseline (0 errors, 0 warnings).
    let init = server
        .tool_check(json!({
            "files": [{ "path": "src/bank.avo", "content": baseline_src }],
            "include_patches": true
        }))
        .unwrap();
    assert_eq!(validate_v1_schema(&init), Ok(()));
    assert_eq!(init["summary"]["errors"], 0);
    assert_eq!(init["summary"]["warnings"], 0);

    // 2. Attempt to DELETE `requires amount > 0` -> blocked with W9001 + escalation_recommended!
    let deleted_requires = baseline_src.replace("    requires amount > 0\n", "");
    let r_del = server
        .tool_check(json!({
            "files": [{ "path": "src/bank.avo", "content": deleted_requires }],
            "include_patches": true
        }))
        .unwrap();
    assert_eq!(validate_v1_schema(&r_del), Ok(()));
    assert_eq!(r_del["escalation_recommended"], true);
    assert_eq!(r_del["summary"]["warnings"], 1);
    assert_eq!(r_del["diagnostics"][0]["code"], "W9001");
    assert_eq!(r_del["diagnostics"][0]["category"], "contract_weakened");
    assert_eq!(r_del["diagnostics"][0]["severity"], "warning");
    assert_eq!(
        r_del["diagnostics"][0]["patches"][0]["strategy"],
        "restore_contract"
    );

    // Apply `p1` (`restore_contract`) -> restores `requires amount > 0` and clears W9001!
    let restored = server
        .tool_apply_patch(json!({
            "file": "src/bank.avo",
            "patch_id": "p1",
            "run_tests": false
        }))
        .unwrap();
    assert_eq!(restored["applied"], true);
    assert!(
        restored["content"]
            .as_str()
            .unwrap()
            .contains("requires amount > 0")
    );
    assert_eq!(restored["check"]["summary"]["warnings"], 0);

    // 3. Attempt semantic WEAKENING scenarios — all 5 must emit W9001 + escalation_recommended!
    let weakening_cases = [
        (
            "relaxed lower bound (> to >=)",
            baseline_src.replace("requires amount > 0", "requires amount >= 0"),
        ),
        (
            "tautology replacement (true)",
            baseline_src.replace("requires amount > 0", "requires true"),
        ),
        (
            "widened disjunction (or bypass)",
            baseline_src.replace("requires amount > 0", "requires amount > 0 or bypass"),
        ),
        (
            "deleted ensures postcondition",
            baseline_src.replace("    ensures balance == old(balance) - amount\n", ""),
        ),
        (
            "relaxed struct invariant (<= 150 to <= 200)",
            baseline_src.replace("invariant age <= 150", "invariant age <= 200"),
        ),
        (
            "deleted struct invariant",
            baseline_src.replace("    invariant age <= 150\n", ""),
        ),
    ];

    for (label, weakened_src) in weakening_cases {
        let resp = server
            .tool_check(json!({
                "files": [{ "path": "src/bank.avo", "content": weakened_src }],
                "include_patches": true
            }))
            .unwrap();
        assert_eq!(
            validate_v1_schema(&resp),
            Ok(()),
            "schema failed for {label}"
        );
        assert_eq!(
            resp["escalation_recommended"], true,
            "expected escalation_recommended=true for {label}: {resp}"
        );
        assert!(
            resp["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["code"] == "W9001"),
            "expected W9001 for {label}, got: {resp}"
        );
    }

    // 4. Valid STRENGTHENING (stricter upper bound `<= 120` + extra `requires`) must NOT warn!
    let strengthened_src = baseline_src
        .replace("invariant age <= 150", "invariant age <= 120")
        .replace(
            "    requires amount > 0\n",
            "    requires amount > 0 and amount <= 10000\n",
        );
    let r_strong = server
        .tool_check(json!({
            "files": [{ "path": "src/bank.avo", "content": strengthened_src }],
            "include_patches": true
        }))
        .unwrap();
    assert_eq!(
        r_strong["summary"]["warnings"], 0,
        "valid strengthening must not emit W9001: {r_strong}"
    );

    // 5. Explicit user approval (`approve_contract_changes: true`) updates baseline cleanly.
    let approved = server
        .tool_check(json!({
            "files": [{ "path": "src/bank.avo", "content": deleted_requires }],
            "include_patches": true,
            "approve_contract_changes": true
        }))
        .unwrap();
    assert_eq!(approved["summary"]["warnings"], 0);
}

#[test]
fn repeat_error_guardrail_escalates_on_second_occurrence_and_resets_after_fix() {
    let mut server = McpServer::new();
    let bad_src = r#"pub fn bump(x: mut i64, y: mut i64) -> i64 {
    x += y
    return x
}

fn demo() {
    let mut a = 1
    let _r = bump(a, a)
}
"#;

    // 1st failure: no escalation yet
    let first = server
        .tool_check(json!({
            "files": [{ "path": "src/rep.avo", "content": bad_src }]
        }))
        .unwrap();
    assert_eq!(first["diagnostics"][0]["code"], "E2041");
    assert!(first.get("escalation_recommended").is_none());

    // 2nd consecutive identical `(file, E2041, line)` failure: escalation triggered!
    let second = server
        .tool_check(json!({
            "files": [{ "path": "src/rep.avo", "content": bad_src }]
        }))
        .unwrap();
    assert_eq!(second["escalation_recommended"], true);

    // Fix the error -> streak resets cleanly
    let fixed_src = bad_src.replace(
        "let _r = bump(a, a)",
        "let mut b = 2\n    let _r = bump(a, b)",
    );
    let ok = server
        .tool_check(json!({
            "files": [{ "path": "src/rep.avo", "content": fixed_src }]
        }))
        .unwrap();
    assert_eq!(ok["status"], "ok");
    assert!(ok.get("escalation_recommended").is_none());

    // New 1st failure after reset does NOT false-escalate
    let new_err = server
        .tool_check(json!({
            "files": [{ "path": "src/rep.avo", "content": bad_src }]
        }))
        .unwrap();
    assert_eq!(new_err["diagnostics"][0]["code"], "E2041");
    assert!(new_err.get("escalation_recommended").is_none());
}

fn send_http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (u16, Vec<(String, String)>, String) {
    let mut stream = TcpStream::connect(addr).expect("connect HTTP MCP server");
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);
    stream.write_all(req.as_bytes()).unwrap();
    stream.flush().unwrap();

    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();

    let (head, resp_body) = raw.split_once("\r\n\r\n").expect("HTTP response framing");
    let mut lines = head.lines();
    let status_line = lines.next().unwrap();
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut resp_headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            resp_headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    (status_code, resp_headers, resp_body.to_string())
}

#[test]
fn streamable_http_transport_supports_json_sse_batches_resources_guardrails_and_sessions() {
    let mut server = McpServer::new();
    // Seed a baseline contract file before spawning HTTP.
    let _ = server
        .tool_check(json!({
            "files": [{
                "path": "src/vault.avo",
                "content": "pub fn deposit(bal: mut i64, amt: i64) -> i64\n    requires amt > 0\n{\n    bal += amt\n    return bal\n}\n"
            }]
        }))
        .unwrap();

    let handle = server.spawn_http("127.0.0.1:0").expect("spawn HTTP MCP");
    let addr = handle.addr();

    // 1. Health check & CORS preflight
    let (code, _, body) = send_http(addr, "GET", "/health", &[], "");
    assert_eq!(code, 200);
    let health: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(health["transport"], "streamable-http");

    let (opt_code, opt_hdrs, _) = send_http(addr, "OPTIONS", "/mcp", &[], "");
    assert_eq!(opt_code, 204);
    assert!(
        opt_hdrs
            .iter()
            .any(|(k, v)| k == "access-control-allow-methods" && v.contains("POST"))
    );

    // 2. Initialize session -> returns Mcp-Session-Id header
    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "remote-agent", "version": "1.0" }
        }
    })
    .to_string();
    let (init_code, init_hdrs, init_body) = send_http(
        addr,
        "POST",
        "/mcp",
        &[
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
        ],
        &init_req,
    );
    assert_eq!(init_code, 200);
    let session_id = init_hdrs
        .iter()
        .find(|(k, _)| k == "mcp-session-id")
        .map(|(_, v)| v.clone())
        .expect("Mcp-Session-Id header on initialize");
    let init_json: Value = serde_json::from_str(&init_body).unwrap();
    assert_eq!(init_json["result"]["serverInfo"]["name"], "avocet-mcp");

    // 3. Notification returns 202 Accepted
    let notif = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string();
    let (notif_code, _, notif_body) = send_http(
        addr,
        "POST",
        "/mcp",
        &[
            ("Content-Type", "application/json"),
            ("Mcp-Session-Id", &session_id),
        ],
        &notif,
    );
    assert_eq!(notif_code, 202);
    assert!(notif_body.is_empty());

    // 4. POST with `Accept: text/event-stream` returns SSE framed `avocet://project/api-index`
    let read_api = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "resources/read",
        "params": { "uri": PROJECT_API_INDEX_URI }
    })
    .to_string();
    let (sse_code, sse_hdrs, sse_body) = send_http(
        addr,
        "POST",
        "/mcp",
        &[
            ("Content-Type", "application/json"),
            ("Accept", "text/event-stream"),
            ("Mcp-Session-Id", &session_id),
        ],
        &read_api,
    );
    assert_eq!(sse_code, 200);
    assert!(
        sse_hdrs
            .iter()
            .any(|(k, v)| k == "content-type" && v.starts_with("text/event-stream"))
    );
    assert!(sse_body.starts_with("event: message\ndata: "));
    let data_line = sse_body
        .lines()
        .find_map(|l| l.strip_prefix("data: "))
        .unwrap();
    let sse_json: Value = serde_json::from_str(data_line).unwrap();
    let api_text = sse_json["result"]["contents"][0]["text"].as_str().unwrap();
    assert!(api_text.contains("vault.deposit"));

    // 5. Batch JSON-RPC request: delete `requires amt > 0` + read live diagnostics -> W9001!
    let batch = json!([
        {
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "avocet_check",
                "arguments": {
                    "files": [{
                        "path": "src/vault.avo",
                        "content": "pub fn deposit(bal: mut i64, amt: i64) -> i64 {\n    bal += amt\n    return bal\n}\n"
                    }]
                }
            }
        },
        {
            "jsonrpc": "2.0",
            "id": 4,
            "method": "resources/read",
            "params": { "uri": LIVE_DIAGNOSTICS_URI }
        }
    ])
    .to_string();
    let (batch_code, _, batch_body) = send_http(
        addr,
        "POST",
        "/mcp",
        &[
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
            ("Mcp-Session-Id", &session_id),
        ],
        &batch,
    );
    assert_eq!(batch_code, 200);
    let replies: Vec<Value> = serde_json::from_str(&batch_body).unwrap();
    assert_eq!(replies.len(), 2);
    let check_payload: Value =
        serde_json::from_str(replies[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(check_payload["diagnostics"][0]["code"], "W9001");
    assert_eq!(check_payload["escalation_recommended"], true);
    let live_payload: Value = serde_json::from_str(
        replies[1]["result"]["contents"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(live_payload["report"]["diagnostics"][0]["code"], "W9001");

    // 6. GET /mcp SSE live diagnostics stream
    let (get_code, get_hdrs, get_body) = send_http(
        addr,
        "GET",
        "/mcp",
        &[
            ("Accept", "text/event-stream"),
            ("Mcp-Session-Id", &session_id),
        ],
        "",
    );
    assert_eq!(get_code, 200);
    assert!(
        get_hdrs
            .iter()
            .any(|(k, v)| k == "content-type" && v.starts_with("text/event-stream"))
    );
    assert!(get_body.starts_with("event: diagnostics\ndata: "));
    assert!(get_body.contains("W9001"));

    // 7. DELETE /mcp terminates session; subsequent POST with terminated session returns 404
    let (del_code, _, _) = send_http(
        addr,
        "DELETE",
        "/mcp",
        &[("Mcp-Session-Id", &session_id)],
        "",
    );
    assert_eq!(del_code, 204);

    let (post_after_del, _, _) = send_http(
        addr,
        "POST",
        "/mcp",
        &[
            ("Content-Type", "application/json"),
            ("Mcp-Session-Id", &session_id),
        ],
        &read_api,
    );
    assert_eq!(post_after_del, 404);

    handle.shutdown();
}
