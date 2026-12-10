//! Avocet MLIR Backend & Dedicated `avocet` Dialect (`avocet-codegen-mlir`)
//! (Week 27, RFC-0003).
//!
//! Lowers verified Avocet MIR ([`avocet_mir::MirProgram`]) into the target-independent
//! `avocet` MLIR dialect (`avocet.dup`, `avocet.drop`, `avocet.drop_reuse`, `avocet.alloc_at`,
//! `avocet.promote_atomic`, `avocet.assume`, `avocet.assert`, `avocet.par_map`,
//! `avocet.par_reduce`, `avocet.task.scope`, `avocet.task.spawn`), verifies SSA dominance and
//! dialect invariants, and emits textual MLIR IR accepted by `mlir-opt --allow-unregistered-dialect`.

mod bounds_flow;
pub mod contract_opt;
pub mod dialect;
mod fat_binary;
pub mod gpu_nvptx;
pub mod gpu_outline;
pub mod gpu_spirv;
pub mod hot_opt;
pub mod linalg_vector_lower;
pub mod llvm_lower;
pub mod lower;
mod native_release;
pub mod noalias;
pub mod scf_memref_lower;
pub mod target;
pub mod verifier;
pub mod wasm_emit;
pub mod wasm_lower;
mod wasm_pool;
pub mod wit;

pub use contract_opt::{ContractOptStats, RangeEnv, SymTerm, run_contract_range_opt_pass};
pub use dialect::{
    ArithFloatBinOp, ArithIntBinOp, CmpFPred, CmpIPred, DialectOpCounts, MlirAttr, MlirBlock,
    MlirFunc, MlirModule, MlirOp, MlirParam, MlirPrintMode, MlirTerminator, MlirType, MlirValue,
    ParKernelRegion, VectorReductionKind, format_mlir_sym,
};
pub use fat_binary::emit_fat_binary;
pub use gpu_nvptx::{
    PTX_TARGET, PTX_VERSION, assemble_cubin_with_ptxas, compile_nvvm_with_llc, emit_nvvm_ir,
    emit_ptx,
};
pub use gpu_outline::{
    GPU_BLOCK_SIZE, GPU_MODULE_NAME, GpuKernel, GpuKernelSafetyError, GpuModule, GpuOutlineStats,
    GpuParam, GpuScalar, GpuSkip, outline_gpu_kernels, print_gpu_container,
};
pub use gpu_spirv::{
    SPIRV_VERSION, SpirvKernelBinary, SpirvSummary, emit_msl, emit_spirv, emit_spirv_kernel,
    push_constant_layout, validate_spirv,
};
pub use hot_opt::{
    HotLoopOptStats, MLIR_ALWAYSINLINE_MAX_OPS, MLIR_INLINEHINT_MAX_OPS, run_hot_loop_opt_pass,
};
pub use linalg_vector_lower::{
    BufferizeStats, LinalgLowerStats, SimdPipelineStats, SimdTarget, VectorizeStats,
    lower_linalg_to_affine_vector, lower_par_to_linalg, run_one_shot_bufferization,
};
pub use llvm_lower::{
    LlvmEmitReport, LlvmToolStatus, compile_llvm_ir_to_object, compile_llvm_ir_with,
    emit_llvm_dialect_mlir, emit_llvm_ir, emit_llvm_ir_for_target, find_llvm_o3_compiler,
    lower_to_llvm_ir, lower_to_llvm_ir_for_target, mlir_ty_to_llvm_ir, verify_llvm_ir,
};
pub use lower::{MlirLowerOptions, lower_mir_to_mlir, ty_to_mlir};
pub use native_release::{native_release_ir, prepare_native_release};
pub use noalias::{NoAliasStats, apply_mvs_noalias_attributes, is_pointer_param};
pub use scf_memref_lower::{ScfMemRefLowerStats, lower_avocet_to_scf_memref};
pub use target::{CompileTarget, TargetArch};
pub use verifier::{
    MlirOptStatus, MlirVerifyReport, find_mlir_opt, verify_mlir_module, verify_mlir_module_full,
    verify_with_mlir_opt,
};
pub use wasm_emit::{WasmBinaryOutput, emit_wasm_binaries, wrap_as_wasm_component};
pub use wasm_lower::{WasmRcStats, emit_wasm32_llvm_ir, lower_wasm_single_thread_rc};
pub use wit::{WitGenerationReport, WitOptions, generate_wit, to_wit_ident, ty_to_wit, verify_wit};

