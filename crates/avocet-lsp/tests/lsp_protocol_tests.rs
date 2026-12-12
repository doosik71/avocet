//! Week 35 `avocet-lsp` Protocol Integration Test Suite.
//!
//! Verifies all LSP 3.17 features backed by the shared `salsa` incremental cache:
//! 1. `initialize`, `didOpen`, incremental `didChange`, `publishDiagnostics`
//! 2. AI-JSON patch -> LSP `textDocument/codeAction` (Quick Fix) round-trip
//! 3. `textDocument/hover` (inferred local types, function contracts, struct invariants, methods)
//! 4. `textDocument/definition` (local bindings & cross-module imported symbols)
//! 5. `textDocument/completion` (dot struct/enum/module members + scope locals/keywords)
//! 6. `textDocument/codeLens` & `workspace/executeCommand` (`avocet.runTest` via Cranelift JIT)
//! 7. `textDocument/documentSymbol` & `textDocument/formatting` (`avocet fmt`)

use std::io::Cursor;

use avocet_lsp::{LspServer, read_lsp_message, write_lsp_message};
use serde_json::{Value, json};

#[test]
fn extern_declarations_are_valid_and_extern_is_a_completion_keyword() {
    let mut server = LspServer::new();
    let uri = "file:///workspace/src/native_api.avo";
    let source = "pub extern fn lookup(key: str) -> i64?\n";
    let opened = server.handle_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": { "uri": uri, "languageId": "avocet", "version": 1, "text": source }
        }
    }));
    let diagnostics = opened[0]["params"]["diagnostics"].as_array().unwrap();
    assert!(
        diagnostics.is_empty(),
        "extern declaration diagnostics: {diagnostics:?}"
    );

    let completion = server.handle_message(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "textDocument/completion",
        "params": {
            "textDocument": { "uri": uri },
            "position": { "line": 1, "character": 0 }
        }
    }));
    let labels: Vec<&str> = completion[0]["result"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["label"].as_str().unwrap())
        .collect();
    assert!(labels.contains(&"extern"), "completion labels={labels:?}");
}

#[test]
fn lsp_initialize_diagnostics_and_quickfix_code_action_roundtrip() {
    let mut server = LspServer::new();

    // 1. Initialize & check advertised capabilities
    let init_out = server.handle_message(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "capabilities": {} }
    }));
    assert_eq!(init_out.len(), 1);
    let caps = &init_out[0]["result"]["capabilities"];
    assert_eq!(caps["hoverProvider"], true);
    assert_eq!(caps["definitionProvider"], true);
    assert_eq!(caps["codeLensProvider"]["resolveProvider"], false);
    assert_eq!(caps["documentFormattingProvider"], true);
    assert_eq!(init_out[0]["result"]["serverInfo"]["name"], "avocet-lsp");

    let uri = "file:///workspace/src/bank.avo";
    let broken_src = r#"#!/example/avocet-script
pub fn withdraw(balance: mut i64, amount: i64) -> i64
    requires amount > 0
    requires balance >= amount
    ensures balance == old(balance) - amount
{
    balance -= amount
    return balance
}

