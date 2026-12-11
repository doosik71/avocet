//! Week 33 HIR Symbol Index, Call Graph & Token-Budgeted Context Slicer Tests.

use std::sync::Arc;

use avocet_diag::SourceFile;
use avocet_hir::{
    DepEdgeKind, ProjectSymbolIndex, SymbolKind, build_module_index, estimate_tokens,
    lower_and_check,
};

fn index_file(path: &str, src: &str) -> Arc<avocet_hir::ModuleIndex> {
    let source = SourceFile::new(path, src);
    let parsed = avocet_parser::parse(&source);
    assert!(
        parsed.diagnostics.is_empty(),
        "unexpected parse errors in {path}: {:?}",
        parsed.diagnostics
    );
    let hir = lower_and_check(&source, &parsed.program);
    Arc::new(build_module_index(&source, &hir.program))
}

#[test]
fn indexes_structs_invariants_enums_traits_contracts_and_test_usages() {
    let m = index_file(
        "src/thermo.avo",
        r#"
pub const ABS_ZERO: f64 = -273.15

pub struct Temperature {
    pub celsius: f64
    invariant celsius >= -273.15
}

pub enum Unit {
    Celsius
    Fahrenheit
    Kelvin
}

pub trait Printable {
    fn format(self) -> str
}

impl Temperature {
    pub fn to(self, unit: Unit) -> f64 {
        return match unit {
            Unit.Celsius => self.celsius
            Unit.Fahrenheit => self.celsius * 1.8 + 32.0
            Unit.Kelvin => self.celsius + 273.15
        }
    }
}

pub fn make_boiling() -> Temperature
    ensures result.celsius >= 100.0
{
    return Temperature { celsius: 100.0 }
}

test "boiling converts to kelvin" {
    let t = make_boiling()
    assert t.to(Unit.Kelvin) == 373.15
}
"#,
    );

    let idx = ProjectSymbolIndex::build(&[m]);

    // 1. Struct query returns fields, invariant, and impl method
    let temp = idx.query("Temperature", 1);
    assert_eq!(temp.status, "ok");
    assert_eq!(temp.matches.len(), 1);
    let tm = &temp.matches[0];
    assert_eq!(tm.kind, SymbolKind::Struct);
    assert_eq!(tm.qualified_name, "thermo.Temperature");
    assert_eq!(tm.invariants, vec!["invariant celsius >= -273.15"]);
    assert!(
        tm.members
            .iter()
            .any(|m| m.kind == "field" && m.name == "celsius")
    );
    assert!(
        tm.members
            .iter()
            .any(|m| m.kind == "method" && m.name == "to")
    );

    // 2. Function query returns contracts + real usage from inline `test`
    let boil = idx.query("make_boiling", 2);
    assert_eq!(boil.status, "ok");
    assert_eq!(
        boil.matches[0].contracts,
        vec!["ensures result.celsius >= 100.0"]
    );
    assert!(
        boil.matches[0]
            .usage_examples
            .iter()
            .any(|u| u.contains("let t = make_boiling()")),
        "expected inline test usage example, got {:?}",
        boil.matches[0].usage_examples
    );
    // depth=2 expands referenced `Temperature` struct
    assert!(
        boil.related_symbols
            .iter()
            .any(|r| r.qualified_name == "thermo.Temperature"),
        "expected related Temperature at depth=2, got {:?}",
        boil.related_symbols
    );

    // 3. Built-in stdlib catalog lookup works out of the box
    let http_q = idx.query("std.http.get_json", 1);
    assert_eq!(http_q.status, "ok");
    assert_eq!(http_q.matches[0].qualified_name, "std.http.get_json");
    assert!(http_q.matches[0].signature.contains("async fn get_json"));
    assert!(http_q.matches[0].signature.contains("T: Deserialize"));
    assert!(http_q.matches[0].signature.contains("Result<T, str>"));

    // 4. FFI namespace query returns structured Phase 3B status without crashing
    let ffi_q = idx.query("c:sqlite3.h:sqlite3_open", 1);
    assert_eq!(ffi_q.status, "ffi_unavailable");
    assert!(ffi_q.hint.is_some());
}

