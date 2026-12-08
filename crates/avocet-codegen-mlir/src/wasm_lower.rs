//! Single-Threaded Non-Atomic RC WASM (`wasm32-wasip2`) Lowering Pass & LLVM IR Emitter
//! (Week 38, RFC-0003 §4.2).
//!
//! Because WASI 0.2 / WebAssembly executes in a single-threaded linear-memory sandbox:
//! 1. All `avocet.promote_atomic` operations and `avocet_promote_*` helper functions are
//!    statically elided (`0` atomic promotion overhead).
//! 2. All Perceus RC ops (`avocet.dup`, `avocet.drop`, `avocet.drop_reuse`) are locked to pure
//!    non-atomic integer arithmetic on the 8-byte `ObjHeader` (`kind = 00`, zero `atomicrmw`).
//! 3. Emits `wasm32-wasip2` LLVM IR with WASI Component Model Canonical ABI `cabi_realloc`
//!    and `"wasm-export-name"` attributes.

use std::fmt::Write;

use crate::dialect::{MlirAttr, MlirModule, MlirOp, MlirType};
use crate::llvm_lower::{emit_llvm_ir, verify_llvm_ir};
use crate::wit::{WitGenerationReport, to_wit_ident};

/// Summary statistics from the single-threaded non-atomic WASM RC pass.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct WasmRcStats {
    pub stripped_promote_fns: usize,
    pub elided_atomic_promotions: usize,
    pub nonatomic_rc_inc_ops: usize,
    pub nonatomic_rc_dec_ops: usize,
    pub nonatomic_fbip_reuse_ops: usize,
    pub remaining_atomic_ops: usize,
}

/// Lowers `module` for single-threaded WebAssembly (`wasm32-wasip2`):
/// - Strips `avocet_promote_*` atomic promotion functions.
/// - Elides every `avocet.promote_atomic` op.
/// - Locks every `avocet.dup`, `avocet.drop`, and `avocet.drop_reuse` to non-atomic WASM linear
///   memory RC ops (`{atomic = false, target = "wasm32-wasip2"}`).
pub fn lower_wasm_single_thread_rc(module: &mut MlirModule) -> WasmRcStats {
    let mut stats = WasmRcStats::default();

    let before_fns = module.functions.len();
    module
        .functions
        .retain(|f| !f.name.starts_with("avocet_promote_"));
    stats.stripped_promote_fns = before_fns.saturating_sub(module.functions.len());

    for func in &mut module.functions {
        func.attrs
            .push(("wasm.single_threaded_rc".to_string(), MlirAttr::Bool(true)));
        for bb in &mut func.blocks {
            bb.ops = rewrite_wasm_ops(std::mem::take(&mut bb.ops), &mut stats);
        }
    }

    // Verify 0 atomic promotions remain anywhere in the module.
    stats.remaining_atomic_ops = module.dialect_op_counts().promote_atomic;
    stats
}

fn rewrite_wasm_ops(ops: Vec<MlirOp>, stats: &mut WasmRcStats) -> Vec<MlirOp> {
    let mut out = Vec::with_capacity(ops.len());
    for op in ops {
        match op {
            MlirOp::AvocetPromoteAtomic { .. } => {
                // Single-threaded WASM never promotes objects to atomic RC (`kind = 01`).
                stats.elided_atomic_promotions += 1;
            }
            MlirOp::AvocetDup {
                value,
                ty,
                avocet_ty,
            } => {
                stats.nonatomic_rc_inc_ops += 1;
                out.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.wasm_rc_inc".to_string(),
                    result: None,
                    operands: vec![(value, ty)],
                    attrs: vec![
                        ("ty".to_string(), MlirAttr::Str(avocet_ty)),
                        ("atomic".to_string(), MlirAttr::Bool(false)),
                    ],
                });
            }
            MlirOp::AvocetDrop {
                value,
                ty,
                avocet_ty,
            } => {
                stats.nonatomic_rc_dec_ops += 1;
                out.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.wasm_rc_dec".to_string(),
                    result: None,
                    operands: vec![(value, ty)],
                    attrs: vec![
                        ("ty".to_string(), MlirAttr::Str(avocet_ty)),
                        ("atomic".to_string(), MlirAttr::Bool(false)),
                    ],
                });
            }
            MlirOp::AvocetDropReuse {
                result,
                value,
                value_ty,
                avocet_ty,
            } => {
                stats.nonatomic_fbip_reuse_ops += 1;
                out.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.wasm_rc_drop_reuse".to_string(),
                    result: Some((result, MlirType::AvocetReuseToken)),
                    operands: vec![(value, value_ty)],
                    attrs: vec![
                        ("ty".to_string(), MlirAttr::Str(avocet_ty)),
                        ("atomic".to_string(), MlirAttr::Bool(false)),
                    ],
                });
            }
            MlirOp::ScfIf {
                cond,
                then_ops,
                else_ops,
            } => {
                out.push(MlirOp::ScfIf {
                    cond,
                    then_ops: rewrite_wasm_ops(then_ops, stats),
                    else_ops: rewrite_wasm_ops(else_ops, stats),
                });
            }
            MlirOp::ScfFor {
                results,
                iv,
                lower,
                upper,
                step,
                iter_args,
                body_ops,
                yield_vals,
            } => {
                out.push(MlirOp::ScfFor {
                    results,
                    iv,
                    lower,
                    upper,
                    step,
                    iter_args,
                    body_ops: rewrite_wasm_ops(body_ops, stats),
                    yield_vals,
                });
            }
            MlirOp::AffineFor {
                results,
                iv,
                lower,
                upper,
                step,
                iter_args,
                body_ops,
                yield_vals,
            } => {
                out.push(MlirOp::AffineFor {
                    results,
                    iv,
                    lower,
                    upper,
                    step,
                    iter_args,
                    body_ops: rewrite_wasm_ops(body_ops, stats),
                    yield_vals,
                });
            }
            other => out.push(other),
        }
    }
    out
}

