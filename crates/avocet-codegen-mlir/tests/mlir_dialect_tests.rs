//! Week 27 `avocet` MLIR Dialect Emission, SSA Dominance Verifier, and `mlir-opt` Tests.

use std::fs;
use std::path::{Path, PathBuf};

use avocet_codegen_mlir::{
    MlirBlock, MlirFunc, MlirLowerOptions, MlirModule, MlirOp, MlirParam, MlirPrintMode,
    MlirTerminator, MlirType, MlirValue, emit_avocet_mlir, lower_mir_to_mlir, verify_mlir_module,
    verify_mlir_module_full,
};
use avocet_diag::SourceFile;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate lives under <root>/crates/avocet-codegen-mlir")
        .to_path_buf()
}

fn compile_to_mlir(name: &str, code: &str) -> (MlirModule, String, String) {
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
    let (module, generic) = emit_avocet_mlir(&mir.program, &opts, MlirPrintMode::Generic)
        .unwrap_or_else(|e| panic!("MLIR emission/verification failed for {name}: {e}"));
    let report = verify_mlir_module_full(&module)
        .unwrap_or_else(|e| panic!("full MLIR/mlir-opt verification failed for {name}: {e}"));
    assert!(report.builtin_verified);
    let pretty = module.print(MlirPrintMode::Pretty);
    (module, generic, pretty)
}

#[test]
fn emits_verified_avocet_mlir_for_fbip_drop_reuse_and_alloc_at() {
    let code = r#"
pub struct Node {
    pub val: i64
    pub next: Node?
}

pub fn increment_head(node: Node) -> Node {
    return Node { val: node.val + 1, next: node.next }
}
"#;

    let (module, generic, pretty) = compile_to_mlir("fbip_node.avo", code);
    let counts = module.dialect_op_counts();
    assert!(
        counts.drop_reuse >= 1,
        "expected >= 1 avocet.drop_reuse op, got {counts:?}\n{generic}"
    );
    assert!(
        counts.alloc_at >= 2,
        "expected >= 2 avocet.alloc_at ops (reuse fast-path + cow slow-path), got {counts:?}\n{generic}"
    );

    // Check generic `mlir-opt` syntax
    assert!(generic.contains("module @fbip_node_avo {"));
    assert!(
        generic.contains(
            "func.func @increment_head(%arg0: !avocet.obj {avocet.name = \"node\", avocet.ownership = \"owned\"}) -> !avocet.obj"
        ),
        "unexpected increment_head signature:\n{generic}"
    );
    assert!(generic.contains("\"avocet.drop_reuse\"("));
    assert!(generic.contains(") -> !avocet.token"));
    assert!(generic.contains("\"avocet.token_is_valid\"("));
    assert!(generic.contains("cf.cond_br "));
    assert!(generic.contains("\"avocet.alloc_at\"("));
    assert!(generic.contains("mode = \"reuse\""));
    assert!(generic.contains("mode = \"cow\""));
    assert!(generic.contains("func.return "));

    // Check RFC-0003 pretty syntax
    assert!(pretty.contains("avocet.drop_reuse "));
    assert!(pretty.contains("avocet.alloc_at "));
}

#[test]
fn emits_verified_avocet_mlir_for_contracts_assume_and_assert_with_noalias() {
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
"#;

    let (module, generic, pretty) = compile_to_mlir("bank_contract.avo", code);
    let counts = module.dialect_op_counts();
    assert_eq!(counts.assume, 2, "expected 2 avocet.assume ops\n{generic}");
    assert_eq!(counts.assert, 2, "expected 2 avocet.assert ops\n{generic}");

    // `balance: mut i64` carries `avocet.noalias = true` (preparing for Week 29 LLVM `noalias`)
    assert!(generic.contains("avocet.ownership = \"mut\", avocet.noalias = true"));
    // Simple `requires` contracts lower to concrete `arith.cmpi` feeding `avocet.assume`!
    assert!(generic.contains("arith.cmpi sgt,"));
    assert!(generic.contains("arith.cmpi sge,"));
    assert!(generic.contains("\"avocet.assume\"("));
    assert!(generic.contains("\"avocet.assert\"("));
    assert!(generic.contains("\"avocet.old\"("));

    assert!(pretty.contains("avocet.assume "));
    assert!(pretty.contains("avocet.assert "));
}

