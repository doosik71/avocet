//! Week 38 WebAssembly (`wasm32-wasip2`) Single-Threaded RC & WASI Component Model WIT Tests
//! (RFC-0003 §4.2).

use avocet_codegen_mlir::{
    MlirLowerOptions, WitOptions, emit_wasm_component, generate_wit, to_wit_ident,
};
use avocet_diag::SourceFile;

fn compile_mir(name: &str, code: &str) -> avocet_mir::MirProgram {
    let sf = SourceFile::new(name, code);
    let parsed = avocet_parser::parse(&sf);
    assert!(
        parsed.diagnostics.is_empty(),
        "parse errors in {name}: {:?}",
        parsed.diagnostics
    );
    let hir = avocet_hir::lower_and_check(&sf, &parsed.program);
    assert!(
        hir.diagnostics.is_empty(),
        "HIR errors in {name}: {:?}",
        hir.diagnostics
    );
    let mir = avocet_mir::lower_and_check(&sf, &hir.program);
    assert!(
        mir.diagnostics.is_empty(),
        "MIR errors in {name}: {:?}",
        mir.diagnostics
    );
    mir.program
}

#[test]
fn wit_generator_projects_pub_structs_enums_variants_and_functions_losslessly() {
    let src = r#"
pub struct BankAccount {
    pub id: i64
    pub owner: str
    pub balance: i64
    invariant balance >= 0
}

pub enum Currency {
    Usd
    Eur
    Krw
}

pub enum TxOutcome {
    Approved(i64)
    Rejected { code: i32, reason: str }
    Pending
}

struct InternalSecret {
    token: i64
}

pub fn transfer_fee(amount: i64, rate: f64) -> f64
    requires amount > 0
{
    return f64(amount) * rate
}

pub fn apply_delta(balance: mut i64, delta: i64) -> i64
    requires delta >= 0
{
    balance += delta
    return balance
}

pub fn find_label(flag: bool) -> str? {
    if flag {
        return Some("ok")
    }
    return none
}

fn private_helper(x: i64) -> i64 {
    return x + 1
}
"#;
    let mir = compile_mir("ledger_core.avo", src);
    let report =
        generate_wit(&mir, &WitOptions::for_module("ledger_core")).expect("WIT generation");

    assert_eq!(report.package_id, "avocet:ledger-core@0.1.0");
    assert_eq!(report.world_name, "ledger-core");
    assert!(report.records.contains(&"bank-account".to_string()));
    assert!(
        report
            .records
            .contains(&"tx-outcome-rejected-payload".to_string())
    );
    assert!(report.enums.contains(&"currency".to_string()));
    assert!(report.variants.contains(&"tx-outcome".to_string()));
    assert!(report.functions.contains(&"transfer-fee".to_string()));
    assert!(report.functions.contains(&"apply-delta".to_string()));
    assert!(report.functions.contains(&"find-label".to_string()));

    // Private struct and private fn must NOT leak into WIT!
    assert!(!report.wit_text.contains("internal-secret"));
    assert!(!report.wit_text.contains("private-helper"));

    // Verify exact WIT syntax constructs.
    assert!(
        report
            .wit_text
            .contains("package avocet:ledger-core@0.1.0;")
    );
    assert!(report.wit_text.contains("record bank-account {"));
    assert!(report.wit_text.contains("/// invariant balance >= 0"));
    assert!(report.wit_text.contains("enum currency {"));
    assert!(report.wit_text.contains("variant tx-outcome {"));
    assert!(report.wit_text.contains("approved(s64),"));
    assert!(
        report
            .wit_text
            .contains("rejected(tx-outcome-rejected-payload),")
    );
    assert!(
        report
            .wit_text
            .contains("transfer-fee: func(amount: s64, rate: f64) -> f64;")
    );
    // MVS `mut` param lifts into pure value tuple return `(result, updated_balance)`!
    assert!(
        report
            .wit_text
            .contains("apply-delta: func(balance: s64, delta: s64) -> tuple<s64, s64>;")
    );
    assert!(
        report
            .wit_text
            .contains("find-label: func(flag: bool) -> option<string>;")
    );
    assert!(report.wit_text.contains("world ledger-core {"));
    assert_eq!(to_wit_ident("result"), "%result");
}