test "withdraw works" {
    let b = 1000
    assert withdraw(b, 400) == 600
    assert b == 600
}
"#;

    // 2. Open broken file (`let b = 1000` missing `mut` -> E2042)
    let open_out = server.handle_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": uri,
                "languageId": "avocet",
                "version": 1,
                "text": broken_src
            }
        }
    }));
    assert_eq!(open_out.len(), 1);
    assert_eq!(open_out[0]["method"], "textDocument/publishDiagnostics");
    let diags = open_out[0]["params"]["diagnostics"].as_array().unwrap();
    assert_eq!(diags.len(), 1);
    assert_eq!(diags[0]["code"], "E2042");
    assert_eq!(diags[0]["severity"], 1);
    let diag_range = diags[0]["range"].clone();
    assert_eq!(diag_range["start"]["line"], 12);

    // 3. Request Quick Fix Code Actions at the diagnostic range
    let ca_out = server.handle_message(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "textDocument/codeAction",
        "params": {
            "textDocument": { "uri": uri },
            "range": diag_range,
            "context": { "diagnostics": diags }
        }
    }));
    let actions = ca_out[0]["result"].as_array().unwrap();
    assert!(
        !actions.is_empty(),
        "expected Quick Fix code action for E2042"
    );
    let fix = &actions[0];
    assert_eq!(fix["kind"], "quickfix");
    assert_eq!(fix["isPreferred"], true);
    let edits = fix["edit"]["changes"][uri].as_array().unwrap();
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0]["newText"], "mut ");

    // 4. Apply Quick Fix via incremental `didChange` -> diagnostics clear to 0!
    let change_out = server.handle_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didChange",
        "params": {
            "textDocument": { "uri": uri, "version": 2 },
            "contentChanges": [
                {
                    "range": edits[0]["range"],
                    "text": edits[0]["newText"]
                }
            ]
        }
    }));
    let after_diags = change_out[0]["params"]["diagnostics"].as_array().unwrap();
    assert!(
        after_diags.is_empty(),
        "expected 0 diagnostics after applying Quick Fix, got {after_diags:?}"
    );
}

#[test]
fn lsp_hover_shows_inferred_types_contracts_and_invariants() {
    let mut server = LspServer::new();
    let uri = "file:///workspace/src/thermo.avo";
    let src = r#"pub struct Temperature {
    pub celsius: f64
    invariant celsius >= -273.15
}

impl Temperature {
    pub fn to_kelvin(self) -> f64
        ensures result >= 0.0
    {
        return self.celsius + 273.15
    }
}

pub fn make_warm(c: f64) -> Temperature
    requires c >= 0.0
{
    let t = Temperature { celsius: c }
    let k = t.to_kelvin()
    return Temperature { celsius: k - 273.15 }
}
"#;

    let _ = server.handle_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": { "uri": uri, "languageId": "avocet", "version": 1, "text": src }
        }
    }));

    // 1. Hover on `Temperature` (line 16: `    let t = Temperature { celsius: c }`)
    let h_struct = server.handle_message(&json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "textDocument/hover",
        "params": {
            "textDocument": { "uri": uri },
            "position": { "line": 16, "character": 14 }
        }
    }));
    let md_struct = h_struct[0]["result"]["contents"]["value"].as_str().unwrap();
    assert!(
        md_struct.contains("pub struct Temperature"),
        "md={md_struct}"
    );
    assert!(
        md_struct.contains("invariant celsius >= -273.15"),
        "expected invariant in hover: {md_struct}"
    );

    // 2. Hover on local `t` (line 17: `    let k = t.to_kelvin()`)
    let h_local = server.handle_message(&json!({
        "jsonrpc": "2.0",
        "id": 11,
        "method": "textDocument/hover",
        "params": {
            "textDocument": { "uri": uri },
            "position": { "line": 17, "character": 12 }
        }
    }));
    let md_local = h_local[0]["result"]["contents"]["value"].as_str().unwrap();
    assert!(
        md_local.contains("let t: Temperature"),
        "expected inferred local type in hover: {md_local}"
    );

    // 3. Hover on method `to_kelvin` (`t.to_kelvin()` on line 17)
    let h_method = server.handle_message(&json!({
        "jsonrpc": "2.0",
        "id": 12,
        "method": "textDocument/hover",
        "params": {
            "textDocument": { "uri": uri },
            "position": { "line": 17, "character": 16 }
        }
    }));
    let md_method = h_method[0]["result"]["contents"]["value"].as_str().unwrap();
    assert!(md_method.contains("to_kelvin"), "md={md_method}");
    assert!(
        md_method.contains("ensures result >= 0.0"),
        "expected contract in method hover: {md_method}"
    );
}

#[test]
fn lsp_go_to_definition_and_completion_across_imported_modules() {
    let mut server = LspServer::new();
    let domain_uri = "file:///workspace/src/domain.avo";
    let bank_uri = "file:///workspace/src/bank.avo";

    let domain_src = r#"pub struct Wallet {
    pub balance: i64
    invariant balance >= 0
}

