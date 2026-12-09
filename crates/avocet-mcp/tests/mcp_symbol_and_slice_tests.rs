//! Week 33 MCP `avocet_query_symbol` & `avocet_slice_context` Integration and
//! Large-Project (< 10ms) Performance Tests.

use std::fmt::Write as _;
use std::time::Instant;

use avocet_mcp::McpServer;
use serde_json::{Value, json};

#[test]
fn mcp_query_symbol_and_slice_context_across_virtual_modules() {
    let mut server = McpServer::new();

    let domain_src = r#"
pub struct Wallet {
    pub owner: str
    pub balance: i64
    invariant balance >= 0
}

pub enum TxErr {
    InsufficientFunds(i64)
    InvalidAmount
}

pub fn wallet_fee(amount: i64) -> i64
    requires amount > 0
{
    return amount / 100
}
"#;

    let bank_src = r#"
use domain

pub fn charge(w: mut domain.Wallet, amount: i64) -> Result<i64, domain.TxErr>
    requires amount > 0
    ensures w.balance >= 0
{
    let fee = domain.wallet_fee(amount)
    let total = amount + fee
    if w.balance < total {
        return Err(domain.TxErr.InsufficientFunds(total))
    }
    w.balance -= total
    return Ok(w.balance)
}

pub fn unused_helper(x: i64) -> i64 {
    return x + 42
}

test "charge deducts fee" {
    let mut w = domain.Wallet { owner: "alice", balance: 1000 }
    let _res = charge(w, 200)
}
"#;

    let check = server
        .tool_check(json!({
            "files": [
                { "path": "src/domain.avo", "content": domain_src },
                { "path": "src/bank.avo", "content": bank_src }
            ],
            "include_patches": true
        }))
        .unwrap();
    assert_eq!(check["status"], "ok", "unexpected errors: {check}");

    // 1. `avocet_query_symbol` on `charge` with depth=2
    let q_charge = server
        .tool_query_symbol(json!({
            "query": "bank.charge",
            "depth": 2
        }))
        .unwrap();
    assert_eq!(q_charge["status"], "ok");
    let m = &q_charge["matches"][0];
    assert_eq!(m["qualified_name"], "bank.charge");
    assert_eq!(
        m["contracts"],
        json!(["requires amount > 0", "ensures w.balance >= 0"])
    );
    assert!(
        m["usage_examples"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str().unwrap().contains("charge(w, 200)")),
        "expected inline test usage example, got {m}"
    );
    let related: Vec<&str> = q_charge["related_symbols"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["qualified_name"].as_str().unwrap())
        .collect();
    assert!(related.contains(&"domain.Wallet"), "related={related:?}");
    assert!(related.contains(&"domain.TxErr"), "related={related:?}");
    assert!(
        related.contains(&"domain.wallet_fee"),
        "related={related:?}"
    );

    // 2. `avocet_query_symbol` on struct `Wallet` returns invariant & fields
    let q_wallet = server
        .tool_query_symbol(json!({ "query": "Wallet", "depth": 1 }))
        .unwrap();
    assert_eq!(
        q_wallet["matches"][0]["invariants"],
        json!(["invariant balance >= 0"])
    );

    // 3. `avocet_query_symbol` on built-in `std.par` returns all std.par functions
    let q_par = server
        .tool_query_symbol(json!({ "query": "std.par", "depth": 1 }))
        .unwrap();
    assert_eq!(q_par["status"], "ok");
    let par_names: Vec<&str> = q_par["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["qualified_name"].as_str().unwrap())
        .collect();
    assert!(par_names.contains(&"std.par.map"));
    assert!(par_names.contains(&"std.par.zip_map"));
    assert!(par_names.contains(&"std.par.reduce"));

    // 4. `avocet_slice_context` extracts minimal dependencies within token budget
    let slice = server
        .tool_slice_context(json!({
            "file": "src/bank.avo",
            "symbol_name": "charge",
            "max_tokens": 1200
        }))
        .unwrap();
    assert_eq!(slice["qualified_name"], "bank.charge");
    assert!(slice["estimated_tokens"].as_u64().unwrap() <= 1200);
    let code = slice["context_code"].as_str().unwrap();
    assert!(code.contains("pub fn charge("));
    assert!(code.contains("pub struct Wallet"));
    assert!(code.contains("invariant balance >= 0"));
    assert!(code.contains("pub fn wallet_fee(amount: i64) -> i64"));
    assert!(!code.contains("unused_helper"));
}

/// Generates a 25-module, >10,000-line (~500 functions, 25 structs) synthetic Avocet project
/// and verifies Week 33 exit criteria:
/// - Minimal dependency extraction strictly within `max_tokens`
/// - `< 10 ms` latency for `avocet_query_symbol` and `avocet_slice_context` (cached & post-edit)
#[test]
fn large_project_10k_lines_query_and_slice_under_10ms() {
    const NUM_MODULES: usize = 25;
    const FUNCS_PER_MODULE: usize = 20;

    let mut files: Vec<Value> = Vec::with_capacity(NUM_MODULES);
    let mut total_lines = 0usize;

    for m in 0..NUM_MODULES {
        let mut src = String::with_capacity(16 * 1024);
        if m > 0 {
            let _ = writeln!(src, "use mod_{:02}", m - 1);
            src.push('\n');
        }
        let _ = writeln!(
            src,
            "pub struct Record_{m:02} {{\n    pub id: i64\n    pub score: i64\n    invariant score >= 0\n}}\n"
        );
        for f in 0..FUNCS_PER_MODULE {
            let _ = writeln!(
                src,
                "pub fn compute_{m:02}_{f:02}(x: i64, y: i64) -> i64\n    requires x >= 0\n    ensures result >= 0\n{{"
            );
            let _ = writeln!(src, "    let a = x + {}", f + 1);
            let _ = writeln!(src, "    let b = a + y");
            let _ = writeln!(src, "    let c = b * 2");
            let _ = writeln!(src, "    let d = c + {}", m + 3);
            let _ = writeln!(src, "    let e = d + a");
            let _ = writeln!(src, "    let g = e + b");
            let _ = writeln!(src, "    let h = g + c");
            let _ = writeln!(src, "    let k = h + d");
            let _ = writeln!(src, "    let p = k + e");
            let _ = writeln!(src, "    let q = p + g");
            let _ = writeln!(src, "    let r = q + h");
            let _ = writeln!(src, "    let s = r + k");
            if f == 0 && m > 0 {
                // Chain entry functions across modules: mod_m.compute_m_00 -> mod_(m-1).compute_(m-1)_00
                let _ = writeln!(
                    src,
                    "    let prev = mod_{:02}.compute_{:02}_00(x, y)",
                    m - 1,
                    m - 1
                );
                let _ = writeln!(
                    src,
                    "    let rec = Record_{m:02} {{ id: x, score: s + prev }}"
                );
                let _ = writeln!(src, "    return rec.score");
            } else {
                let _ = writeln!(src, "    if s < 0 {{ return 0 }}");
                let _ = writeln!(src, "    return s");
            }
            src.push_str("}\n\n");
        }
        total_lines += src.lines().count();
        files.push(json!({
            "path": format!("src/mod_{m:02}.avo"),
            "content": src
        }));
    }

    assert!(
        total_lines >= 10_000,
        "expected >= 10,000-line synthetic project, got {total_lines} lines"
    );

    let mut server = McpServer::new();
    let initial_check = server
        .tool_check(json!({
            "files": files,
            "include_patches": false
        }))
        .unwrap();
    assert!(initial_check.get("status").is_some());

    // Warm the salsa-backed project symbol index once (initial cold index build)
    let _warm = server
        .tool_query_symbol(json!({ "query": "mod_24.compute_24_00", "depth": 1 }))
        .unwrap();

    // 1. Measure `avocet_query_symbol` (depth=2) on the 10k-line project
    let t_query = Instant::now();
    let q_resp = server
        .tool_query_symbol(json!({
            "query": "mod_24.compute_24_00",
            "depth": 2
        }))
        .unwrap();
    let query_ms = t_query.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(q_resp["status"], "ok");
    assert!(
        q_resp["related_symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["qualified_name"] == "mod_24.Record_24")
    );
    assert!(
        query_ms < 10.0,
        "avocet_query_symbol on {total_lines}-line project must be < 10ms, took {query_ms:.2}ms"
    );

    // 2. Measure `avocet_slice_context` with strict 400-token budget across 25 modules
    let t_slice = Instant::now();
    let slice_resp = server
        .tool_slice_context(json!({
            "file": "src/mod_24.avo",
            "symbol_name": "compute_24_00",
            "max_tokens": 400
        }))
        .unwrap();
    let slice_ms = t_slice.elapsed().as_secs_f64() * 1000.0;
    let est_tokens = slice_resp["estimated_tokens"].as_u64().unwrap();
    assert!(
        est_tokens <= 400,
        "estimated_tokens ({est_tokens}) exceeded max_tokens (400)"
    );
    assert!(
        slice_resp["included_symbols"].as_array().unwrap().len() >= 2,
        "expected target + dependencies in slice: {slice_resp}"
    );
    assert!(
        slice_resp["included_symbols"].as_array().unwrap().len() < 25,
        "slice must extract only minimal call-graph dependencies, not all 525 symbols"
    );
    assert!(
        slice_ms < 10.0,
        "avocet_slice_context on {total_lines}-line project must be < 10ms, took {slice_ms:.2}ms"
    );

    // 3. Edit 1 single file (`mod_24.avo`) and verify incremental re-index + slice stays < 10ms
    let edited_mod24 = r#"use mod_23

pub struct Record_24 {
    pub id: i64
    pub score: i64
    invariant score >= 0
}

pub fn compute_24_00(x: i64, y: i64) -> i64
    requires x >= 0
    requires y >= 0
    ensures result >= 0
{
    let prev = mod_23.compute_23_00(x, y)
    let rec = Record_24 { id: x, score: prev + 1 }
    return rec.score
}
"#;
    // A single wall-clock sample is at the mercy of the scheduler when the workspace suite runs
    // test binaries in parallel, so the KPI uses the median of several genuine edits: each round
    // changes the body, which invalidates the salsa inputs before the slice is re-derived.
    let mut samples = Vec::new();
    let mut inc_slice = Value::Null;
    for round in 1..=5 {
        let content = edited_mod24.replace("prev + 1", &format!("prev + {round}"));
        let _ = server
            .tool_check(json!({
                "files": [{ "path": "src/mod_24.avo", "content": content }],
                "include_patches": false
            }))
            .unwrap();

        let t_inc = Instant::now();
        inc_slice = server
            .tool_slice_context(json!({
                "file": "src/mod_24.avo",
                "symbol_name": "compute_24_00",
                "max_tokens": 350
            }))
            .unwrap();
        samples.push(t_inc.elapsed().as_secs_f64() * 1000.0);
    }
    samples.sort_by(f64::total_cmp);
    let inc_ms = samples[samples.len() / 2];
    assert!(
        inc_slice["context_code"]
            .as_str()
            .unwrap()
            .contains("requires y >= 0")
    );
    assert!(inc_slice["estimated_tokens"].as_u64().unwrap() <= 350);
    assert!(
        inc_ms < 10.0,
        "incremental re-index + avocet_slice_context on {total_lines}-line project must be < 10ms, took {inc_ms:.2}ms"
    );

    println!(
        "[MCP WEEK 33 BENCH] lines={total_lines} modules={NUM_MODULES} | query_symbol={query_ms:.2}ms | slice_context={slice_ms:.2}ms (tokens={est_tokens}/400) | post_edit_slice={inc_ms:.2}ms"
    );
}

/// Week 42 (RFC-0004 §5): `avocet_query_symbol("c:<header>:<symbol>")` projects C header
/// declarations to the exact Avocet types an agent must write in `ffi { ... }` calls.
#[test]
fn mcp_query_symbol_projects_c_header_symbols() {
    let include_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/ui/include")
        .canonicalize()
        .unwrap();
    let main_path = include_dir.join("ffi_query_probe.avo");
    let src = r#"
use c "sqlite3.h" as sqlite

pub fn version_len() -> i64 {
    let raw = ffi { sqlite.sqlite3_libversion() } ?? return 0
    return ffi.c_str_view(raw).len()
}
"#;
    let mut server = McpServer::new();
    let check = server
        .tool_check(json!({
            "files": [{ "path": main_path.to_string_lossy(), "content": src }],
            "include_patches": true
        }))
        .unwrap();
    assert_eq!(check["status"], "ok", "unexpected errors: {check}");

    let open = server
        .tool_query_symbol(json!({ "query": "c:sqlite3.h:sqlite3_open" }))
        .unwrap();
    assert_eq!(open["found"], true, "{open}");
    assert_eq!(open["import"], "use c \"sqlite3.h\" as sqlite3");
    let sym = &open["symbol"];
    assert_eq!(sym["kind"], "function");
    assert_eq!(
        sym["c_signature"],
        "int32_t sqlite3_open(const char* filename, sqlite3** ppDb)"
    );
    assert_eq!(
        sym["avocet_signature"],
        "fn sqlite3_open(filename: ffi.Ptr<i8>, ppDb: ffi.Ptr<ffi.Ptr<sqlite3>>) -> i32"
    );
    assert_eq!(sym["paired_release"], "sqlite3_close");

    // Callee form and nullable pointer returns.
    let ver = server
        .tool_query_symbol(json!({ "query": "c:sqlite3.h.sqlite3_libversion" }))
        .unwrap();
    assert_eq!(ver["symbol"]["returns"], "ffi.Ptr<i8>?");
    assert_eq!(ver["symbol"]["nullable_return"], true);

    // TOOL-5: Rust-style `::` separators name the same symbol.
    let colons = server
        .tool_query_symbol(json!({ "query": "c::sqlite3.h::sqlite3_open" }))
        .unwrap();
    assert_eq!(colons["found"], true, "{colons}");
    assert_eq!(colons["symbol"]["paired_release"], "sqlite3_close");

    // Unknown symbols return suggestions instead of an error.
    let miss = server
        .tool_query_symbol(json!({ "query": "c:sqlite3.h:sqlite3_opn" }))
        .unwrap();
    assert_eq!(miss["found"], false);
    assert!(
        miss["suggestions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s == "sqlite3_open"),
        "{miss}"
    );

    // Header summary.
    let summary = server
        .tool_query_symbol(json!({ "query": "c:sqlite3.h" }))
        .unwrap();
    assert_eq!(summary["symbol"]["kind"], "header");
    assert!(summary["symbol"]["functions"].as_u64().unwrap() >= 4);
}

#[test]
fn mcp_query_symbol_projects_python_stub_symbols() {
    let include_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/ui/include")
        .canonicalize()
        .unwrap();
    let main_path = include_dir.join("py_query_probe.avo");
    let src = r#"
use py "math" as math

pub fn root(x: f64) -> Result<f64, PyError> {
    return math.sqrt(x)
}
"#;
    let mut server = McpServer::new();
    let check = server
        .tool_check(json!({
            "files": [{ "path": main_path.to_string_lossy(), "content": src }],
            "include_patches": true
        }))
        .unwrap();
    assert_eq!(check["status"], "ok", "unexpected errors: {check}");

    let sqrt = server
        .tool_query_symbol(json!({ "query": "py:math:sqrt" }))
        .unwrap();
    assert_eq!(sqrt["found"], true, "{sqrt}");
    assert_eq!(sqrt["import"], "use py \"math\" as math");
    let sym = &sqrt["symbol"];
    assert_eq!(sym["kind"], "function");
    assert_eq!(sym["stub_signatures"][0], "def sqrt(x: float) -> float");
    assert_eq!(
        sym["avocet_signature"],
        "fn sqrt(x: f64) -> Result<f64, PyError>"
    );
    assert_eq!(sym["usage"], "let r = math.sqrt(x)?");

    // Dotted form, keyword-only parameters and module constants.
    let isclose = server
        .tool_query_symbol(json!({ "query": "py:math.isclose" }))
        .unwrap();
    assert_eq!(isclose["symbol"]["returns"], "Result<bool, PyError>");
    assert_eq!(isclose["symbol"]["params"][2]["keyword_only"], true);
    let pi = server
        .tool_query_symbol(json!({ "query": "py:math:pi" }))
        .unwrap();
    assert_eq!(pi["symbol"]["kind"], "constant");
    let module = server
        .tool_query_symbol(json!({ "query": "py:math" }))
        .unwrap();
    assert_eq!(module["symbol"]["kind"], "module");

    // Unknown names return suggestions.
    let miss = server
        .tool_query_symbol(json!({ "query": "py:math:sqr" }))
        .unwrap();
    assert_eq!(miss["found"], false);
    assert!(
        miss["suggestions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s == "sqrt"),
        "{miss}"
    );
}
