//! Week 29 MLIR → LLVM Dialect / LLVM IR (`.ll`), MVS `noalias` Parameter Attributes,
//! and `-O3` Object Compiler Tests.

use std::fs;
use std::path::{Path, PathBuf};

use avocet_codegen_mlir::{
    LlvmToolStatus, MlirLowerOptions, ReleasePipelineReport, compile_llvm_ir_to_object,
    emit_llvm_release, verify_llvm_ir,
};
use avocet_diag::SourceFile;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate lives under <root>/crates/avocet-codegen-mlir")
        .to_path_buf()
}

fn compile_release(name: &str, code: &str) -> ReleasePipelineReport {
    let src = SourceFile::new(name, code);
    let parsed = avocet_parser::parse(&src);
    assert!(
        parsed.diagnostics.is_empty(),
        "parse errors in {name}: {:#?}",
        parsed.diagnostics
    );
    let hir = avocet_hir::lower_and_check(&src, &parsed.program);
    assert!(
        hir.diagnostics.is_empty(),
        "HIR errors in {name}: {:#?}",
        hir.diagnostics
    );
    let mir = avocet_mir::lower_and_check(&src, &hir.program);
    assert!(
        !mir.has_errors(),
        "MIR errors in {name}: {:#?}",
        mir.diagnostics
    );

    let opts = MlirLowerOptions {
        module_name: name.replace(['.', '/', '-'], "_"),
        include_tests: false,
    };
    let report = emit_llvm_release(&mir.program, &opts)
        .unwrap_or_else(|e| panic!("Release MLIR->LLVM pipeline failed for {name}: {e}"));
    verify_llvm_ir(&report.llvm.llvm_ir)
        .unwrap_or_else(|e| panic!("LLVM IR verify failed for {name}: {e}"));

    // If `clang` or `llc` is available on the host/CI, also compile to a real `-O3` object!
    let obj_status = compile_llvm_ir_to_object(&report.llvm.llvm_ir)
        .unwrap_or_else(|e| panic!("LLVM -O3 object compile failed for {name}: {e}"));
    if let LlvmToolStatus::Compiled { object_bytes, .. } = obj_status {
        assert!(
            !object_bytes.is_empty(),
            "LLVM -O3 produced empty object file for {name}"
        );
    }

    report
}

#[test]
fn assigns_mvs_noalias_attributes_on_mut_borrowed_and_owned_params() {
    let code = r#"
pub struct Node {
    pub val: i64
    pub next: Node?
}

pub fn swap_add(a: mut i64, b: mut i64) {
    a += b
}

pub fn increment_head(node: Node) -> Node {
    return Node { val: node.val + 1, next: node.next }
}

pub fn dot_product(a: [f64], b: [f64]) -> f64
    requires a.len == b.len
{
    let mut i = 0
    let mut acc = 0.0
    while i < a.len {
        acc += a[i] * b[i]
        i += 1
    }
    return acc
}
"#;

    let report = compile_release("mvs_noalias_suite.avo", code);
    let na = report.llvm.noalias_stats;
    assert_eq!(
        na.mut_noalias_params, 2,
        "a and b in swap_add must be mut noalias"
    );
    assert_eq!(
        na.owned_noalias_params, 1,
        "node in increment_head must be owned noalias"
    );
    assert_eq!(
        na.borrowed_readonly_noalias_params, 2,
        "a and b in dot_product must be borrowed readonly noalias"
    );
    assert_eq!(na.total_noalias_params, 5);

    // Verify MLIR `llvm` dialect attributes
    let mlir_llvm = &report.llvm.llvm_dialect_mlir;
    assert!(mlir_llvm.contains(
        "llvm.func @swap_add(%arg0: !llvm.ptr {llvm.noalias}, %arg1: !llvm.ptr {llvm.noalias})"
    ));
    assert!(
        mlir_llvm
            .contains("llvm.func @increment_head(%arg0: !llvm.ptr {llvm.noalias}) -> !llvm.ptr")
    );
    assert!(mlir_llvm.contains("llvm.func @dot_product(%arg0: !llvm.ptr {llvm.noalias, llvm.readonly}, %arg1: !llvm.ptr {llvm.noalias, llvm.readonly}) -> f64"));

    // Verify textual LLVM IR (`.ll`) attributes, `@llvm.assume`, Perceus calls, and 0 bounds traps
    let ll = &report.llvm.llvm_ir;
    assert!(ll.contains("define void @swap_add(ptr noalias %arg0.ptr, ptr noalias %arg1.ptr)"));
    assert!(ll.contains("define ptr @increment_head(ptr noalias %arg0)"));
    assert!(ll.contains(
        "define double @dot_product(ptr noalias readonly %arg0, ptr noalias readonly %arg1)"
    ));
    assert!(ll.contains("call void @llvm.assume(i1 "));
    assert!(ll.contains("call ptr @avocet_drop_reuse(ptr "));
    assert!(ll.contains("call ptr @avocet_alloc_at(ptr "));
    assert!(ll.contains("getelementptr inbounds double, ptr "));
    assert!(ll.contains("fmul double "));
    assert!(ll.contains("fadd double "));
    assert_eq!(report.llvm.bounds_traps, 0);
    assert!(!ll.contains("avocet_aot_trap(i64 9001)"));
}

#[test]
fn lowers_bank_contract_and_scale_add_to_verified_llvm_ir_with_noalias_and_assume() {
    let code = r#"
pub fn withdraw(balance: mut i64, amount: i64) -> i64
    requires amount > 0
    requires balance >= amount
    ensures balance == old(balance) - amount
    ensures result == balance
{
    balance -= amount
    return balance
}

pub fn scale_add(a: [f32], b: [f32], alpha: f32) -> [f32]
    requires a.len == b.len
{
    return std.par.zip_map(a, b, |x, y| alpha * x + y)
}
"#;

    let report = compile_release("release_contracts.avo", code);
    assert!(report.llvm.assume_intrinsics >= 3);
    assert_eq!(report.llvm.bounds_traps, 0);

    let ll = &report.llvm.llvm_ir;
    assert!(ll.contains("define i64 @withdraw(ptr noalias %arg0.ptr, i64 %arg1)"));
    assert!(ll.contains(
        "define ptr @scale_add(ptr noalias readonly %arg0, ptr noalias readonly %arg1, float %arg2)"
    ));
    assert!(ll.contains("declare void @llvm.assume(i1)"));
    assert!(ll.contains("call ptr @avocet_list_new(i64 "));
    assert!(ll.contains("getelementptr inbounds float, ptr "));
}

#[test]
fn lowers_bulk_ui_pass_suite_to_verified_llvm_ir() {
    let pass_dir = workspace_root().join("tests").join("ui").join("pass");
    let files = [
        "bank_ok.avo",
        "bank_contract.avo",
        "struct_temperature_invariant.avo",
        "perceus_liveness_and_borrowing.avo",
        "perceus_fbip_and_elision.avo",
        "escape_analysis_stack_promotion.avo",
        "defer_and_invariant_cfg.avo",
        "async_task_scope_fetch_pair.avo",
        "atomic_rc_promote_spawn.avo",
        "arena_cyclic_graph.avo",
        "jit_temperature_and_generics.avo",
        "jit_node_fbip_native.avo",
        "jit_load_config_native.avo",
        "mlir_contract_loop_bce.avo",
    ];

    for file_name in files {
        let path = pass_dir.join(file_name);
        let code = fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
        let report = compile_release(file_name, &code);
        assert!(report.llvm.llvm_ir.contains("target triple = "));
        assert!(report.llvm.llvm_dialect_mlir.starts_with("module @"));
    }
}