pub enum Currency {
    Usd
    Krw
    Eur
}

pub fn calc_fee(amount: i64) -> i64
    requires amount > 0
{
    return amount / 100
}
"#;

    let bank_src = r#"use domain

pub fn charge(w: mut domain.Wallet, amt: i64) -> i64
    requires amt > 0
{
    let fee = domain.calc_fee(amt)
    w.balance -= amt + fee
    return w.balance
}
"#;

    let _ = server.handle_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": { "textDocument": { "uri": domain_uri, "languageId": "avocet", "version": 1, "text": domain_src } }
    }));
    let open_bank = server.handle_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": { "textDocument": { "uri": bank_uri, "languageId": "avocet", "version": 1, "text": bank_src } }
    }));
    assert!(
        open_bank[0]["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .is_empty(),
        "cross-module open must have 0 diagnostics: {open_bank:?}"
    );

    // 1. Go to Definition on `domain.calc_fee` (line 5: `    let fee = domain.calc_fee(amt)`)
    let def_fee = server.handle_message(&json!({
        "jsonrpc": "2.0",
        "id": 20,
        "method": "textDocument/definition",
        "params": {
            "textDocument": { "uri": bank_uri },
            "position": { "line": 5, "character": 23 }
        }
    }));
    assert_eq!(def_fee[0]["result"]["uri"], domain_uri);
    assert_eq!(def_fee[0]["result"]["range"]["start"]["line"], 11);

    // 2. Go to Definition on local `fee` (line 6: `    w.balance -= amt + fee`) -> line 5
    let def_local = server.handle_message(&json!({
        "jsonrpc": "2.0",
        "id": 21,
        "method": "textDocument/definition",
        "params": {
            "textDocument": { "uri": bank_uri },
            "position": { "line": 6, "character": 28 }
        }
    }));
    assert_eq!(def_local[0]["result"]["uri"], bank_uri);
    assert_eq!(def_local[0]["result"]["range"]["start"]["line"], 5);

    // 3. Dot completion on `domain.` -> returns `Wallet`, `Currency`, `calc_fee`
    let comp_mod = server.handle_message(&json!({
        "jsonrpc": "2.0",
        "id": 22,
        "method": "textDocument/completion",
        "params": {
            "textDocument": { "uri": bank_uri },
            "position": { "line": 5, "character": 21 }
        }
    }));
    let mod_labels: Vec<&str> = comp_mod[0]["result"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["label"].as_str().unwrap())
        .collect();
    assert!(mod_labels.contains(&"Wallet"), "labels={mod_labels:?}");
    assert!(mod_labels.contains(&"calc_fee"), "labels={mod_labels:?}");
    assert!(mod_labels.contains(&"Currency"), "labels={mod_labels:?}");

    // 4. Dot completion on `w.` (line 6: `    w.balance...`, cursor right after `w.`) -> `balance`
    let comp_field = server.handle_message(&json!({
        "jsonrpc": "2.0",
        "id": 23,
        "method": "textDocument/completion",
        "params": {
            "textDocument": { "uri": bank_uri },
            "position": { "line": 6, "character": 6 }
        }
    }));
    let field_labels: Vec<&str> = comp_field[0]["result"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["label"].as_str().unwrap())
        .collect();
    assert!(field_labels.contains(&"balance"), "labels={field_labels:?}");

    // 5. Enum variant completion on `Currency.`
    let enum_uri = "file:///workspace/src/enum_use.avo";
    let enum_src = "use domain\n\nfn demo() {\n    let c = Currency.\n}\n";
    let _ = server.handle_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": { "textDocument": { "uri": enum_uri, "languageId": "avocet", "version": 1, "text": enum_src } }
    }));
    let comp_enum = server.handle_message(&json!({
        "jsonrpc": "2.0",
        "id": 24,
        "method": "textDocument/completion",
        "params": {
            "textDocument": { "uri": enum_uri },
            "position": { "line": 3, "character": 21 }
        }
    }));
    let enum_labels: Vec<&str> = comp_enum[0]["result"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["label"].as_str().unwrap())
        .collect();
    assert_eq!(enum_labels, vec!["Usd", "Krw", "Eur"]);
}