use avocet_mir::MirProgram;

/// End-to-end summary of the Week 29–37 Release compilation pipeline
/// (`avocet` MIR → `avocet` MLIR → `contract_opt` BCE → `linalg` → One-Shot Bufferization →
/// `affine`/`vector` SIMD → `scf`/`memref` → MVS `noalias` → LLVM IR).
#[derive(Clone, Debug)]
pub struct ReleasePipelineReport {
    pub module: MlirModule,
    pub contract_opt: ContractOptStats,
    pub simd: Option<SimdPipelineStats>,
    pub scf_memref: ScfMemRefLowerStats,
    pub hot_opt: HotLoopOptStats,
    pub llvm: LlvmEmitReport,
}

/// End-to-end convenience entry point: lowers `program` to the `avocet` MLIR dialect, runs the
/// built-in SSA/dialect verifier, and returns the printed MLIR textual IR.
pub fn emit_avocet_mlir(
    program: &MirProgram,
    options: &MlirLowerOptions,
    mode: MlirPrintMode,
) -> Result<(MlirModule, String), String> {
    let module = lower_mir_to_mlir(program, options);
    verify_mlir_module(&module)?;
    let text = module.print(mode);
    Ok((module, text))
}

/// Full Week 28 progressive lowering pipeline:
/// 1. MIR → `avocet` MLIR dialect (with explicit `avocet.bounds_check` & `avocet.assume`)
/// 2. `avocet.assume` range propagation & bounds-check elimination (`ContractOptStats`)
/// 3. `avocet` → `scf` + `memref` + `arith` progressive lowering (`ScfMemRefLowerStats`)
/// 4. Strict SSA dominance, nested-region, and `MemRefElementTypeInterface` verification
pub fn emit_scf_memref_mlir(
    program: &MirProgram,
    options: &MlirLowerOptions,
    mode: MlirPrintMode,
) -> Result<(MlirModule, String, ContractOptStats, ScfMemRefLowerStats), String> {
    let mut module = lower_mir_to_mlir(program, options);
    verify_mlir_module(&module)?;
    let opt_stats = run_contract_range_opt_pass(&mut module);
    verify_mlir_module(&module)?;
    let lower_stats = lower_avocet_to_scf_memref(&mut module);
    verify_mlir_module(&module)?;
    let text = module.print(mode);
    Ok((module, text, opt_stats, lower_stats))
}

/// Week 37 Stage 1 pipeline: lowers `avocet.par_map` / `avocet.par_reduce` (with loop fusion)
/// into target-independent `tensor` + `linalg.generic` MLIR (RFC-0003 §5.2).
pub fn emit_linalg_mlir(
    program: &MirProgram,
    options: &MlirLowerOptions,
    mode: MlirPrintMode,
) -> Result<(MlirModule, String, ContractOptStats, LinalgLowerStats), String> {
    let mut module = lower_mir_to_mlir(program, options);
    verify_mlir_module(&module)?;
    let opt_stats = run_contract_range_opt_pass(&mut module);
    verify_mlir_module(&module)?;
    let linalg_stats = lower_par_to_linalg(&mut module);
    verify_mlir_module(&module)?;
    let text = module.print(mode);
    Ok((module, text, opt_stats, linalg_stats))
}

/// Week 37 Full SIMD pipeline (`linalg.generic` → One-Shot Bufferization → `affine` → `vector`
/// targeting AVX-512, AVX2, ARM NEON, or RISC-V RVV).
pub fn emit_simd_mlir(
    program: &MirProgram,
    options: &MlirLowerOptions,
    target: SimdTarget,
    mode: MlirPrintMode,
) -> Result<(MlirModule, String, ContractOptStats, SimdPipelineStats), String> {
    let mut module = lower_mir_to_mlir(program, options);
    verify_mlir_module(&module)?;
    let opt_stats = run_contract_range_opt_pass(&mut module);
    verify_mlir_module(&module)?;
    let linalg = lower_par_to_linalg(&mut module);
    verify_mlir_module(&module)?;
    let bufferize = run_one_shot_bufferization(&mut module);
    verify_mlir_module(&module)?;
    let vectorize = lower_linalg_to_affine_vector(&mut module, target);
    verify_mlir_module(&module)?;
    let text = module.print(mode);
    Ok((
        module,
        text,
        opt_stats,
        SimdPipelineStats {
            target,
            linalg,
            bufferize,
            vectorize,
        },
    ))
}