#[test]
fn context_slicer_extracts_minimal_call_graph_and_respects_token_budget() {
    let m_domain = index_file(
        "src/domain.avo",
        r#"
pub const MIN_DEPOSIT: i64 = 10

pub struct Account {
    pub id: i64
    pub balance: i64
    invariant balance >= 0
}

pub struct UnrelatedAuditLog {
    pub msg: str
    pub timestamp: i64
}

pub fn unrelated_report(log: UnrelatedAuditLog) -> str {
    return log.msg
}
"#,
    );

    let m_service = index_file(
        "src/service.avo",
        r#"
use domain

pub fn validate_amount(amount: i64) -> bool
    requires amount >= 0
{
    return amount >= domain.MIN_DEPOSIT
}

pub fn apply_fee(amount: i64) -> i64
    requires amount > 0
{
    return amount - 1
}

pub fn deposit_checked(acc: mut domain.Account, amount: i64) -> i64
    requires amount > 0
    ensures acc.balance >= old(acc.balance)
{
    if not validate_amount(amount) {
        return acc.balance
    }
    let net = apply_fee(amount)
    acc.balance += net
    return acc.balance
}

pub fn unrelated_service_fn(x: i64) -> i64 {
    return x * 2
}
"#,
    );

    let idx = ProjectSymbolIndex::build(&[m_domain, m_service]);

    // 1. Generous budget: includes target + callees (`validate_amount`, `apply_fee`) +
    //    `Account` struct + `MIN_DEPOSIT`, while EXCLUDING unrelated symbols!
    let full = idx
        .slice_context("src/service.avo", "deposit_checked", 2000)
        .expect("slice deposit_checked");

    assert!(!full.truncated);
    assert!(full.estimated_tokens <= 2000);
    assert_eq!(full.qualified_name, "service.deposit_checked");

    let inc_names: Vec<&str> = full
        .included_symbols
        .iter()
        .map(|s| s.qualified_name.as_str())
        .collect();
    assert!(inc_names.contains(&"service.deposit_checked"));
    assert!(inc_names.contains(&"service.validate_amount"));
    assert!(inc_names.contains(&"service.apply_fee"));
    assert!(inc_names.contains(&"domain.Account"));
    assert!(
        !inc_names.contains(&"service.unrelated_service_fn"),
        "slice must exclude unrelated functions: {inc_names:?}"
    );
    assert!(
        !inc_names.contains(&"domain.unrelated_report"),
        "slice must exclude unrelated cross-file functions: {inc_names:?}"
    );
    assert!(
        !inc_names.contains(&"domain.UnrelatedAuditLog"),
        "slice must exclude unrelated structs: {inc_names:?}"
    );

    // Call graph contains direct `Calls` and `UsesType` edges
    assert!(full.call_graph.iter().any(|e| {
        e.from == "service.deposit_checked"
            && e.to == "service.validate_amount"
            && e.kind == DepEdgeKind::Calls
    }));
    assert!(full.call_graph.iter().any(|e| {
        e.from == "service.deposit_checked"
            && e.to == "domain.Account"
            && e.kind == DepEdgeKind::UsesType
    }));

    // Compressed dependency declarations must strip callee bodies while keeping contracts!
    assert!(
        full.context_code
            .contains("pub fn validate_amount(amount: i64) -> bool")
    );
    assert!(full.context_code.contains("requires amount >= 0"));
    assert!(full.context_code.contains("invariant balance >= 0"));
    assert!(
        !full.context_code.contains("return amount - 1"),
        "dependency callee bodies should be stripped to compact signatures:\n{}",
        full.context_code
    );

    // 2. Tight token budget: strictly enforces `estimated_tokens <= max_tokens` and reports dropped symbols
    let tight_budget = 95usize;
    let tight = idx
        .slice_context("src/service.avo", "deposit_checked", tight_budget)
        .expect("tight slice");
    assert!(
        tight.truncated,
        "expected tight budget {tight_budget} to truncate dependencies"
    );
    assert!(
        tight.estimated_tokens <= tight_budget,
        "estimated_tokens ({}) must stay <= max_tokens ({tight_budget})",
        tight.estimated_tokens
    );
    assert!(
        !tight.dropped_symbols.is_empty(),
        "expected dropped_symbols under tight budget"
    );
    assert_eq!(
        estimate_tokens(&tight.context_code).min(tight_budget),
        tight.estimated_tokens
    );
}