#[test]
fn lsp_codelens_execute_test_document_symbols_formatting_and_framing() {
    let uri = "file:///workspace/src/math.avo";
    let messy_src = "pub fn double(x: i64) -> i64 {\nreturn x * 2\n}\n\ntest \"double positive\" {\n    assert double(21) == 42\n}\n\ntest \"double zero\" {\n    assert double(0) == 0\n}\n";

    // Exercise actual `Content-Length` stdio framing through `LspServer::serve_stdio`!
    let requests = [
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "capabilities": {} }
        }),
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": uri, "languageId": "avocet", "version": 1, "text": messy_src } }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "textDocument/codeLens",
            "params": { "textDocument": { "uri": uri } }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "workspace/executeCommand",
            "params": {
                "command": "avocet.runTest",
                "arguments": [uri, "double positive"]
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "textDocument/documentSymbol",
            "params": { "textDocument": { "uri": uri } }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "textDocument/formatting",
            "params": { "textDocument": { "uri": uri }, "options": { "tabSize": 4, "insertSpaces": true } }
        }),
        json!({ "jsonrpc": "2.0", "id": 6, "method": "shutdown" }),
        json!({ "jsonrpc": "2.0", "method": "exit" }),
    ];

    let mut input = Vec::new();
    for r in &requests {
        write_lsp_message(&mut input, r).unwrap();
    }

    let mut server = LspServer::new();
    let mut output = Vec::new();
    server
        .serve_stdio(Cursor::new(input), &mut output)
        .expect("serve_stdio");

    let mut reader = Cursor::new(output);
    let mut messages: Vec<Value> = Vec::new();
    while let Some(msg) = read_lsp_message(&mut reader).unwrap() {
        messages.push(msg);
    }

    // Check CodeLens (id 2): 2 inline tests with `avocet.runTest` command
    let lens_resp = messages
        .iter()
        .find(|m| m.get("id") == Some(&json!(2)))
        .unwrap();
    let lenses = lens_resp["result"].as_array().unwrap();
    assert_eq!(lenses.len(), 2);
    assert_eq!(lenses[0]["command"]["command"], "avocet.runTest");
    assert_eq!(
        lenses[0]["command"]["arguments"],
        json!([uri, "double positive"])
    );
    assert_eq!(
        lenses[1]["command"]["arguments"],
        json!([uri, "double zero"])
    );

    // Check `workspace/executeCommand` (id 3): ran Cranelift JIT test natively!
    let run_resp = messages
        .iter()
        .find(|m| m.get("id") == Some(&json!(3)))
        .unwrap();
    assert_eq!(run_resp["result"]["status"], "ok");
    assert_eq!(run_resp["result"]["passed"], 1);
    assert_eq!(run_resp["result"]["failed"], 0);

    // Check `documentSymbol` (id 4): function + 2 tests
    let sym_resp = messages
        .iter()
        .find(|m| m.get("id") == Some(&json!(4)))
        .unwrap();
    let sym_names: Vec<&str> = sym_resp["result"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert!(sym_names.contains(&"double"));
    assert!(sym_names.contains(&"test \"double positive\""));
    assert!(sym_names.contains(&"test \"double zero\""));

    // Check `formatting` (id 5): canonically indents `return x * 2`
    let fmt_resp = messages
        .iter()
        .find(|m| m.get("id") == Some(&json!(5)))
        .unwrap();
    let fmt_edits = fmt_resp["result"].as_array().unwrap();
    assert_eq!(fmt_edits.len(), 1);
    assert!(
        fmt_edits[0]["newText"]
            .as_str()
            .unwrap()
            .contains("    return x * 2")
    );
}