/// Full Week 37 Release SIMD lowering pipeline targeting an explicit [`SimdTarget`]
/// (AVX-512, AVX2, ARM NEON, or RISC-V RVV), lowering all the way to LLVM IR (`.ll`).
pub fn emit_simd_llvm_release(
    program: &MirProgram,
    options: &MlirLowerOptions,
    target: SimdTarget,
) -> Result<ReleasePipelineReport, String> {
    let mut module = lower_mir_to_mlir(program, options);
    verify_mlir_module(&module)?;
    let contract_opt = run_contract_range_opt_pass(&mut module);
    verify_mlir_module(&module)?;
    let linalg = lower_par_to_linalg(&mut module);
    verify_mlir_module(&module)?;
    let bufferize = run_one_shot_bufferization(&mut module);
    verify_mlir_module(&module)?;
    let vectorize = lower_linalg_to_affine_vector(&mut module, target);
    verify_mlir_module(&module)?;
    let scf_memref = lower_avocet_to_scf_memref(&mut module);
    verify_mlir_module(&module)?;
    let hot_opt = run_hot_loop_opt_pass(&mut module);
    verify_mlir_module(&module)?;
    let llvm = lower_to_llvm_ir(&mut module)?;
    Ok(ReleasePipelineReport {
        module,
        contract_opt,
        simd: Some(SimdPipelineStats {
            target,
            linalg,
            bufferize,
            vectorize,
        }),
        scf_memref,
        hot_opt,
        llvm,
    })
}

/// End-to-end summary of the Week 38 WebAssembly (`wasm32-wasip2`) Component Model pipeline:
/// `avocet` MIR → `avocet` MLIR → `contract_opt` → `scf`/`memref` → single-threaded non-atomic RC
/// → `wasm32-wasip2` LLVM IR + WASI 0.2 WIT + Core `.wasm` + Component `.component.wasm`.
#[derive(Clone, Debug)]
pub struct WasmComponentReport {
    pub module: MlirModule,
    pub contract_opt: ContractOptStats,
    pub scf_memref: ScfMemRefLowerStats,
    pub wasm_rc: WasmRcStats,
    pub wit: WitGenerationReport,
    pub llvm_ir: String,
    pub binary: WasmBinaryOutput,
}

/// Full Week 38 WebAssembly (`wasm32-wasip2`) lowering and binary emission pipeline.
pub fn emit_wasm_component(
    program: &MirProgram,
    options: &MlirLowerOptions,
) -> Result<WasmComponentReport, String> {
    if let Some(what) = wasm_unsupported_std_use(program) {
        return Err(format!(
            "{what} is not available on wasm32-wasip2 yet; `std.fs`, \
             `std.path`, `std.time`, `std.env`, `std.io` and `std.process` run on native targets"
        ));
    }
    let wit = generate_wit(program, &WitOptions::for_module(&options.module_name))?;
    let mut module = lower::lower_mir_for_wasm(program, options);
    verify_mlir_module(&module)?;
    let contract_opt = run_contract_range_opt_pass(&mut module);
    verify_mlir_module(&module)?;
    let scf_memref = lower_avocet_to_scf_memref(&mut module);
    verify_mlir_module(&module)?;
    let wasm_rc = lower_wasm_single_thread_rc(&mut module);
    verify_mlir_module(&module)?;
    let _ = apply_mvs_noalias_attributes(&mut module);
    let llvm_ir = emit_wasm32_llvm_ir(&module, &wit)?;
    let enum_tags = program
        .enums
        .iter()
        .chain(&program.imported_enums)
        .flat_map(|en| {
            en.variants
                .iter()
                .enumerate()
                .map(move |(tag, variant)| (format!("{}.{}", en.name, variant.name), tag as i32))
        })
        .collect();
    let binary = wasm_emit::emit_wasm_module(&module, &wit, &enum_tags)?;
    Ok(WasmComponentReport {
        module,
        contract_opt,
        scf_memref,
        wasm_rc,
        wit,
        llvm_ir,
        binary,
    })
}