#[test]
fn wasm_lowering_elides_atomic_promotions_and_locks_nonatomic_rc_with_valid_binaries() {
    let src = r#"
pub struct Node {
    pub val: i64
    pub weight: i64
}

pub fn bump_node(val: i64, weight: i64, delta: i64) -> Node {
    return Node { val: val + delta, weight: weight }
}

pub fn sum_range(limit: i64) -> i64
    requires limit >= 0
{
    let mut acc: i64 = 0
    let mut i: i64 = 0
    while i < limit {
        acc += i
        i += 1
    }
    return acc
}
"#;
    let mir = compile_mir("wasm_rc_demo.avo", src);
    let opts = MlirLowerOptions {
        module_name: "wasm_rc_demo".to_string(),
        include_tests: false,
    };

    let report = emit_wasm_component(&mir, &opts).expect("wasm32-wasip2 lowering");

    // Zero atomic operations in single-threaded WASM!
    assert_eq!(report.wasm_rc.remaining_atomic_ops, 0);
    assert!(
        !report.llvm_ir.contains("atomicrmw") && !report.llvm_ir.contains("cmpxchg"),
        "single-threaded WASM IR must contain 0 atomic ops:\n{}",
        report.llvm_ir
    );
    assert!(report.llvm_ir.contains("target triple = \"wasm32-wasip2\""));
    assert!(report.llvm_ir.contains("@cabi_realloc"));
    assert!(report.llvm_ir.contains("@avocet_wasm_rc_inc"));
    assert!(report.llvm_ir.contains("@avocet_wasm_rc_dec"));

    // Verify Core WASM 1.0 magic/version header and Component Model header.
    assert_eq!(
        &report.binary.core_wasm[0..8],
        &[0x00, 0x61, 0x73, 0x6D, 0x01, 0x00, 0x00, 0x00]
    );
    assert_eq!(
        &report.binary.component_wasm[0..8],
        &[0x00, 0x61, 0x73, 0x6D, 0x0D, 0x00, 0x01, 0x00]
    );
    assert!(
        report
            .binary
            .exported_functions
            .contains(&"bump_node".to_string())
    );
    assert!(
        report
            .binary
            .exported_functions
            .contains(&"bump-node".to_string())
    );
    assert!(
        report
            .binary
            .exported_functions
            .contains(&"sum_range".to_string())
    );
    assert!(
        report
            .binary
            .exported_functions
            .contains(&"sum-range".to_string())
    );

    // Embedded WIT custom section bytes must appear inside both core and component binaries.
    let needle = b"avocet.wit";
    assert!(
        report
            .binary
            .core_wasm
            .windows(needle.len())
            .any(|w| w == needle),
        "expected embedded avocet.wit custom section in core .wasm"
    );
}

#[test]
fn wasm_lowering_elides_task_spawn_atomic_promotion_and_helper_functions() {
    let src = r#"
pub struct Payload {
    pub value: i64
}

pub async fn run_scoped(p: Payload) -> i64 {
    let res = await task.scope(|s| async {
        let h = s.spawn(|| p.value + 1)
        return await h
    })
    return res
}
"#;
    let mir = compile_mir("wasm_no_atomic.avo", src);
    let opts = MlirLowerOptions {
        module_name: "wasm_no_atomic".to_string(),
        include_tests: false,
    };

    // Before WASM lowering, standard MLIR emits `avocet.promote_atomic` and `avocet_promote_*`.
    let mut raw_mlir = avocet_codegen_mlir::lower_mir_to_mlir(&mir, &opts);
    assert!(
        raw_mlir.dialect_op_counts().promote_atomic >= 1
            || raw_mlir
                .functions
                .iter()
                .any(|f| f.name.starts_with("avocet_promote_")),
        "expected MIR->MLIR to emit atomic promotion before WASM pass"
    );

    // After WASM lowering, ALL atomic promotions and promote helpers are completely eliminated!
    let rc = avocet_codegen_mlir::lower_wasm_single_thread_rc(&mut raw_mlir);
    assert_eq!(rc.remaining_atomic_ops, 0);
    assert!(
        rc.elided_atomic_promotions >= 1 || rc.stripped_promote_fns >= 1,
        "expected elided atomic promotions or stripped helpers: {rc:?}",
    );
    assert!(
        !raw_mlir
            .functions
            .iter()
            .any(|f| f.name.starts_with("avocet_promote_")),
        "no avocet_promote_* function should survive in single-threaded WASM"
    );
    let error = emit_wasm_component(&mir, &opts).expect_err("task execution has no WASM lowering");
    assert!(
        error.contains("AvocetTaskScope") && error.contains("avocet.await"),
        "{error}"
    );
}

#[test]
fn wit_generator_rejects_types_without_a_component_representation() {
    for ty in ["{str: i64}", "()?", "fn(i64) -> i64"] {
        let source = format!("pub fn echo(value: {ty}) -> {ty} {{\n    return value\n}}\n");
        let mir = compile_mir("component_types.avo", &source);
        let err = generate_wit(&mir, &WitOptions::for_module("component_types")).unwrap_err();
        assert!(err.contains("WIT export 'echo'"), "{err}");
        assert!(
            err.contains("unsupported by the WebAssembly component ABI"),
            "{err}"
        );
    }
}