/// Emits verified `wasm32-wasip2` LLVM 17+ opaque-pointer IR with:
/// - `target triple = "wasm32-wasip2"` and 32-bit WASM data layout
/// - Zero atomic RC instructions (pure non-atomic `load`/`add`/`sub`/`store` RC helpers)
/// - WASI Component Model Canonical ABI `cabi_realloc` export and `"wasm-export-name"` attributes
pub fn emit_wasm32_llvm_ir(
    module: &MlirModule,
    wit: &WitGenerationReport,
) -> Result<String, String> {
    let (base_ll, _, _) = emit_llvm_ir(module);

    let mut out = String::with_capacity(base_ll.len() + 2048);
    let _ = writeln!(out, "; ModuleID = '{}'", module.name);
    let _ = writeln!(out, "source_filename = \"{}.avo\"", module.name);
    let _ = writeln!(
        out,
        "target datalayout = \"e-m:e-p:32:32-p10:8:8-p20:8:8-i64:64-n32:64-S128-ni:1:10:20\""
    );
    let _ = writeln!(out, "target triple = \"wasm32-wasip2\"");
    let _ = writeln!(
        out,
        "; WIT package: {} (world: {}, interface: {})",
        wit.package_id, wit.world_name, wit.interface_name
    );
    out.push('\n');

    // Emit pure non-atomic single-threaded WASM Perceus RC helpers + Canonical ABI `cabi_realloc`.
    out.push_str(
        r#"; Single-threaded non-atomic Perceus RC helpers (RFC-0003 §4.2: zero atomic RMW)
@__avocet_wasm_heap_ptr = internal global i32 65536, align 4

define dso_local i32 @cabi_realloc(i32 %old_ptr, i32 %old_size, i32 %align, i32 %new_size) #0 {
entry:
  %cur = load i32, ptr @__avocet_wasm_heap_ptr, align 4
  %mask = sub i32 %align, 1
  %aligned_sum = add i32 %cur, %mask
  %inv_mask = xor i32 %mask, -1
  %aligned = and i32 %aligned_sum, %inv_mask
  %next = add i32 %aligned, %new_size
  store i32 %next, ptr @__avocet_wasm_heap_ptr, align 4
  ret i32 %aligned
}

define internal void @avocet_wasm_rc_inc(ptr %obj) #1 {
entry:
  %hdr_ptr = getelementptr inbounds i8, ptr %obj, i32 -8
  %hdr = load i64, ptr %hdr_ptr, align 8
  %inc = add nuw i64 %hdr, 1
  store i64 %inc, ptr %hdr_ptr, align 8
  ret void
}

define internal i1 @avocet_wasm_rc_dec(ptr %obj) #1 {
entry:
  %hdr_ptr = getelementptr inbounds i8, ptr %obj, i32 -8
  %hdr = load i64, ptr %hdr_ptr, align 8
  %is_unique = icmp eq i64 %hdr, 0
  br i1 %is_unique, label %free_bb, label %dec_bb
dec_bb:
  %dec = sub nuw i64 %hdr, 1
  store i64 %dec, ptr %hdr_ptr, align 8
  ret i1 false
free_bb:
  ret i1 true
}

"#,
    );

    // Append lowered module declarations & definitions, replacing host triple header lines.
    for line in base_ll.lines() {
        if line.starts_with("; ModuleID =")
            || line.starts_with("source_filename =")
            || line.starts_with("target triple =")
        {
            continue;
        }
        // Strip unused atomic promotion declaration if present.
        if line.contains("avocet_promote_atomic") {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }

    // Emit WASM export attribute metadata for Canonical ABI tools (`wasm-ld` / `wasm-tools`).
    out.push_str("\nattributes #0 = { nounwind \"wasm-export-name\"=\"cabi_realloc\" }\n");
    out.push_str("attributes #1 = { alwaysinline nounwind willreturn }\n");
    for (idx, func) in module.functions.iter().enumerate() {
        if !func.is_private && func.name != "main" {
            let wit_fn = to_wit_ident(&func.name);
            let _ = writeln!(
                out,
                "; wasm-export[{idx}]: @{} -> \"{}#{}({})\"",
                func.name,
                wit.interface_name,
                wit_fn,
                func.params.len()
            );
        }
    }

    verify_llvm_ir(&out)?;
    let has_atomic_inst = out.lines().any(|line| {
        let code = line.split(';').next().unwrap_or("");
        code.contains("atomicrmw") || code.contains("cmpxchg")
    });
    if has_atomic_inst {
        return Err(
            "WASM verify error: atomic memory instruction emitted in single-threaded WASM IR"
                .to_string(),
        );
    }
    Ok(out)
}
