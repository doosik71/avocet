//! Avocet MLIR Backend & Dedicated `avocet` Dialect (`avocet-codegen-mlir`)
//! (Week 27, RFC-0003).
//!
//! Lowers verified Avocet MIR ([`avocet_mir::MirProgram`]) into the target-independent
//! `avocet` MLIR dialect (`avocet.dup`, `avocet.drop`, `avocet.drop_reuse`, `avocet.alloc_at`,
//! `avocet.promote_atomic`, `avocet.assume`, `avocet.assert`, `avocet.par_map`,
//! `avocet.par_reduce`, `avocet.task.scope`, `avocet.task.spawn`), verifies SSA dominance and
//! dialect invariants, and emits textual MLIR IR accepted by `mlir-opt --allow-unregistered-dialect`.

pub mod dialect;
pub mod lower;
pub mod sys_bridge;
pub mod verifier;

pub use dialect::{
    ArithFloatBinOp, ArithIntBinOp, CmpFPred, CmpIPred, DialectOpCounts, MlirAttr, MlirBlock,
    MlirFunc, MlirModule, MlirOp, MlirParam, MlirPrintMode, MlirTerminator, MlirType, MlirValue,
    format_mlir_sym,
};
pub use lower::{MlirLowerOptions, lower_mir_to_mlir, ty_to_mlir};
pub use sys_bridge::{NativeMlirBridgeStatus, verify_in_process_c_api};
pub use verifier::{
    MlirOptStatus, MlirVerifyReport, find_mlir_opt, verify_mlir_module, verify_mlir_module_full,
    verify_with_mlir_opt,
};

use avocet_mir::MirProgram;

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
