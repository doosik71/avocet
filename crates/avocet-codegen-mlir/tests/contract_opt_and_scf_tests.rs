//! Week 28 `avocet.assume` Contract Range Propagation (100% Loop Bounds-Check Elimination)
//! & `avocet` → `scf` + `memref` + `arith` Progressive Lowering Tests.

use std::fs;
use std::path::{Path, PathBuf};

use avocet_codegen_mlir::{
    ContractOptStats, MlirLowerOptions, MlirModule, MlirPrintMode, ScfMemRefLowerStats,
    emit_scf_memref_mlir, verify_mlir_module_full,
};
use avocet_diag::SourceFile;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate lives under <root>/crates/avocet-codegen-mlir")
        .to_path_buf()
}

#[test]
fn while_bounds_facts_survive_only_checked_paths() {
    let (_, _, stats, lowered) = compile_scf_memref(
        "while_paths.avo",
        r#"
pub fn collect(xs: [i64], initial: i64, rounds: i64, reset: bool) -> i64 {
    let mut pos = initial
    let mut left = rounds
    let mut result = 0
    while left > 0 {
        result += xs[pos]
        if reset {
            pos = -1
        }
        result += xs[pos]
        result += xs[pos]
        left -= 1
    }
    return result
}
"#,
    );
    assert_eq!(stats.total_bounds_checks, 3);
    assert_eq!(stats.eliminated_bounds_checks, 1);
    assert_eq!(lowered.lowered_bounds_traps, 2);
}

fn compile_scf_memref(
    name: &str,
    code: &str,
) -> (MlirModule, String, ContractOptStats, ScfMemRefLowerStats) {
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
    let (module, text, opt_stats, lower_stats) =
        emit_scf_memref_mlir(&mir.program, &opts, MlirPrintMode::Generic)
            .unwrap_or_else(|e| panic!("scf/memref lowering failed for {name}: {e}"));
    let report = verify_mlir_module_full(&module)
        .unwrap_or_else(|e| panic!("full MLIR/mlir-opt verification failed for {name}: {e}"));
    assert!(report.builtin_verified);
    (module, text, opt_stats, lower_stats)
}

#[test]
fn eliminates_100_percent_bounds_checks_in_contracted_while_loop_and_lifts_to_scf_for() {
    let code = r#"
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

    let (module, text, opt_stats, lower_stats) = compile_scf_memref("dot_contracted.avo", code);

    // Exit criteria: 100% of bounds check branches eliminated in contracted loop!
    assert_eq!(
        opt_stats.total_bounds_checks, 2,
        "expected 2 checks (a[i], b[i])\n{text}"
    );
    assert_eq!(
        opt_stats.eliminated_bounds_checks, 2,
        "expected BOTH a[i] and b[i] checks eliminated via `requires a.len == b.len`\n{text}"
    );
    assert_eq!(opt_stats.retained_bounds_checks, 0);
    assert!((opt_stats.elimination_ratio() - 1.0).abs() < f64::EPSILON);

    let counts = module.dialect_op_counts();
    assert_eq!(
        counts.bounds_check, 0,
        "no avocet.bounds_check may remain\n{text}"
    );
    assert_eq!(
        counts.bounds_trap, 0,
        "0 bounds trap branches allowed\n{text}"
    );
    assert_eq!(
        counts.scf_if, 0,
        "0 scf.if bounds-check guards allowed\n{text}"
    );
    assert_eq!(
        counts.scf_for, 1,
        "counted while loop must lift to scf.for\n{text}"
    );
    assert!(lower_stats.bufferized_slots >= 2);
    assert!(lower_stats.memref_loads >= 2);
    assert!(lower_stats.memref_dims >= 1);

    // Verify authentic MLIR `scf` + `memref` + `arith` textual IR
    assert!(
        text.contains("memref<?xf64>"),
        "arrays must bufferize to memref<?xf64>:\n{text}"
    );
    assert!(text.contains("memref.alloca() : memref<i64>"));
    assert!(text.contains("memref.alloca() : memref<f64>"));
    assert!(text.contains("memref.dim "));
    assert!(text.contains("scf.for "));
    assert!(text.contains("memref.load "));
    assert!(text.contains("arith.mulf "));
    assert!(text.contains("arith.addf "));
    assert!(!text.contains("avocet.bounds_trap"));
}