#[test]
fn emits_verified_avocet_mlir_for_task_scope_and_atomic_promotion() {
    let code = r#"
pub struct Config {
    pub host: str
    pub port: i64
    pub tags: [str]
}

pub async fn parallel_work(cfg: Config, bonus: i64) -> (i64, i64) {
    return await task.scope(|s| async {
        let t1 = s.spawn(|| cfg.port + bonus)
        let t2 = s.spawn(|| cfg.tags.len)
        return (await t1, await t2)
    })
}
"#;

    let (module, generic, pretty) = compile_to_mlir("task_scope_promote.avo", code);
    let counts = module.dialect_op_counts();
    assert!(
        counts.promote_atomic >= 1,
        "expected >= 1 avocet.promote_atomic op\n{generic}"
    );
    assert!(
        counts.task_scope >= 1,
        "expected >= 1 avocet.task.scope op\n{generic}"
    );

    assert!(generic.contains("\"avocet.promote_atomic\"("));
    assert!(generic.contains("promote_fn = \"__avocet_promote_Config\""));
    assert!(generic.contains("\"avocet.task.scope\"("));
    assert!(generic.contains("func.func private @__avocet_promote_Config("));
    assert!(generic.contains("\"avocet.header_promote_00_to_01\"("));
    assert!(pretty.contains("avocet.promote_atomic "));
}

#[test]
fn emits_verified_avocet_mlir_for_bulk_ui_pass_suite() {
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
    ];

    for file_name in files {
        let path = pass_dir.join(file_name);
        let code = fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
        let (module, generic, _) = compile_to_mlir(file_name, &code);
        assert!(
            !module.functions.is_empty(),
            "expected lowered functions in {file_name}"
        );
        assert!(generic.starts_with("module @"));
    }
}

#[test]
fn verifier_catches_ssa_dominance_and_type_violations() {
    // 1. Non-dominating SSA use across sibling blocks
    let bad_dom = MlirModule {
        name: "bad_dom".to_string(),
        functions: vec![MlirFunc {
            name: "f".to_string(),
            is_private: false,
            params: vec![MlirParam {
                value: MlirValue("arg0".to_string()),
                ty: MlirType::I1,
                attrs: Vec::new(),
            }],
            return_ty: Some(MlirType::I64),
            attrs: Vec::new(),
            blocks: vec![
                MlirBlock {
                    label: "bb0".to_string(),
                    ops: Vec::new(),
                    terminator: MlirTerminator::CondBr {
                        cond: MlirValue("arg0".to_string()),
                        then_target: "bb1".to_string(),
                        else_target: "bb2".to_string(),
                    },
                },
                MlirBlock {
                    label: "bb1".to_string(),
                    ops: vec![MlirOp::ConstInt {
                        result: MlirValue("0".to_string()),
                        value: 10,
                        ty: MlirType::I64,
                    }],
                    terminator: MlirTerminator::Br {
                        target: "bb2".to_string(),
                    },
                },
                MlirBlock {
                    label: "bb2".to_string(),
                    ops: Vec::new(),
                    terminator: MlirTerminator::Return {
                        value: Some((MlirValue("0".to_string()), MlirType::I64)),
                    },
                },
            ],
        }],
    };
    let dom_err = verify_mlir_module(&bad_dom).unwrap_err();
    assert!(
        dom_err.contains("does not dominate"),
        "expected dominance error, got: {dom_err}"
    );

    // 2. Type mismatch: `avocet.assume` expects `i1`, given `i64`
    let bad_assume = MlirModule {
        name: "bad_assume".to_string(),
        functions: vec![MlirFunc {
            name: "g".to_string(),
            is_private: false,
            params: vec![MlirParam {
                value: MlirValue("arg0".to_string()),
                ty: MlirType::I64,
                attrs: Vec::new(),
            }],
            return_ty: None,
            attrs: Vec::new(),
            blocks: vec![MlirBlock {
                label: "bb0".to_string(),
                ops: vec![MlirOp::AvocetAssume {
                    cond: MlirValue("arg0".to_string()),
                    contract_kind: "requires".to_string(),
                    expr_text: "arg0".to_string(),
                }],
                terminator: MlirTerminator::Return { value: None },
            }],
        }],
    };
    let ty_err = verify_mlir_module(&bad_assume).unwrap_err();
    assert!(
        ty_err.contains("type mismatch"),
        "expected type mismatch error, got: {ty_err}"
    );

    // 3. Lowering a program with `dup` / `drop` verifies cleanly
    let dup_code = r#"
pub struct Boxed {
    pub x: i64
}

pub fn clone_pair(b: Boxed) -> (Boxed, Boxed) {
    return (b, b)
}
"#;
    let src = SourceFile::new("dup_pair.avo", dup_code);
    let parsed = avocet_parser::parse(&src);
    let hir = avocet_hir::lower_and_check(&src, &parsed.program);
    let mir = avocet_mir::lower_and_check(&src, &hir.program);
    let module = lower_mir_to_mlir(&mir.program, &MlirLowerOptions::default());
    verify_mlir_module(&module).unwrap();
    assert!(
        module.dialect_op_counts().dup >= 1,
        "expected avocet.dup for shared borrowed parameter escape:\n{}",
        module.print(MlirPrintMode::Generic)
    );
}