/// Full Week 39 cross-target Release lowering pipeline targeting any [`CompileTarget`]
/// (`x86_64-*`, `aarch64-*`, `riscv64-*`, `wasm32-wasip2`), automatically selecting the target's
/// native SIMD ISA (`AVX2`, `ARM NEON`, `RISC-V RVV`), LLVM triple, and data layout.
pub fn emit_llvm_for_target(
    program: &MirProgram,
    options: &MlirLowerOptions,
    target: CompileTarget,
) -> Result<ReleasePipelineReport, String> {
    if target.is_wasm() {
        let rep = emit_wasm_component(program, options)?;
        let llvm_dialect_mlir = emit_llvm_dialect_mlir(&rep.module);
        return Ok(ReleasePipelineReport {
            module: rep.module,
            contract_opt: rep.contract_opt,
            simd: None,
            scf_memref: rep.scf_memref,
            hot_opt: HotLoopOptStats::default(),
            llvm: LlvmEmitReport {
                noalias_stats: NoAliasStats::default(),
                llvm_dialect_mlir,
                llvm_ir: rep.llvm_ir,
                assume_intrinsics: 0,
                bounds_traps: 0,
            },
        });
    }

    let mut module = lower_mir_to_mlir(program, options);
    verify_mlir_module(&module)?;
    let contract_opt = run_contract_range_opt_pass(&mut module);
    verify_mlir_module(&module)?;
    let counts = module.dialect_op_counts();
    let simd = if (counts.par_map > 0 || counts.par_reduce > 0)
        && let Some(simd_target) = target.default_simd()
    {
        let linalg = lower_par_to_linalg(&mut module);
        verify_mlir_module(&module)?;
        let bufferize = run_one_shot_bufferization(&mut module);
        verify_mlir_module(&module)?;
        let vectorize = lower_linalg_to_affine_vector(&mut module, simd_target);
        verify_mlir_module(&module)?;
        Some(SimdPipelineStats {
            target: simd_target,
            linalg,
            bufferize,
            vectorize,
        })
    } else {
        None
    };
    let scf_memref = lower_avocet_to_scf_memref(&mut module);
    verify_mlir_module(&module)?;
    let hot_opt = run_hot_loop_opt_pass(&mut module);
    verify_mlir_module(&module)?;
    let llvm = lower_to_llvm_ir_for_target(
        &mut module,
        target.llvm_triple(),
        Some(target.llvm_datalayout()),
    )?;
    Ok(ReleasePipelineReport {
        module,
        contract_opt,
        simd,
        scf_memref,
        hot_opt,
        llvm,
    })
}

/// Full Week 29–37 Release lowering pipeline:
/// `avocet` MIR → `avocet` MLIR → `contract_opt` (100% loop BCE) →
/// (`linalg` → One-Shot Bufferization → `affine`+`vector` SIMD when `std.par.*` is present) →
/// `scf`+`memref`+`arith` → MVS `noalias` attributes → MLIR `llvm` dialect + verified
/// opaque-pointer LLVM IR (`.ll`).
pub fn emit_llvm_release(
    program: &MirProgram,
    options: &MlirLowerOptions,
) -> Result<ReleasePipelineReport, String> {
    let mut module = lower_mir_to_mlir(program, options);
    verify_mlir_module(&module)?;
    let contract_opt = run_contract_range_opt_pass(&mut module);
    verify_mlir_module(&module)?;
    let counts = module.dialect_op_counts();
    let simd = if counts.par_map > 0 || counts.par_reduce > 0 {
        let target = SimdTarget::host();
        let linalg = lower_par_to_linalg(&mut module);
        verify_mlir_module(&module)?;
        let bufferize = run_one_shot_bufferization(&mut module);
        verify_mlir_module(&module)?;
        let vectorize = lower_linalg_to_affine_vector(&mut module, target);
        verify_mlir_module(&module)?;
        Some(SimdPipelineStats {
            target,
            linalg,
            bufferize,
            vectorize,
        })
    } else {
        None
    };
    let scf_memref = lower_avocet_to_scf_memref(&mut module);
    verify_mlir_module(&module)?;
    let hot_opt = run_hot_loop_opt_pass(&mut module);
    verify_mlir_module(&module)?;
    let llvm = lower_to_llvm_ir(&mut module)?;
    Ok(ReleasePipelineReport {
        module,
        contract_opt,
        simd,
        scf_memref,
        hot_opt,
        llvm,
    })
}