#[test]
fn retains_bounds_check_trap_branch_when_contract_is_missing() {
    let code = r#"
pub fn dot_unchecked(a: [f64], b: [f64]) -> f64 {
    let mut i = 0
    let mut acc = 0.0
    while i < a.len {
        acc += a[i] * b[i]
        i += 1
    }
    return acc
}
"#;

    let (module, text, opt_stats, lower_stats) = compile_scf_memref("dot_unchecked.avo", code);

    // Without `requires a.len == b.len`, `a[i]` is safe by loop guard `i < a.len`,
    // while `b[i]` CANNOT be proven safe and MUST retain a runtime bounds-check branch!
    assert_eq!(opt_stats.total_bounds_checks, 2);
    assert_eq!(opt_stats.eliminated_bounds_checks, 1);
    assert_eq!(opt_stats.retained_bounds_checks, 1);
    assert_eq!(lower_stats.lowered_bounds_traps, 1);

    let counts = module.dialect_op_counts();
    assert_eq!(counts.scf_for, 1);
    assert_eq!(counts.scf_if, 1);
    assert_eq!(counts.bounds_trap, 1);
    assert!(text.contains("scf.if "));
    assert!(text.contains("\"avocet.bounds_trap\"()"));
}

#[test]
fn eliminates_100_percent_bounds_checks_for_scalar_requires_and_transitive_equality() {
    let code = r#"
pub fn sum_triple(a: [i64], b: [i64], c: [i64], idx: i64) -> i64
    requires idx >= 0
    requires idx < a.len
    requires a.len == b.len
    requires b.len == c.len
{
    return a[idx] + b[idx] + c[idx]
}
"#;

    let (module, text, opt_stats, lower_stats) = compile_scf_memref("triple_bce.avo", code);

    assert_eq!(opt_stats.total_bounds_checks, 3);
    assert_eq!(opt_stats.eliminated_bounds_checks, 3);
    assert_eq!(opt_stats.retained_bounds_checks, 0);
    assert_eq!(lower_stats.lowered_bounds_traps, 0);
    assert_eq!(module.dialect_op_counts().bounds_trap, 0);
    assert_eq!(module.dialect_op_counts().scf_if, 0);
    assert!(text.contains("memref<?xi64>"));
    assert!(text.contains("memref.load "));
}

#[test]
fn lowers_scale_add_par_zip_map_and_par_reduce_to_scf_for_memref_with_zero_bounds_checks() {
    let code = r#"
pub fn scale_add(a: [f32], b: [f32], alpha: f32) -> [f32]
    requires a.len == b.len
{
    return std.par.zip_map(a, b, |x, y| alpha * x + y)
}

pub fn sum_vec(xs: [f64]) -> f64 {
    return std.par.reduce(xs, 0.0, |acc, x| acc + x)
}
"#;

    let (module, text, opt_stats, lower_stats) = compile_scf_memref("par_scale_add.avo", code);

    assert!(opt_stats.proven_len_equalities >= 1);
    assert_eq!(
        lower_stats.lowered_bounds_traps, 0,
        "requires a.len == b.len must eliminate zip_map bounds trap:\n{text}"
    );
    let counts = module.dialect_op_counts();
    assert_eq!(
        counts.scf_for, 2,
        "expected scf.for for zip_map and reduce:\n{text}"
    );
    assert_eq!(counts.bounds_trap, 0);
    assert!(text.contains("memref.alloc("));
    assert!(text.contains("memref<?xf32>"));
    assert!(text.contains("iter_args("));
    assert!(text.contains("scf.yield "));

    // Contrast: `zip_map` WITHOUT `requires a.len == b.len` MUST emit 1 bounds trap!
    let unchecked_zip = r#"
pub fn zip_unchecked(a: [f32], b: [f32]) -> [f32] {
    return std.par.zip_map(a, b, |x, y| x + y)
}
"#;
    let (_, u_text, _, u_lower) = compile_scf_memref("zip_unchecked.avo", unchecked_zip);
    assert_eq!(
        u_lower.lowered_bounds_traps, 1,
        "uncontracted zip_map must keep bounds check:\n{u_text}"
    );
}

#[test]
fn lowers_bulk_ui_pass_suite_to_verified_scf_memref_mlir() {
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
        let (module, text, _, _) = compile_scf_memref(file_name, &code);
        assert!(!module.functions.is_empty());
        assert!(text.starts_with("module @"));
    }
}
