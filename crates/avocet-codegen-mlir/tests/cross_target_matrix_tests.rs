//! Week 39 4-Target Cross-Compilation MLIR/LLVM Matrix Verification (`x86_64`, `aarch64`,
//! `riscv64`, `wasm32-wasip2`).

use avocet_codegen_mlir::{
    CompileTarget, MlirLowerOptions, SimdTarget, TargetArch, emit_llvm_for_target,
};
use avocet_diag::SourceFile;

fn compile_mir(name: &str, code: &str) -> avocet_mir::MirProgram {
    let sf = SourceFile::new(name, code);
    let parsed = avocet_parser::parse(&sf);
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let hir = avocet_hir::lower_and_check(&sf, &parsed.program);
    assert!(hir.diagnostics.is_empty(), "{:?}", hir.diagnostics);
    let mir = avocet_mir::lower_and_check(&sf, &hir.program);
    assert!(mir.diagnostics.is_empty(), "{:?}", mir.diagnostics);
    mir.program
}

const PORTABLE_KERNEL_SRC: &str = r#"
pub struct Vec2 {
    pub x: i64
    pub y: i64
}

pub fn scale_add(a: [f32], b: [f32], alpha: f32) -> [f32]
    requires a.len == b.len
{
    return std.par.zip_map(a, b, |x, y| alpha * x + y)
}

pub fn sum_upto(n: i64) -> i64
    requires n >= 0
{
    let mut acc: i64 = 0
    let mut i: i64 = 1
    while i <= n {
        acc += i
        i += 1
    }
    return acc
}
"#;

#[test]
fn target_parser_maps_all_four_target_families_and_aliases() {
    assert_eq!(
        CompileTarget::parse("x86_64-unknown-linux-gnu").unwrap(),
        CompileTarget::X86_64Linux
    );
    assert_eq!(
        CompileTarget::parse("aarch64-unknown-linux-gnu").unwrap(),
        CompileTarget::Aarch64Linux
    );
    assert_eq!(
        CompileTarget::parse("aarch64-apple-darwin").unwrap(),
        CompileTarget::Aarch64Macos
    );
    assert_eq!(
        CompileTarget::parse("riscv64-unknown-linux-gnu").unwrap(),
        CompileTarget::Riscv64Linux
    );
    assert_eq!(
        CompileTarget::parse("riscv64gc-unknown-linux-gnu").unwrap(),
        CompileTarget::Riscv64Linux
    );
    assert_eq!(
        CompileTarget::parse("wasm32-wasip2").unwrap(),
        CompileTarget::Wasm32Wasip2
    );
    assert_eq!(CompileTarget::Aarch64Linux.arch(), TargetArch::Aarch64);
    assert_eq!(CompileTarget::Riscv64Linux.arch(), TargetArch::Riscv64);
    assert_eq!(
        CompileTarget::Aarch64Linux.default_simd(),
        Some(SimdTarget::ArmNeon)
    );
    assert_eq!(
        CompileTarget::Riscv64Linux.default_simd(),
        Some(SimdTarget::RiscvRvv)
    );
    assert!(CompileTarget::parse("mips64-unknown").is_err());
}

#[test]
fn single_source_lowers_cleanly_across_x86_64_arm64_riscv64_and_wasm32() {
    let mir = compile_mir("portable_kernel.avo", PORTABLE_KERNEL_SRC);
    let opts = MlirLowerOptions {
        module_name: "portable_kernel".to_string(),
        include_tests: false,
    };

    // 1. x86_64-unknown-linux-gnu (AVX2 8-wide f32)
    let x86 = emit_llvm_for_target(&mir, &opts, CompileTarget::X86_64Linux)
        .expect("x86_64-unknown-linux-gnu lowering");
    assert!(
        x86.llvm
            .llvm_ir
            .contains("target triple = \"x86_64-unknown-linux-gnu\"")
    );
    assert!(
        x86.llvm
            .llvm_ir
            .contains("target datalayout = \"e-m:e-p270:32:32")
    );
    assert!(x86.llvm.llvm_ir.contains("<8 x float>"));
    assert!(x86.llvm.llvm_ir.contains("@llvm.fma.v8f32"));
    assert_eq!(x86.llvm.bounds_traps, 0);

    // 2. aarch64-unknown-linux-gnu (ARM NEON 4-wide f32)
    let arm_linux = emit_llvm_for_target(&mir, &opts, CompileTarget::Aarch64Linux)
        .expect("aarch64-unknown-linux-gnu lowering");
    assert!(
        arm_linux
            .llvm
            .llvm_ir
            .contains("target triple = \"aarch64-unknown-linux-gnu\"")
    );
    assert!(
        arm_linux
            .llvm
            .llvm_ir
            .contains("target datalayout = \"e-m:e-i8:8:32")
    );
    assert!(arm_linux.llvm.llvm_ir.contains("<4 x float>"));
    assert!(arm_linux.llvm.llvm_ir.contains("@llvm.fma.v4f32"));
    assert_eq!(arm_linux.llvm.bounds_traps, 0);

    // 3. aarch64-apple-darwin (Apple Silicon Mach-O NEON)
    let arm_mac = emit_llvm_for_target(&mir, &opts, CompileTarget::Aarch64Macos)
        .expect("aarch64-apple-darwin lowering");
    assert!(
        arm_mac
            .llvm
            .llvm_ir
            .contains("target triple = \"arm64-apple-darwin\"")
    );
    assert!(
        arm_mac
            .llvm
            .llvm_ir
            .contains("target datalayout = \"e-m:o-i64:64")
    );
    assert!(arm_mac.llvm.llvm_ir.contains("@llvm.fma.v4f32"));

    // 4. riscv64-unknown-linux-gnu (RISC-V RVV scalable `[4]xf32` + `vscale`)
    let rv64 = emit_llvm_for_target(&mir, &opts, CompileTarget::Riscv64Linux)
        .expect("riscv64-unknown-linux-gnu lowering");
    assert!(
        rv64.llvm
            .llvm_ir
            .contains("target triple = \"riscv64-unknown-linux-gnu\"")
    );
    assert!(
        rv64.llvm
            .llvm_ir
            .contains("target datalayout = \"e-m:e-p:64:64")
    );
    assert!(rv64.llvm.llvm_ir.contains("<vscale x 4 x float>"));
    assert!(rv64.llvm.llvm_ir.contains("@llvm.vscale.i64()"));
    assert!(rv64.llvm.llvm_ir.contains("@llvm.fma.nxv4f32"));
    assert_eq!(rv64.llvm.bounds_traps, 0);

    // 5. wasm32-wasip2 (single-threaded non-atomic RC + cabi_realloc)
    let wasm = emit_llvm_for_target(&mir, &opts, CompileTarget::Wasm32Wasip2)
        .expect("wasm32-wasip2 lowering");
    assert!(
        wasm.llvm
            .llvm_ir
            .contains("target triple = \"wasm32-wasip2\"")
    );
    assert!(wasm.llvm.llvm_ir.contains("@cabi_realloc"));
    assert!(!wasm.llvm.llvm_ir.contains("atomicrmw"));
}
