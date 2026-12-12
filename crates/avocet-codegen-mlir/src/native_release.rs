//! Selects the optimized MLIR operations with executable host runtime lowering.

use std::{collections::HashSet, fmt::Write};

use avocet_hir::Ty;
use avocet_mir::{MirProgram, ParamOwnership};

use crate::dialect::{ArithIntBinOp, MlirModule, MlirOp, MlirType};
use crate::llvm_lower::{
    builtin_name, emit_llvm_module, host_llvm_triple, native_user_symbol, string_attr,
    verify_llvm_ir,
};
use crate::{ContractOptStats, MlirLowerOptions, lower_mir_to_mlir, verify_mlir_module};

/// Lowers a host module for executable LLVM emission, preserving the source CFG's loop exits
/// and signed arithmetic. Analysis IR also offers structured loop and SIMD lowerings.
pub fn prepare_native_release(
    program: &MirProgram,
    options: &MlirLowerOptions,
) -> Result<(MlirModule, ContractOptStats), String> {
    let supported_ty = |ty: &Ty| {
        matches!(ty, Ty::I64 | Ty::F32 | Ty::Bool | Ty::Str | Ty::Unit)
            || matches!(ty, Ty::List(elem) if **elem == Ty::I64)
    };
    for function in program
        .functions
        .iter()
        .chain(program.impls.iter().flat_map(|imp| &imp.methods))
    {
        let cfg = &function.cfg;
        if function.sig.is_async
            || !function.sig.generic_params.is_empty()
            || !supported_ty(&cfg.return_type)
            || cfg
                .params
                .iter()
                .any(|p| p.ownership == ParamOwnership::MutRef || !supported_ty(&p.ty))
            || cfg.locals.iter().any(|l| !supported_ty(&l.ty))
            || cfg.temps.iter().any(|t| !supported_ty(&t.ty))
        {
            return Err(format!(
                "unsupported native LLVM types or parameters in '{}'",
                cfg.name
            ));
        }
    }
    let mut module = lower_mir_to_mlir(program, options);
    verify_mlir_module(&module)?;
    let mut checks = ContractOptStats::default();
    for func in &mut module.functions {
        if func.blocks.is_empty() {
            continue;
        }
        let redundant = crate::bounds_flow::redundant_checks(func);
        for (block_idx, block) in func.blocks.iter_mut().enumerate() {
            let mut op_idx = 0;
            block.ops.retain(|op| {
                let remove = redundant.contains(&(block_idx, op_idx));
                op_idx += 1;
                if matches!(op, MlirOp::AvocetBoundsCheck { .. }) {
                    checks.total_bounds_checks += 1;
                    checks.eliminated_bounds_checks += usize::from(remove);
                    checks.retained_bounds_checks += usize::from(!remove);
                }
                !remove
            });
        }
    }
    crate::scf_memref_lower::lower_scf_memref(&mut module, false);
    verify_mlir_module(&module)?;
    for func in &module.functions {
        if func.blocks.is_empty() {
            return Err(format!("native LLVM has no body for '{}'", func.name));
        }
        for block in &func.blocks {
            check_ops(&block.ops, &module).map_err(|op| {
                format!(
                    "operation '{op}' in '{}' has no executable LLVM lowering",
                    func.name
                )
            })?;
        }
    }
    Ok((module, checks))
}