/// End-to-end summary of the Week 44 GPU pipeline: one hardware-independent `std.par` source
/// lowered to a `gpu.module` and then to NVIDIA (NVVM IR + PTX) and cross-vendor (SPIR-V + MSL)
/// device code.
#[derive(Clone, Debug)]
pub struct GpuPipelineReport {
    /// Host module after outlining (`avocet.gpu.launch` in place of each outlined `par_map`).
    pub module: MlirModule,
    pub gpu: GpuModule,
    pub contract_opt: ContractOptStats,
    pub outline: GpuOutlineStats,
    /// Host + device MLIR (`module attributes {gpu.container_module} { gpu.module ... }`).
    pub mlir: String,
    pub nvvm_ir: String,
    pub ptx: String,
    pub spirv: Vec<SpirvKernelBinary>,
    pub msl: String,
    /// Kernels without a Metal translation, with the reason (e.g. `f64`).
    pub msl_skipped: Vec<(String, String)>,
}

/// Full Week 44 GPU pipeline:
/// MIR → `avocet` MLIR → `contract_opt` → kernel outlining (`gpu.module`, dialect-level
/// `E5010` check) → `nvvm` / PTX and `spirv` / MSL.
pub fn emit_gpu_kernels(
    program: &MirProgram,
    options: &MlirLowerOptions,
    mode: MlirPrintMode,
) -> Result<GpuPipelineReport, String> {
    let mut module = lower_mir_to_mlir(program, options);
    verify_mlir_module(&module)?;
    let contract_opt = run_contract_range_opt_pass(&mut module);
    verify_mlir_module(&module)?;
    let (gpu, outline) = outline_gpu_kernels(&mut module).map_err(|e| e.to_string())?;
    verify_mlir_module(&module)?;
    let mlir = print_gpu_container(&module, &gpu, mode);
    let nvvm_ir = emit_nvvm_ir(&gpu)?;
    let ptx = emit_ptx(&gpu)?;
    let spirv = emit_spirv(&gpu)?;
    for bin in &spirv {
        validate_spirv(&bin.words).map_err(|e| format!("{}: invalid SPIR-V: {e}", bin.kernel))?;
    }
    let (msl, msl_skipped) = emit_msl(&gpu);
    Ok(GpuPipelineReport {
        module,
        gpu,
        contract_opt,
        outline,
        mlir,
        nvvm_ir,
        ptx,
        spirv,
        msl,
        msl_skipped,
    })
}

/// The first `std.fs` / `std.path` / `std.time` use in `program`, which the WebAssembly
/// backend cannot implement yet. The core stdout import only supports `print`.
fn wasm_unsupported_std_use(program: &MirProgram) -> Option<String> {
    const MODULES: [&str; 6] = [
        "std.fs.",
        "std.path.",
        "std.time.",
        "std.env.",
        "std.io.",
        "std.process.",
    ];
    let fns = program
        .functions
        .iter()
        .chain(program.impls.iter().flat_map(|i| i.methods.iter()));
    for f in fns {
        let cfg = &f.cfg;
        let tys = cfg
            .params
            .iter()
            .map(|p| &p.ty)
            .chain(cfg.locals.iter().map(|l| &l.ty))
            .chain(cfg.temps.iter().map(|t| &t.ty))
            .chain(std::iter::once(&cfg.return_type));
        for ty in tys {
            let text = ty.to_string();
            if text.contains("std.time.") {
                return Some(format!("'{text}' (in '{}')", f.sig.name));
            }
        }
        for bb in &cfg.blocks {
            for inst in &bb.insts {
                if let avocet_mir::MirInst::Assign {
                    rvalue: avocet_mir::MirRvalue::Call { callee, .. },
                    ..
                }
                | avocet_mir::MirInst::Eval {
                    rvalue: avocet_mir::MirRvalue::Call { callee, .. },
                    ..
                } = inst
                    && MODULES.iter().any(|m| callee.starts_with(m))
                {
                    return Some(format!("'{callee}' (in '{}')", f.sig.name));
                }
            }
        }
    }
    None
}
