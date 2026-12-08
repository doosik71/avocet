//! Week 37 MLIR `linalg` → One-Shot Bufferization → `affine` → `vector` SIMD Test Suite
//! (RFC-0003 §4.1 & §5).

use std::fs;
use std::path::Path;

use avocet_codegen_mlir::{
    MlirLowerOptions, MlirPrintMode, SimdTarget, emit_linalg_mlir, emit_llvm_release,
    emit_simd_llvm_release, emit_simd_mlir,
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

const SCALE_ADD_SRC: &str = r#"
pub fn scale_add(a: [f32], b: [f32], alpha: f32) -> [f32]
    requires a.len == b.len
{
    return std.par.zip_map(a, b, |x, y| alpha * x + y)
}
"#;

#[test]
fn scale_add_lowers_to_rfc0003_linalg_generic_with_assume_and_zero_bounds_traps() {
    let mir = compile_mir("scale_add.avo", SCALE_ADD_SRC);
    let opts = MlirLowerOptions {
        module_name: "scale_add".to_string(),
        include_tests: false,
    };

    let (module, text, _opt_stats, linalg_stats) =
        emit_linalg_mlir(&mir, &opts, MlirPrintMode::Pretty).expect("linalg MLIR lowering");

    assert_eq!(linalg_stats.par_maps_lowered, 1);
    assert_eq!(linalg_stats.eliminated_zip_bounds_checks, 1);
    let counts = module.dialect_op_counts();
    assert_eq!(counts.linalg_generic, 1);
    assert_eq!(counts.bounds_trap, 0);
    assert_eq!(counts.par_map, 0);

    // Verify RFC-0003 §5.2 canonical structure verbatim.
    assert!(text.contains("tensor.dim"), "missing tensor.dim:\n{text}");
    assert!(
        text.contains("tensor.empty("),
        "missing tensor.empty:\n{text}"
    );
    assert!(
        text.contains("linalg.generic"),
        "missing linalg.generic:\n{text}"
    );
    assert!(
        text.contains("iterator_types = [\"parallel\"]"),
        "missing parallel iterator_types:\n{text}"
    );
    assert!(
        text.contains("arith.mulf"),
        "missing captured mulf in linalg body:\n{text}"
    );
    assert!(
        text.contains("arith.addf"),
        "missing captured addf in linalg body:\n{text}"
    );
    assert!(
        text.contains("linalg.yield"),
        "missing linalg.yield:\n{text}"
    );
    assert!(
        text.contains("avocet.assume"),
        "missing contract avocet.assume:\n{text}"
    );
}

#[test]
fn scale_add_auto_vectorizes_for_avx512_avx2_arm_neon_and_riscv_rvv() {
    let mir = compile_mir("scale_add.avo", SCALE_ADD_SRC);
    let opts = MlirLowerOptions {
        module_name: "scale_add".to_string(),
        include_tests: false,
    };

    // 1. x86-64 AVX-512 (16-wide f32)
    let (m512, t512, _, s512) =
        emit_simd_mlir(&mir, &opts, SimdTarget::Avx512, MlirPrintMode::Pretty)
            .expect("AVX-512 SIMD lowering");
    assert_eq!(s512.vectorize.parallel_loops_vectorized, 1);
    assert_eq!(s512.vectorize.affine_for_loops, 1);
    assert_eq!(s512.vectorize.tail_epilogue_loops, 1);
    assert_eq!(s512.vectorize.fma_ops_emitted, 1);
    assert_eq!(m512.dialect_op_counts().vector_fma, 1);
    assert!(
        t512.contains("memref<?xf32>"),
        "missing bufferized memref:\n{t512}"
    );
    assert!(
        t512.contains("step 16"),
        "expected AVX-512 step 16:\n{t512}"
    );
    assert!(
        t512.contains("vector.broadcast"),
        "expected hoisted broadcast:\n{t512}"
    );
    assert!(
        t512.contains("vector.load"),
        "expected vector.load:\n{t512}"
    );
    assert!(t512.contains("vector.fma"), "expected vector.fma:\n{t512}");
    assert!(
        t512.contains("vector<16xf32>"),
        "expected vector<16xf32>:\n{t512}"
    );
    assert!(
        t512.contains("vector.store"),
        "expected vector.store:\n{t512}"
    );
    assert!(
        t512.contains("scf.for"),
        "expected scalar tail scf.for:\n{t512}"
    );

    let rel512 =
        emit_simd_llvm_release(&mir, &opts, SimdTarget::Avx512).expect("AVX-512 LLVM release");
    assert!(
        rel512.llvm.llvm_ir.contains("<16 x float>"),
        "expected <16 x float> in LLVM IR:\n{}",
        rel512.llvm.llvm_ir
    );
    assert!(
        rel512.llvm.llvm_ir.contains("@llvm.fma.v16f32"),
        "expected @llvm.fma.v16f32 intrinsic:\n{}",
        rel512.llvm.llvm_ir
    );
    assert!(
        rel512.llvm.llvm_ir.contains("noalias readonly"),
        "expected MVS noalias readonly params:\n{}",
        rel512.llvm.llvm_ir
    );
    assert!(
        rel512.llvm.llvm_ir.contains("@llvm.assume"),
        "expected @llvm.assume:\n{}",
        rel512.llvm.llvm_ir
    );
    assert_eq!(rel512.llvm.bounds_traps, 0);

    // 2. x86-64 AVX2 (8-wide f32)
    let (_, t256, _, s256) = emit_simd_mlir(&mir, &opts, SimdTarget::Avx2, MlirPrintMode::Pretty)
        .expect("AVX2 SIMD lowering");
    assert_eq!(s256.vectorize.fma_ops_emitted, 1);
    assert!(t256.contains("step 8"), "expected AVX2 step 8:\n{t256}");
    assert!(
        t256.contains("vector<8xf32>"),
        "expected vector<8xf32>:\n{t256}"
    );

    // 3. ARM64 NEON (4-wide f32)
    let (_, tneon, _, sneon) =
        emit_simd_mlir(&mir, &opts, SimdTarget::ArmNeon, MlirPrintMode::Pretty)
            .expect("ARM NEON SIMD lowering");
    assert_eq!(sneon.vectorize.fma_ops_emitted, 1);
    assert!(tneon.contains("step 4"), "expected NEON step 4:\n{tneon}");
    assert!(
        tneon.contains("vector<4xf32>"),
        "expected vector<4xf32>:\n{tneon}"
    );
    let rel_neon =
        emit_simd_llvm_release(&mir, &opts, SimdTarget::ArmNeon).expect("NEON LLVM release");
    assert!(
        rel_neon.llvm.llvm_ir.contains("@llvm.fma.v4f32"),
        "expected @llvm.fma.v4f32:\n{}",
        rel_neon.llvm.llvm_ir
    );

    // 4. RISC-V RVV (scalable `[4]xf32` with `vector.vscale`)
    let (_, trvv, _, srvv) =
        emit_simd_mlir(&mir, &opts, SimdTarget::RiscvRvv, MlirPrintMode::Pretty)
            .expect("RISC-V RVV SIMD lowering");
    assert_eq!(srvv.vectorize.scalable_rvv_loops, 1);
    assert_eq!(srvv.vectorize.fma_ops_emitted, 1);
    assert!(
        trvv.contains("vector.vscale : index"),
        "expected vector.vscale:\n{trvv}"
    );
    assert!(
        trvv.contains("vector<[4]xf32>"),
        "expected scalable vector<[4]xf32>:\n{trvv}"
    );
    let rel_rvv =
        emit_simd_llvm_release(&mir, &opts, SimdTarget::RiscvRvv).expect("RVV LLVM release");
    assert!(
        rel_rvv.llvm.llvm_ir.contains("<vscale x 4 x float>"),
        "expected <vscale x 4 x float>:\n{}",
        rel_rvv.llvm.llvm_ir
    );
    assert!(
        rel_rvv.llvm.llvm_ir.contains("@llvm.vscale.i64()"),
        "expected @llvm.vscale.i64():\n{}",
        rel_rvv.llvm.llvm_ir
    );
    assert!(
        rel_rvv.llvm.llvm_ir.contains("@llvm.fma.nxv4f32"),
        "expected @llvm.fma.nxv4f32:\n{}",
        rel_rvv.llvm.llvm_ir
    );
}

#[test]
fn par_reduce_vectorizes_with_vector_reduction_and_llvm_intrinsic() {
    let src = r#"
pub fn sum_f64(xs: [f64]) -> f64 {
    return std.par.reduce(xs, 0.0, |acc, x| acc + x)
}

pub fn sum_i64(xs: [i64]) -> i64 {
    return std.par.reduce(xs, 0, |acc, x| acc + x)
}
"#;
    let mir = compile_mir("par_reduce.avo", src);
    let opts = MlirLowerOptions {
        module_name: "par_reduce".to_string(),
        include_tests: false,
    };

    let (m, text, _, stats) =
        emit_simd_mlir(&mir, &opts, SimdTarget::Avx512, MlirPrintMode::Pretty)
            .expect("AVX-512 reduction SIMD");
    assert_eq!(stats.linalg.par_reduces_lowered, 2);
    assert_eq!(stats.vectorize.reduction_loops_vectorized, 2);
    assert_eq!(stats.vectorize.vector_reductions_emitted, 2);
    assert_eq!(m.dialect_op_counts().vector_reduction, 2);
    assert!(
        text.contains("vector.reduction <add>"),
        "missing vector.reduction:\n{text}"
    );
    assert!(
        text.contains("vector<8xf64>"),
        "missing 8-wide f64 vector:\n{text}"
    );
    assert!(
        text.contains("vector<8xi64>"),
        "missing 8-wide i64 vector:\n{text}"
    );

    let rel = emit_simd_llvm_release(&mir, &opts, SimdTarget::Avx512).expect("reduction LLVM IR");
    assert!(
        rel.llvm.llvm_ir.contains("@llvm.vector.reduce.fadd.v8f64"),
        "missing fadd vector reduce intrinsic:\n{}",
        rel.llvm.llvm_ir
    );
    assert!(
        rel.llvm.llvm_ir.contains("@llvm.vector.reduce.add.v8i64"),
        "missing i64 vector reduce intrinsic:\n{}",
        rel.llvm.llvm_ir
    );
}

#[test]
fn consecutive_par_maps_and_dot_product_fuse_with_zero_intermediate_buffer() {
    let src = r#"
pub fn fused_saxpy(a: [f32], b: [f32], alpha: f32) -> [f32]
    requires a.len == b.len
{
    let scaled = std.par.map(a, |x| alpha * x)
    return std.par.zip_map(scaled, b, |u, y| u + y)
}

pub fn fused_dot(a: [f64], b: [f64]) -> f64
    requires a.len == b.len
{
    let prods = std.par.zip_map(a, b, |x, y| x * y)
    return std.par.reduce(prods, 0.0, |acc, v| acc + v)
}
"#;
    let mir = compile_mir("fusion.avo", src);
    let opts = MlirLowerOptions {
        module_name: "fusion".to_string(),
        include_tests: false,
    };

    let (_, text, _, stats) = emit_simd_mlir(&mir, &opts, SimdTarget::Avx2, MlirPrintMode::Pretty)
        .expect("fused SIMD lowering");

    // `scaled` + `zip_map` fused into 1 parallel loop; `prods` + `reduce` fused into 1 reduction!
    assert_eq!(
        stats.linalg.fused_par_maps, 1,
        "expected map+zip_map fusion: {:?}",
        stats.linalg
    );
    assert_eq!(
        stats.linalg.fused_map_reduces, 1,
        "expected zip_map+reduce dot fusion: {:?}",
        stats.linalg
    );
    // Only ONE memref.alloc total (for `fused_saxpy` output; `fused_dot` allocates 0 buffers!).
    assert_eq!(
        stats.bufferize.tensor_empties_allocated, 1,
        "expected 0 intermediate allocations: {:?}",
        stats.bufferize
    );
    // Both fused kernels contract into `vector.fma` (2 FMA ops total)!
    assert_eq!(
        stats.vectorize.fma_ops_emitted, 2,
        "expected vector.fma in both fused_saxpy and fused_dot:\n{text}"
    );
    assert!(
        text.contains("vector.fma") && text.contains("vector.reduction <add>"),
        "expected fused FMA + reduction:\n{text}"
    );
}

#[test]
fn stdlib_par_module_compiles_and_lowers_all_simd_kernels_cleanly() {
    let par_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .unwrap()
        .join("stdlib/std/par.avo");
    let src = fs::read_to_string(&par_path).expect("stdlib/std/par.avo exists");
    let mir = compile_mir("stdlib/std/par.avo", &src);

    let opts = MlirLowerOptions {
        module_name: "std_par".to_string(),
        include_tests: false,
    };
    let rel = emit_llvm_release(&mir, &opts).expect("std/par.avo MLIR->SIMD->LLVM release");
    let simd = rel.simd.expect("std/par.avo triggers SIMD pipeline");
    assert!(simd.vectorize.parallel_loops_vectorized >= 2);
    assert!(simd.vectorize.reduction_loops_vectorized >= 5);
    assert!(simd.vectorize.fma_ops_emitted >= 4);
    assert!(simd.linalg.fused_map_reduces >= 2);
    assert!(rel.llvm.llvm_ir.contains("@llvm.fma."));
    assert!(rel.llvm.llvm_ir.contains("@llvm.vector.reduce."));
}