fn check_ops(ops: &[MlirOp], module: &MlirModule) -> Result<(), String> {
    let mut positive_constants = HashSet::new();
    for op in ops {
        let supported = match op {
            MlirOp::ConstInt { result, value, ty } => {
                if *ty == MlirType::I64 && *value > 0 {
                    positive_constants.insert(result);
                }
                true
            }
            MlirOp::ConstBool { .. }
            | MlirOp::ConstFloat { .. }
            | MlirOp::ArithFloatBin { .. }
            | MlirOp::ConstIndex { .. }
            | MlirOp::IndexCast { .. }
            | MlirOp::CmpI { .. }
            | MlirOp::MemRefAlloca { .. }
            | MlirOp::AvocetAssume { .. }
            | MlirOp::AvocetAssert { .. }
            | MlirOp::AvocetDup { .. } => true,
            MlirOp::CmpF { pred, .. } => *pred != crate::dialect::CmpFPred::One,
            MlirOp::ArithIntBin { op, rhs, ty, .. } => match op {
                ArithIntBinOp::DivSI | ArithIntBinOp::RemSI => {
                    *ty == MlirType::I64 && positive_constants.contains(rhs)
                }
                _ => true,
            },
            MlirOp::AvocetDrop { ty, .. } => *ty == MlirType::AvocetStr || is_word_list(ty),
            MlirOp::MemRefDim { memref_ty, .. } => is_word_list(memref_ty),
            MlirOp::MemRefLoad {
                indices, memref_ty, ..
            }
            | MlirOp::MemRefStore {
                indices, memref_ty, ..
            } => {
                if indices.is_empty() {
                    matches!(memref_ty, MlirType::MemRef0D(_))
                } else {
                    indices.len() == 1 && is_word_list(memref_ty)
                }
            }
            MlirOp::FuncCall { callee, args, .. } => module.functions.iter().any(|f| {
                f.name == *callee
                    && args.iter().zip(&f.params).all(|((_, arg), param)| {
                        (param.ty != MlirType::F32 && *arg != MlirType::F32) || *arg == param.ty
                    })
            }),
            MlirOp::ScfIf {
                then_ops, else_ops, ..
            } => {
                check_ops(then_ops, module)?;
                check_ops(else_ops, module)?;
                true
            }
            MlirOp::AvocetGeneric {
                op_name,
                operands,
                result,
                attrs,
            } => match op_name.as_str() {
                "avocet.alloca"
                | "avocet.load"
                | "avocet.store"
                | "avocet.defer_cleanup"
                | "avocet.bounds_trap"
                | "avocet.trap"
                | "avocet.const_str" => true,
                "avocet.call_builtin" if builtin_name(attrs) == Some("print") => matches!(
                    operands.as_slice(),
                    [(
                        _,
                        MlirType::AvocetStr | MlirType::I64 | MlirType::I1 | MlirType::F32
                    )]
                ),
                "avocet.len" => matches!(operands.as_slice(), [(_, MlirType::AvocetStr)]),
                "avocet.alloc_list" => {
                    result.as_ref().is_some_and(|(_, ty)| is_word_list(ty))
                        && operands.iter().all(|(_, ty)| *ty == MlirType::I64)
                }
                "avocet.make_unique" => {
                    string_attr(attrs, "kind") == Some("list")
                        && matches!(operands.as_slice(), [(_, ty)] if is_word_list(ty))
                }
                _ => return Err(builtin_name(attrs).unwrap_or(op_name).to_string()),
            },
            _ => false,
        };
        if !supported {
            let debug = format!("{op:?}");
            return Err(debug.split_whitespace().next().unwrap_or("unknown").into());
        }
    }
    Ok(())
}

fn is_word_list(ty: &MlirType) -> bool {
    matches!(ty, MlirType::MemRefDyn(elem) | MlirType::TensorDyn(elem) if **elem == MlirType::I64)
}

/// Emits host LLVM IR from a module produced by [`prepare_native_release`].
pub fn native_release_ir(
    module: &MlirModule,
    require_main: bool,
    emit_c_main: bool,
) -> Result<String, String> {
    let mut ir = emit_llvm_module(module, host_llvm_triple(), None, true).0;
    if let Some(main) = module.functions.iter().find(|f| f.name == "main") {
        if !main.params.is_empty() {
            return Err("'fn main()' must not take parameters in AOT build".into());
        }
        let symbol = native_user_symbol(&main.name);
        ir.push_str("\ndefine i64 @avocet_user_main() {\nentry:\n");
        match &main.return_ty {
            None => {
                let _ = writeln!(ir, "  call void {symbol}()");
                ir.push_str("  ret i64 0\n}\n");
            }
            Some(ty) => {
                let ty = crate::mlir_ty_to_llvm_ir(ty);
                let _ = writeln!(ir, "  %value = call {ty} {symbol}()");
                if ty == "i64" {
                    ir.push_str("  ret i64 %value\n}\n");
                } else {
                    ir.push_str("  ret i64 0\n}\n");
                }
            }
        }
        if emit_c_main {
            ir.push_str(
                "\ndefine i32 @main() {\nentry:\n  %code = call i64 @avocet_user_main()\n  %exit = trunc i64 %code to i32\n  ret i32 %exit\n}\n",
            );
        }
    } else if require_main {
        return Err("cannot build executable: no 'fn main()' entry point found (use --emit-obj for library objects)".into());
    }
    verify_llvm_ir(&ir)?;
    Ok(ir)
}
