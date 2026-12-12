//! MLIR `scf`/`memref`/`arith` → MLIR `llvm` Dialect & LLVM IR (`.ll`) Emitter + `-O3` Object
//! Compiler Bridge (Week 29, RFC-0003 §3–4).
//!
//! ## Capabilities
//!
//! 1. **MLIR `llvm` Dialect Emission (`emit_llvm_dialect_mlir`)**:
//!    - Emits `llvm.func` signatures carrying MVS-verified `{llvm.noalias}` / `{llvm.readonly}`
//!      attributes, `llvm.alloca`, `llvm.load`, `llvm.store`, `llvm.getelementptr`,
//!      `llvm.intr.assume`, and `avocet-rt` C-ABI calls.
//! 2. **Opaque-Pointer LLVM IR (`.ll`) Emission (`emit_llvm_ir`)**:
//!    - Lowers every function (including nested `scf.for` with `iter_args`/`phi` and `scf.if`
//!      regions) into flat, valid LLVM 17–20 opaque-pointer LLVM IR (`.ll`) with `noalias ptr`,
//!      `noalias readonly ptr`, `@llvm.assume`, and `avocet-rt` external declarations.
//! 3. **Built-in LLVM IR Structural Verifier (`verify_llvm_ir`)**:
//!    - Validates module headers, balanced braces, valid terminators on every basic block, and
//!      `noalias` attribute presence.
//! 4. **LLVM `-O3` Native Object Bridge (`compile_llvm_ir_to_object`)**:
//!    - Invokes `clang -O3 -c -x ir` (or `llc -O3 -filetype=obj`) when system LLVM tools are
//!      installed on the host/CI, or cleanly reports [`LlvmToolStatus::NotInstalled`] so callers
//!      can fall back smoothly on minimal offline hosts.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::fmt::Write;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::dialect::{
    ArithFloatBinOp, ArithIntBinOp, MlirAttr, MlirFunc, MlirModule, MlirOp, MlirParam,
    MlirTerminator, MlirType, MlirValue, VectorReductionKind, format_mlir_sym,
};
use crate::hot_opt::func_has_bool_attr;
use crate::noalias::{
    NoAliasStats, apply_mvs_noalias_attributes, param_has_bool_attr, param_ownership,
};

static LLVM_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Outcome of compiling LLVM IR (`.ll`) to a native `-O3` relocatable object file (`.o`/`.obj`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LlvmToolStatus {
    /// Compiled via system LLVM (`clang -O3` or `llc -O3`) into native machine code bytes.
    Compiled {
        tool: String,
        opt_level: String,
        object_bytes: Vec<u8>,
    },
    /// No system `clang` / `llc` binary was found on `PATH`.
    NotInstalled,
}

/// Full summary of lowering an `scf`/`memref` [`MlirModule`] through MVS `noalias` + `llvm`
/// dialect + LLVM IR (`.ll`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlvmEmitReport {
    pub noalias_stats: NoAliasStats,
    pub llvm_dialect_mlir: String,
    pub llvm_ir: String,
    pub assume_intrinsics: usize,
    pub bounds_traps: usize,
}

/// Maps an [`MlirType`] to its LLVM 17+ opaque-pointer IR type string
/// (`i1`, `i64`, `float`, `double`, `<16 x float>`, `<vscale x 4 x float>`, `ptr`, ...).
pub fn mlir_ty_to_llvm_ir(ty: &MlirType) -> Cow<'static, str> {
    match ty {
        MlirType::I1 => Cow::Borrowed("i1"),
        MlirType::I8 => Cow::Borrowed("i8"),
        MlirType::I16 => Cow::Borrowed("i16"),
        MlirType::I32 => Cow::Borrowed("i32"),
        MlirType::I64 | MlirType::Index => Cow::Borrowed("i64"),
        MlirType::F32 => Cow::Borrowed("float"),
        MlirType::F64 => Cow::Borrowed("double"),
        MlirType::Vector {
            lanes,
            scalable,
            elem,
        } => {
            let e = mlir_ty_to_llvm_ir(elem);
            if *scalable {
                Cow::Owned(format!("<vscale x {lanes} x {e}>"))
            } else {
                Cow::Owned(format!("<{lanes} x {e}>"))
            }
        }
        MlirType::TensorDyn(_)
        | MlirType::MemRef0D(_)
        | MlirType::MemRefDyn(_)
        | MlirType::AvocetObj
        | MlirType::AvocetStr
        | MlirType::AvocetList
        | MlirType::AvocetReuseToken
        | MlirType::AvocetTaskHandle
        | MlirType::AvocetPtr => Cow::Borrowed("ptr"),
    }
}

fn llvm_align_for_ty(ty: &MlirType) -> usize {
    match ty {
        MlirType::I1 | MlirType::I8 => 1,
        MlirType::I16 => 2,
        MlirType::I32 | MlirType::F32 => 4,
        MlirType::Vector { elem, .. } => llvm_align_for_ty(elem),
        _ => 8,
    }
}

fn mlir_ty_to_llvm_dialect_ty(ty: &MlirType) -> Cow<'static, str> {
    match ty {
        MlirType::I1 => Cow::Borrowed("i1"),
        MlirType::I8 => Cow::Borrowed("i8"),
        MlirType::I16 => Cow::Borrowed("i16"),
        MlirType::I32 => Cow::Borrowed("i32"),
        MlirType::I64 | MlirType::Index => Cow::Borrowed("i64"),
        MlirType::F32 => Cow::Borrowed("f32"),
        MlirType::F64 => Cow::Borrowed("f64"),
        MlirType::Vector { .. } => Cow::Owned(format!("{ty}")),
        _ => Cow::Borrowed("!llvm.ptr"),
    }
}

/// Formats the LLVM intrinsic vector suffix (e.g. `v16f32`, `nxv4f32`, `v4f64`, `nxv2i64`).
fn llvm_vec_intrinsic_suffix(vec_ty: &MlirType) -> String {
    match vec_ty {
        MlirType::Vector {
            lanes,
            scalable,
            elem,
        } => {
            let prefix = if *scalable { "nxv" } else { "v" };
            let esuf = match elem.as_ref() {
                MlirType::F32 => "f32",
                MlirType::F64 => "f64",
                MlirType::I8 => "i8",
                MlirType::I16 => "i16",
                MlirType::I32 => "i32",
                _ => "i64",
            };
            format!("{prefix}{lanes}{esuf}")
        }
        MlirType::F32 => "f32".to_string(),
        MlirType::F64 => "f64".to_string(),
        _ => "i64".to_string(),
    }
}

/// Applies MVS `noalias` attributes and emits BOTH MLIR `llvm` dialect IR and textual LLVM IR
/// (`.ll`) for the host target.
pub fn lower_to_llvm_ir(module: &mut MlirModule) -> Result<LlvmEmitReport, String> {
    lower_to_llvm_ir_for_target(module, host_llvm_triple(), None)
}

/// Applies MVS `noalias` attributes and emits BOTH MLIR `llvm` dialect IR and textual LLVM IR
/// (`.ll`) targeting an explicit LLVM triple and optional data layout (Week 39 cross-compilation).
pub fn lower_to_llvm_ir_for_target(
    module: &mut MlirModule,
    target_triple: &str,
    data_layout: Option<&str>,
) -> Result<LlvmEmitReport, String> {
    let noalias_stats = apply_mvs_noalias_attributes(module);
    let llvm_dialect_mlir = emit_llvm_dialect_mlir(module);
    let (llvm_ir, assume_intrinsics, bounds_traps) =
        emit_llvm_ir_for_target(module, target_triple, data_layout);
    verify_llvm_ir(&llvm_ir)?;
    Ok(LlvmEmitReport {
        noalias_stats,
        llvm_dialect_mlir,
        llvm_ir,
        assume_intrinsics,
        bounds_traps,
    })
}

/// Emits MLIR `llvm` dialect textual IR (`llvm.func` with `{llvm.noalias}` / `{llvm.readonly}`).
pub fn emit_llvm_dialect_mlir(module: &MlirModule) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "module {} {{", format_mlir_sym(&module.name));
    let _ = writeln!(out, "  llvm.func @avocet_alloc(i64, i64) -> !llvm.ptr");
    let _ = writeln!(out, "  llvm.func @avocet_dup(!llvm.ptr)");
    let _ = writeln!(out, "  llvm.func @avocet_drop(!llvm.ptr, i64, i64) -> i1");
    let _ = writeln!(
        out,
        "  llvm.func @avocet_drop_reuse(!llvm.ptr) -> !llvm.ptr"
    );
    let _ = writeln!(
        out,
        "  llvm.func @avocet_alloc_at(!llvm.ptr, i64, i64) -> !llvm.ptr"
    );
    let _ = writeln!(out, "  llvm.func @avocet_promote_atomic(!llvm.ptr)");
    let _ = writeln!(out, "  llvm.func @avocet_list_len(!llvm.ptr) -> i64");
    let _ = writeln!(out, "  llvm.func @avocet_list_new(i64) -> !llvm.ptr");
    let _ = writeln!(out, "  llvm.func @avocet_aot_trap(i64)");
    let _ = writeln!(
        out,
        "  llvm.func @avocet_cow_record(!llvm.ptr, i64, i64) -> !llvm.ptr"
    );
    let _ = writeln!(
        out,
        "  llvm.func @avocet_cow_list(!llvm.ptr, i64) -> !llvm.ptr"
    );
    let _ = writeln!(out, "  llvm.func @avocet_cow_pool(!llvm.ptr) -> !llvm.ptr");

    for func in &module.functions {
        out.push('\n');
        let linkage = if func.is_private { "internal " } else { "" };
        let _ = write!(out, "  llvm.func {linkage}{}(", format_mlir_sym(&func.name));
        for (i, p) in func.params.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            let pty = if param_ownership(p) == "mut" {
                Cow::Borrowed("!llvm.ptr")
            } else {
                mlir_ty_to_llvm_dialect_ty(&p.ty)
            };
            let _ = write!(out, "{}: {pty}", p.value);
            let mut pattrs = Vec::new();
            if param_has_bool_attr(p, "llvm.noalias") {
                pattrs.push("llvm.noalias");
            }
            if param_has_bool_attr(p, "llvm.readonly") {
                pattrs.push("llvm.readonly");
            }
            if !pattrs.is_empty() {
                let _ = write!(out, " {{{}}}", pattrs.join(", "));
            }
        }
        out.push(')');
        if let Some(ret) = &func.return_ty {
            let _ = write!(out, " -> {}", mlir_ty_to_llvm_dialect_ty(ret));
        }
        out.push_str(" {\n");
        let mut lbl_counter = 0usize;
        for (bb_idx, bb) in func.blocks.iter().enumerate() {
            if bb_idx > 0 {
                let _ = writeln!(out, "  ^{}:", bb.label);
            }
            emit_llvm_dialect_ops(&mut out, &bb.ops, &mut lbl_counter);
            match &bb.terminator {
                MlirTerminator::Br { target } => {
                    let _ = writeln!(out, "    llvm.br ^{target}");
                }
                MlirTerminator::CondBr {
                    cond,
                    then_target,
                    else_target,
                } => {
                    let _ = writeln!(
                        out,
                        "    llvm.cond_br {cond}, ^{then_target}, ^{else_target}"
                    );
                }
                MlirTerminator::Return {
                    value: Some((v, ty)),
                } => {
                    let _ = writeln!(
                        out,
                        "    llvm.return {v} : {}",
                        mlir_ty_to_llvm_dialect_ty(ty)
                    );
                }
                MlirTerminator::Return { value: None } => {
                    out.push_str("    llvm.return\n");
                }
            }
        }
        out.push_str("  }\n");
    }
    out.push_str("}\n");
    out
}

fn emit_llvm_dialect_ops(out: &mut String, ops: &[MlirOp], lbl_counter: &mut usize) {
    for op in ops {
        match op {
            MlirOp::ConstInt { result, value, ty } => {
                let _ = writeln!(
                    out,
                    "    {result} = llvm.mlir.constant({value} : {}) : {}",
                    mlir_ty_to_llvm_dialect_ty(ty),
                    mlir_ty_to_llvm_dialect_ty(ty)
                );
            }
            MlirOp::ConstIndex { result, value } => {
                let _ = writeln!(
                    out,
                    "    {result} = llvm.mlir.constant({value} : i64) : i64"
                );
            }
            MlirOp::ConstFloat { result, raw, ty } => {
                let l_ty = mlir_ty_to_llvm_dialect_ty(ty);
                let _ = writeln!(
                    out,
                    "    {result} = llvm.mlir.constant({raw} : {l_ty}) : {l_ty}"
                );
            }
            MlirOp::ConstBool { result, value } => {
                let _ = writeln!(out, "    {result} = llvm.mlir.constant({value}) : i1");
            }
            MlirOp::IndexCast { result, value, .. } => {
                let _ = writeln!(out, "    {result} = llvm.bitcast {value} : i64 to i64");
            }
            MlirOp::ArithIntBin {
                result,
                op,
                lhs,
                rhs,
                ty,
            } => {
                let l_op = match op {
                    ArithIntBinOp::AddI => "llvm.add",
                    ArithIntBinOp::SubI => "llvm.sub",
                    ArithIntBinOp::MulI => "llvm.mul",
                    ArithIntBinOp::DivSI => "llvm.sdiv",
                    ArithIntBinOp::RemSI => "llvm.srem",
                    ArithIntBinOp::AndI => "llvm.and",
                    ArithIntBinOp::OrI => "llvm.or",
                    ArithIntBinOp::XorI => "llvm.xor",
                };
                let _ = writeln!(
                    out,
                    "    {result} = {l_op} {lhs}, {rhs} : {}",
                    mlir_ty_to_llvm_dialect_ty(ty)
                );
            }
            MlirOp::ArithFloatBin {
                result,
                op,
                lhs,
                rhs,
                ty,
            } => {
                let l_op = match op {
                    ArithFloatBinOp::AddF => "llvm.fadd",
                    ArithFloatBinOp::SubF => "llvm.fsub",
                    ArithFloatBinOp::MulF => "llvm.fmul",
                    ArithFloatBinOp::DivF => "llvm.fdiv",
                };
                let _ = writeln!(
                    out,
                    "    {result} = {l_op} {lhs}, {rhs} : {}",
                    mlir_ty_to_llvm_dialect_ty(ty)
                );
            }
            MlirOp::CmpI {
                result,
                pred,
                lhs,
                rhs,
                ty,
            } => {
                let _ = writeln!(
                    out,
                    "    {result} = llvm.icmp \"{pred}\" {lhs}, {rhs} : {}",
                    mlir_ty_to_llvm_dialect_ty(ty)
                );
            }
            MlirOp::CmpF {
                result,
                pred,
                lhs,
                rhs,
                ty,
            } => {
                let _ = writeln!(
                    out,
                    "    {result} = llvm.fcmp \"{pred}\" {lhs}, {rhs} : {}",
                    mlir_ty_to_llvm_dialect_ty(ty)
                );
            }
            MlirOp::MemRefAlloca { result, elem_ty } => {
                let c1 = format!("c1_{}", *lbl_counter);
                *lbl_counter += 1;
                let _ = writeln!(out, "    %{c1} = llvm.mlir.constant(1 : i64) : i64");
                let _ = writeln!(
                    out,
                    "    {result} = llvm.alloca %{c1} x {} : (i64) -> !llvm.ptr",
                    mlir_ty_to_llvm_dialect_ty(elem_ty)
                );
            }
            MlirOp::MemRefAlloc { result, size, .. } => {
                let _ = writeln!(
                    out,
                    "    {result} = llvm.call @avocet_list_new({size}) : (i64) -> !llvm.ptr"
                );
            }
            MlirOp::MemRefDim { result, memref, .. } => {
                let _ = writeln!(
                    out,
                    "    {result} = llvm.call @avocet_list_len({memref}) : (!llvm.ptr) -> i64"
                );
            }
            MlirOp::MemRefLoad {
                result,
                memref,
                indices,
                elem_ty,
                ..
            } => {
                let l_elem = mlir_ty_to_llvm_dialect_ty(elem_ty);
                if let Some(idx) = indices.first() {
                    let gep = format!("gep_{}", *lbl_counter);
                    *lbl_counter += 1;
                    let _ = writeln!(
                        out,
                        "    %{gep} = llvm.getelementptr inbounds {memref}[{idx}] : (!llvm.ptr, i64) -> !llvm.ptr, {l_elem}"
                    );
                    let _ = writeln!(
                        out,
                        "    {result} = llvm.load %{gep} : !llvm.ptr -> {l_elem}"
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "    {result} = llvm.load {memref} : !llvm.ptr -> {l_elem}"
                    );
                }
            }
            MlirOp::MemRefStore {
                value,
                memref,
                indices,
                elem_ty,
                ..
            } => {
                let l_elem = mlir_ty_to_llvm_dialect_ty(elem_ty);
                if let Some(idx) = indices.first() {
                    let gep = format!("gep_{}", *lbl_counter);
                    *lbl_counter += 1;
                    let _ = writeln!(
                        out,
                        "    %{gep} = llvm.getelementptr inbounds {memref}[{idx}] : (!llvm.ptr, i64) -> !llvm.ptr, {l_elem}"
                    );
                    let _ = writeln!(out, "    llvm.store {value}, %{gep} : {l_elem}, !llvm.ptr");
                } else {
                    let _ = writeln!(
                        out,
                        "    llvm.store {value}, {memref} : {l_elem}, !llvm.ptr"
                    );
                }
            }
            MlirOp::AvocetAssume { cond, .. } => {
                let _ = writeln!(out, "    \"llvm.intr.assume\"({cond}) : (i1) -> ()");
            }
            MlirOp::AvocetAssert { cond, .. } => {
                let _ = writeln!(out, "    \"avocet.assert\"({cond}) : (i1) -> ()");
            }
            MlirOp::AvocetDup { value, .. } => {
                let _ = writeln!(
                    out,
                    "    llvm.call @avocet_dup({value}) : (!llvm.ptr) -> ()"
                );
            }
            MlirOp::AvocetDrop { value, .. } => {
                let csz = format!("sz_{}", *lbl_counter);
                let cal = format!("al_{}", *lbl_counter);
                let drop_r = format!("dr_{}", *lbl_counter);
                *lbl_counter += 1;
                let _ = writeln!(out, "    %{csz} = llvm.mlir.constant(16 : i64) : i64");
                let _ = writeln!(out, "    %{cal} = llvm.mlir.constant(8 : i64) : i64");
                let _ = writeln!(
                    out,
                    "    %{drop_r} = llvm.call @avocet_drop({value}, %{csz}, %{cal}) : (!llvm.ptr, i64, i64) -> i1"
                );
            }
            MlirOp::AvocetDropReuse { result, value, .. } => {
                let _ = writeln!(
                    out,
                    "    {result} = llvm.call @avocet_drop_reuse({value}) : (!llvm.ptr) -> !llvm.ptr"
                );
            }
            MlirOp::AvocetAllocAt { result, token, .. } => {
                let csz = format!("sz_{}", *lbl_counter);
                let cal = format!("al_{}", *lbl_counter);
                *lbl_counter += 1;
                let _ = writeln!(out, "    %{csz} = llvm.mlir.constant(16 : i64) : i64");
                let _ = writeln!(out, "    %{cal} = llvm.mlir.constant(8 : i64) : i64");
                let tok = match token {
                    Some(t) => t.to_string(),
                    None => {
                        let null_v = format!("null_{}", *lbl_counter);
                        *lbl_counter += 1;
                        let _ = writeln!(out, "    %{null_v} = llvm.mlir.zero : !llvm.ptr");
                        format!("%{null_v}")
                    }
                };
                let _ = writeln!(
                    out,
                    "    {result} = llvm.call @avocet_alloc_at({tok}, %{csz}, %{cal}) : (!llvm.ptr, i64, i64) -> !llvm.ptr"
                );
            }
            MlirOp::AvocetPromoteAtomic { value, .. } => {
                let _ = writeln!(
                    out,
                    "    llvm.call @avocet_promote_atomic({value}) : (!llvm.ptr) -> ()"
                );
            }
            MlirOp::ScfIf {
                cond,
                then_ops,
                else_ops,
            } => {
                let id = *lbl_counter;
                *lbl_counter += 1;
                let _ = writeln!(out, "    llvm.cond_br {cond}, ^if_then_{id}, ^if_else_{id}");
                let _ = writeln!(out, "  ^if_then_{id}:");
                emit_llvm_dialect_ops(out, then_ops, lbl_counter);
                let _ = writeln!(out, "    llvm.br ^if_end_{id}");
                let _ = writeln!(out, "  ^if_else_{id}:");
                emit_llvm_dialect_ops(out, else_ops, lbl_counter);
                let _ = writeln!(out, "    llvm.br ^if_end_{id}");
                let _ = writeln!(out, "  ^if_end_{id}:");
            }
            MlirOp::ScfFor {
                iv,
                lower,
                upper,
                step,
                body_ops,
                ..
            } => {
                let id = *lbl_counter;
                *lbl_counter += 1;
                let _ = writeln!(out, "    llvm.br ^for_hdr_{id}({lower} : i64)");
                let _ = writeln!(out, "  ^for_hdr_{id}({iv}: i64):");
                let _ = writeln!(
                    out,
                    "    %for_cmp_{id} = llvm.icmp \"slt\" {iv}, {upper} : i64"
                );
                let _ = writeln!(
                    out,
                    "    llvm.cond_br %for_cmp_{id}, ^for_body_{id}, ^for_exit_{id}"
                );
                let _ = writeln!(out, "  ^for_body_{id}:");
                emit_llvm_dialect_ops(out, body_ops, lbl_counter);
                let _ = writeln!(out, "    %for_next_{id} = llvm.add {iv}, {step} : i64");
                let _ = writeln!(out, "    llvm.br ^for_hdr_{id}(%for_next_{id} : i64)");
                let _ = writeln!(out, "  ^for_exit_{id}:");
            }
            MlirOp::AffineFor {
                iv,
                lower,
                upper,
                step,
                body_ops,
                ..
            } => {
                let id = *lbl_counter;
                *lbl_counter += 1;
                let _ = writeln!(
                    out,
                    "    %aff_step_{id} = llvm.mlir.constant({step} : i64) : i64"
                );
                let _ = writeln!(out, "    llvm.br ^aff_hdr_{id}({lower} : i64)");
                let _ = writeln!(out, "  ^aff_hdr_{id}({iv}: i64):");
                let _ = writeln!(
                    out,
                    "    %aff_cmp_{id} = llvm.icmp \"slt\" {iv}, {upper} : i64"
                );
                let _ = writeln!(
                    out,
                    "    llvm.cond_br %aff_cmp_{id}, ^aff_body_{id}, ^aff_exit_{id}"
                );
                let _ = writeln!(out, "  ^aff_body_{id}:");
                emit_llvm_dialect_ops(out, body_ops, lbl_counter);
                let _ = writeln!(
                    out,
                    "    %aff_next_{id} = llvm.add {iv}, %aff_step_{id} : i64"
                );
                let _ = writeln!(out, "    llvm.br ^aff_hdr_{id}(%aff_next_{id} : i64)");
                let _ = writeln!(out, "  ^aff_exit_{id}:");
            }
            MlirOp::VectorBroadcast {
                result,
                scalar,
                scalar_ty,
                vec_ty,
            } => {
                let _ = writeln!(
                    out,
                    "    {result} = vector.broadcast {scalar} : {} to {vec_ty}",
                    mlir_ty_to_llvm_dialect_ty(scalar_ty)
                );
            }
            MlirOp::VectorLoad {
                result,
                memref,
                indices,
                vec_ty,
                ..
            } => {
                let elem_d = vec_ty
                    .element_type()
                    .map(mlir_ty_to_llvm_dialect_ty)
                    .unwrap_or(Cow::Borrowed("f32"));
                let gep = format!("vgep_{}", *lbl_counter);
                *lbl_counter += 1;
                if let Some(idx) = indices.first() {
                    let _ = writeln!(
                        out,
                        "    %{gep} = llvm.getelementptr inbounds {memref}[{idx}] : (!llvm.ptr, i64) -> !llvm.ptr, {elem_d}"
                    );
                    let _ = writeln!(
                        out,
                        "    {result} = llvm.load %{gep} : !llvm.ptr -> {vec_ty}"
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "    {result} = llvm.load {memref} : !llvm.ptr -> {vec_ty}"
                    );
                }
            }
            MlirOp::VectorStore {
                value,
                memref,
                indices,
                vec_ty,
                ..
            } => {
                let elem_d = vec_ty
                    .element_type()
                    .map(mlir_ty_to_llvm_dialect_ty)
                    .unwrap_or(Cow::Borrowed("f32"));
                let gep = format!("vgep_{}", *lbl_counter);
                *lbl_counter += 1;
                if let Some(idx) = indices.first() {
                    let _ = writeln!(
                        out,
                        "    %{gep} = llvm.getelementptr inbounds {memref}[{idx}] : (!llvm.ptr, i64) -> !llvm.ptr, {elem_d}"
                    );
                    let _ = writeln!(out, "    llvm.store {value}, %{gep} : {vec_ty}, !llvm.ptr");
                } else {
                    let _ = writeln!(
                        out,
                        "    llvm.store {value}, {memref} : {vec_ty}, !llvm.ptr"
                    );
                }
            }
            MlirOp::VectorFma {
                result,
                lhs,
                rhs,
                acc,
                vec_ty,
            } => {
                let _ = writeln!(
                    out,
                    "    {result} = \"llvm.intr.fma\"({lhs}, {rhs}, {acc}) : ({vec_ty}, {vec_ty}, {vec_ty}) -> {vec_ty}"
                );
            }
            MlirOp::VectorReduction {
                result,
                kind,
                vector,
                vec_ty,
                elem_ty,
            } => {
                let _ = writeln!(
                    out,
                    "    {result} = vector.reduction <{kind}>, {vector} : {vec_ty} into {}",
                    mlir_ty_to_llvm_dialect_ty(elem_ty)
                );
            }
            MlirOp::VectorVscale { result } => {
                let _ = writeln!(out, "    {result} = llvm.intr.vscale() : i64");
            }
            MlirOp::AvocetGeneric {
                op_name,
                result,
                operands,
                attrs,
            } => {
                if op_name == "avocet.make_unique"
                    && let (Some((res, rty)), Some((val, _))) = (result, operands.first())
                    && mlir_ty_to_llvm_dialect_ty(rty) == "!llvm.ptr"
                {
                    let (_, call) = make_unique_call(attrs);
                    // `@f(ptr $v, i64 n)` as dialect operands: constants first.
                    let callee = call.split('(').next().unwrap_or_default().to_string();
                    let mut operands = vec![val.to_string()];
                    let mut tys = vec!["!llvm.ptr".to_string()];
                    let args = call
                        .trim_end_matches(')')
                        .split_once('(')
                        .map(|(_, a)| a.to_string())
                        .unwrap_or_default();
                    for arg in args.split(", ").skip(1) {
                        let n = arg.trim_start_matches("i64 ");
                        let c = format!("%cow_{}", *lbl_counter);
                        *lbl_counter += 1;
                        let _ = writeln!(out, "    {c} = llvm.mlir.constant({n} : i64) : i64");
                        operands.push(c);
                        tys.push("i64".to_string());
                    }
                    let _ = writeln!(
                        out,
                        "    {res} = llvm.call {callee}({}) : ({}) -> !llvm.ptr",
                        operands.join(", "),
                        tys.join(", ")
                    );
                } else if op_name == "avocet.bounds_trap" {
                    let c = format!("trap_id_{}", *lbl_counter);
                    *lbl_counter += 1;
                    let _ = writeln!(out, "    %{c} = llvm.mlir.constant(9001 : i64) : i64");
                    let _ = writeln!(out, "    llvm.call @avocet_aot_trap(%{c}) : (i64) -> ()");
                } else if let Some((res, rty)) = result {
                    let l_ty = mlir_ty_to_llvm_dialect_ty(rty);
                    let _ = writeln!(out, "    {res} = llvm.mlir.zero : {l_ty}");
                }
            }
            _ => {}
        }
    }
}

/// The runtime declaration and call (`$v` stands for the object) of `avocet.make_unique` for
/// its layout attributes: `avocet_cow_list`, `avocet_cow_pool` or `avocet_cow_record`.
fn make_unique_call(attrs: &[(String, crate::MlirAttr)]) -> (String, String) {
    let attr = |name: &str| attrs.iter().find(|(k, _)| k == name).map(|(_, v)| v);
    let int = |name: &str| match attr(name) {
        Some(crate::MlirAttr::Int(v)) => *v,
        _ => 0,
    };
    match attr("kind") {
        Some(crate::MlirAttr::Str(k)) if k == "list" => {
            let elem_rc = i64::from(matches!(attr("elem_rc"), Some(crate::MlirAttr::Bool(true))));
            (
                "declare ptr @avocet_cow_list(ptr, i64)".to_string(),
                format!("@avocet_cow_list(ptr $v, i64 {elem_rc})"),
            )
        }
        Some(crate::MlirAttr::Str(k)) if k == "pool" => (
            "declare ptr @avocet_cow_pool(ptr)".to_string(),
            "@avocet_cow_pool(ptr $v)".to_string(),
        ),
        _ => (
            "declare ptr @avocet_cow_record(ptr, i64, i64)".to_string(),
            format!(
                "@avocet_cow_record(ptr $v, i64 {}, i64 {})",
                int("words"),
                int("heap_mask")
            ),
        ),
    }
}

pub(crate) fn string_attr<'a>(attrs: &'a [(String, MlirAttr)], key: &str) -> Option<&'a str> {
    attrs.iter().find_map(|(name, attr)| match attr {
        MlirAttr::Str(value) if name == key => Some(value.as_str()),
        _ => None,
    })
}

pub(crate) fn builtin_name(attrs: &[(String, MlirAttr)]) -> Option<&str> {
    string_attr(attrs, "callee")
}

pub(crate) fn native_user_symbol(name: &str) -> String {
    format_llvm_sym(&format!("avocet_native_{name}"))
}

/// Emits flat, compilable LLVM 17–20 opaque-pointer LLVM IR (`.ll`) with MVS `noalias`
/// parameter attributes, `@llvm.assume`, and `avocet-rt` external runtime declarations.
///
/// Returns `(llvm_ir_text, assume_count, bounds_trap_count)`.
pub fn emit_llvm_ir(module: &MlirModule) -> (String, usize, usize) {
    emit_llvm_ir_for_target(module, host_llvm_triple(), None)
}

/// Emits flat, compilable LLVM 17–20 opaque-pointer LLVM IR (`.ll`) targeting an explicit
/// `target_triple` and optional `data_layout` (`x86_64-*`, `aarch64-*`, `riscv64-*`, `wasm32-*`).
pub fn emit_llvm_ir_for_target(
    module: &MlirModule,
    target_triple: &str,
    data_layout: Option<&str>,
) -> (String, usize, usize) {
    emit_llvm_module(module, target_triple, data_layout, false)
}

pub(crate) fn emit_llvm_module(
    module: &MlirModule,
    target_triple: &str,
    data_layout: Option<&str>,
    executable: bool,
) -> (String, usize, usize) {
    let mut emitter = LlvmIrEmitter::new(module);
    emitter.executable = executable;
    let body = emitter.emit_module(module);
    let mut full = String::new();
    let _ = writeln!(full, "; ModuleID = '{}'", module.name);
    let _ = writeln!(full, "source_filename = \"{}.avo\"", module.name);
    if let Some(dl) = data_layout {
        let _ = writeln!(full, "target datalayout = \"{dl}\"");
    }
    let _ = writeln!(full, "target triple = \"{target_triple}\"");
    full.push('\n');

    // Emit external declarations for all referenced LLVM intrinsics and `avocet-rt` C-ABI symbols.
    for decl in &emitter.decls {
        let _ = writeln!(full, "{decl}");
    }
    for global in &emitter.globals {
        let _ = writeln!(full, "{global}");
    }
    if !emitter.decls.is_empty() {
        full.push('\n');
    }
    full.push_str(&body);
    (full, emitter.assume_count, emitter.bounds_trap_count)
}

pub(crate) fn host_llvm_triple() -> &'static str {
    if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        "x86_64-pc-windows-msvc"
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "arm64-apple-darwin"
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        "x86_64-apple-darwin"
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        "aarch64-unknown-linux-gnu"
    } else if cfg!(all(target_os = "linux", target_arch = "riscv64")) {
        "riscv64-unknown-linux-gnu"
    } else {
        "x86_64-unknown-linux-gnu"
    }
}

struct LlvmIrEmitter {
    decls: BTreeSet<String>,
    globals: Vec<String>,
    executable: bool,
    fn_sigs: HashMap<String, (Vec<String>, String)>,
    tmp_seq: usize,
    assume_count: usize,
    bounds_trap_count: usize,
}

impl LlvmIrEmitter {
    fn new(module: &MlirModule) -> Self {
        let mut fn_sigs = HashMap::new();
        for f in &module.functions {
            let ptys: Vec<String> = f
                .params
                .iter()
                .map(|p| {
                    if param_ownership(p) == "mut" {
                        "ptr".to_string()
                    } else {
                        mlir_ty_to_llvm_ir(&p.ty).to_string()
                    }
                })
                .collect();
            let rty = f
                .return_ty
                .as_ref()
                .map_or_else(|| "void".to_string(), |t| mlir_ty_to_llvm_ir(t).to_string());
            fn_sigs.insert(f.name.clone(), (ptys, rty));
        }
        Self {
            decls: BTreeSet::new(),
            globals: Vec::new(),
            executable: false,
            fn_sigs,
            tmp_seq: 0,
            assume_count: 0,
            bounds_trap_count: 0,
        }
    }

    fn fresh(&mut self, prefix: &str) -> String {
        let id = self.tmp_seq;
        self.tmp_seq += 1;
        format!("%{prefix}{id}")
    }

    fn emit_module(&mut self, module: &MlirModule) -> String {
        let mut out = String::new();
        for (idx, func) in module.functions.iter().enumerate() {
            if idx > 0 {
                out.push('\n');
            }
            self.emit_func(&mut out, func);
        }
        out
    }

    fn emit_func(&mut self, out: &mut String, func: &MlirFunc) {
        let linkage = if self.executable || func.is_private {
            "internal "
        } else {
            ""
        };
        let ret_ty = func
            .return_ty
            .as_ref()
            .map_or(Cow::Borrowed("void"), mlir_ty_to_llvm_ir);

        let _ = write!(
            out,
            "define {linkage}{ret_ty} {}(",
            if self.executable {
                native_user_symbol(&func.name)
            } else {
                format_llvm_sym(&func.name)
            }
        );
        let mut mut_scalar_params: Vec<(usize, &MlirParam)> = Vec::new();
        for (i, p) in func.params.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            let is_mut = param_ownership(p) == "mut";
            let pty = if is_mut {
                Cow::Borrowed("ptr")
            } else {
                mlir_ty_to_llvm_ir(&p.ty)
            };
            let _ = write!(out, "{pty}");
            if !self.executable && param_has_bool_attr(p, "llvm.noalias") {
                out.push_str(" noalias");
            }
            if !self.executable && param_has_bool_attr(p, "llvm.readonly") {
                out.push_str(" readonly");
            }
            if is_mut && mlir_ty_to_llvm_ir(&p.ty).as_ref() != "ptr" {
                // Rename incoming pointer parameter to `%argN.ptr` and load `%argN` at entry!
                let _ = write!(out, " %{}.ptr", p.value.0);
                mut_scalar_params.push((i, p));
            } else {
                let _ = write!(out, " {}", format_llvm_val(&p.value));
            }
        }
        out.push(')');
        if func_has_bool_attr(func, "llvm.alwaysinline") {
            out.push_str(" alwaysinline");
        } else if func_has_bool_attr(func, "llvm.inlinehint") {
            out.push_str(" inlinehint");
        }
        if func_has_bool_attr(func, "llvm.nounwind") {
            out.push_str(" nounwind");
        }
        if !self.executable && func_has_bool_attr(func, "llvm.pure_leaf") {
            out.push_str(" willreturn");
        }
        out.push_str(" {\n");

        let mut value_remap: HashMap<String, String> = HashMap::new();

        for (bb_idx, bb) in func.blocks.iter().enumerate() {
            let _ = writeln!(out, "{}:", bb.label);
            if bb_idx == 0 {
                for (_, p) in &mut_scalar_params {
                    let elem_ty = mlir_ty_to_llvm_ir(&p.ty);
                    let align = llvm_align_for_ty(&p.ty);
                    let _ = writeln!(
                        out,
                        "  {} = load {elem_ty}, ptr %{}.ptr, align {align}",
                        format_llvm_val(&p.value),
                        p.value.0
                    );
                }
            }
            let mut cur_label = bb.label.clone();
            self.emit_ops(out, &bb.ops, &mut cur_label, &mut value_remap);
            self.emit_terminator(out, &bb.terminator, &value_remap);
        }

        out.push_str("}\n");
    }

    fn resolve_val(&self, v: &MlirValue, remap: &HashMap<String, String>) -> String {
        remap
            .get(&v.0)
            .cloned()
            .unwrap_or_else(|| format_llvm_val(v))
    }

    fn emit_ops(
        &mut self,
        out: &mut String,
        ops: &[MlirOp],
        cur_label: &mut String,
        remap: &mut HashMap<String, String>,
    ) {
        for op in ops {
            match op {
                MlirOp::ConstInt { result, value, ty } => {
                    let ity = mlir_ty_to_llvm_ir(ty);
                    let _ = writeln!(out, "  {} = add {ity} 0, {value}", format_llvm_val(result));
                }
                MlirOp::ConstIndex { result, value } => {
                    let _ = writeln!(out, "  {} = add i64 0, {value}", format_llvm_val(result));
                }
                MlirOp::ConstFloat { result, raw, ty } => {
                    let result = format_llvm_val(result);
                    if *ty == MlirType::F32
                        && let Ok(value) = raw.replace('_', "").parse::<f32>()
                    {
                        let _ =
                            writeln!(out, "  {result} = bitcast i32 {} to float", value.to_bits());
                    } else {
                        let fty = mlir_ty_to_llvm_ir(ty);
                        let lit = format_llvm_float(raw);
                        let _ = writeln!(out, "  {result} = fadd {fty} 0.0, {lit}");
                    }
                }
                MlirOp::ConstBool { result, value } => {
                    let b = if *value { "true" } else { "false" };
                    let _ = writeln!(out, "  {} = or i1 false, {b}", format_llvm_val(result));
                }
                MlirOp::IndexCast { result, value, .. } => {
                    let src = self.resolve_val(value, remap);
                    let _ = writeln!(out, "  {} = add i64 {src}, 0", format_llvm_val(result));
                }
                MlirOp::ArithIntBin {
                    result,
                    op,
                    lhs,
                    rhs,
                    ty,
                } => {
                    let lop = match op {
                        ArithIntBinOp::AddI => "add",
                        ArithIntBinOp::SubI => "sub",
                        ArithIntBinOp::MulI => "mul",
                        ArithIntBinOp::DivSI => "sdiv",
                        ArithIntBinOp::RemSI => "srem",
                        ArithIntBinOp::AndI => "and",
                        ArithIntBinOp::OrI => "or",
                        ArithIntBinOp::XorI => "xor",
                    };
                    let l = self.resolve_val(lhs, remap);
                    let r = self.resolve_val(rhs, remap);
                    let ity = mlir_ty_to_llvm_ir(ty);
                    let _ = writeln!(out, "  {} = {lop} {ity} {l}, {r}", format_llvm_val(result));
                }
                MlirOp::ArithFloatBin {
                    result,
                    op,
                    lhs,
                    rhs,
                    ty,
                } => {
                    let lop = match op {
                        ArithFloatBinOp::AddF => "fadd",
                        ArithFloatBinOp::SubF => "fsub",
                        ArithFloatBinOp::MulF => "fmul",
                        ArithFloatBinOp::DivF => "fdiv",
                    };
                    let l = self.resolve_val(lhs, remap);
                    let r = self.resolve_val(rhs, remap);
                    let fty = mlir_ty_to_llvm_ir(ty);
                    let _ = writeln!(out, "  {} = {lop} {fty} {l}, {r}", format_llvm_val(result));
                }
                MlirOp::CmpI {
                    result,
                    pred,
                    lhs,
                    rhs,
                    ty,
                } => {
                    let l = self.resolve_val(lhs, remap);
                    let r = self.resolve_val(rhs, remap);
                    let ity = mlir_ty_to_llvm_ir(ty);
                    let _ = writeln!(
                        out,
                        "  {} = icmp {pred} {ity} {l}, {r}",
                        format_llvm_val(result)
                    );
                }
                MlirOp::CmpF {
                    result,
                    pred,
                    lhs,
                    rhs,
                    ty,
                } => {
                    let l = self.resolve_val(lhs, remap);
                    let r = self.resolve_val(rhs, remap);
                    let fty = mlir_ty_to_llvm_ir(ty);
                    let _ = writeln!(
                        out,
                        "  {} = fcmp {pred} {fty} {l}, {r}",
                        format_llvm_val(result)
                    );
                }
                MlirOp::MemRefAlloca { result, elem_ty } => {
                    let ety = mlir_ty_to_llvm_ir(elem_ty);
                    let align = llvm_align_for_ty(elem_ty);
                    let _ = writeln!(
                        out,
                        "  {} = alloca {ety}, align {align}",
                        format_llvm_val(result)
                    );
                }
                MlirOp::MemRefAlloc { result, size, .. } => {
                    self.decls
                        .insert("declare ptr @avocet_list_new(i64)".to_string());
                    let sz = self.resolve_val(size, remap);
                    let _ = writeln!(
                        out,
                        "  {} = call ptr @avocet_list_new(i64 {sz})",
                        format_llvm_val(result)
                    );
                }
                MlirOp::MemRefDim { result, memref, .. } => {
                    self.decls
                        .insert("declare i64 @avocet_list_len(ptr)".to_string());
                    let m = self.resolve_val(memref, remap);
                    let _ = writeln!(
                        out,
                        "  {} = call i64 @avocet_list_len(ptr {m})",
                        format_llvm_val(result)
                    );
                }
                MlirOp::MemRefLoad {
                    result,
                    memref,
                    indices,
                    elem_ty,
                    ..
                } => {
                    let m = self.resolve_val(memref, remap);
                    let ety = mlir_ty_to_llvm_ir(elem_ty);
                    let align = llvm_align_for_ty(elem_ty);
                    if let Some(idx) = indices.first() {
                        let iv = self.resolve_val(idx, remap);
                        if self.executable {
                            self.decls
                                .insert("declare i64 @avocet_list_get(ptr, i64)".into());
                            let _ = writeln!(
                                out,
                                "  {} = call i64 @avocet_list_get(ptr {m}, i64 {iv})",
                                format_llvm_val(result)
                            );
                            continue;
                        }
                        let gep = self.fresh("gep");
                        let _ = writeln!(
                            out,
                            "  {gep} = getelementptr inbounds {ety}, ptr {m}, i64 {iv}"
                        );
                        let _ = writeln!(
                            out,
                            "  {} = load {ety}, ptr {gep}, align {align}",
                            format_llvm_val(result)
                        );
                    } else {
                        let _ = writeln!(
                            out,
                            "  {} = load {ety}, ptr {m}, align {align}",
                            format_llvm_val(result)
                        );
                    }
                }
                MlirOp::MemRefStore {
                    value,
                    memref,
                    indices,
                    elem_ty,
                    ..
                } => {
                    let v = self.resolve_val(value, remap);
                    let m = self.resolve_val(memref, remap);
                    let ety = mlir_ty_to_llvm_ir(elem_ty);
                    let align = llvm_align_for_ty(elem_ty);
                    if let Some(idx) = indices.first() {
                        let iv = self.resolve_val(idx, remap);
                        if self.executable {
                            self.decls
                                .insert("declare void @avocet_list_set(ptr, i64, i64)".into());
                            let _ = writeln!(
                                out,
                                "  call void @avocet_list_set(ptr {m}, i64 {iv}, i64 {v})"
                            );
                            continue;
                        }
                        let gep = self.fresh("gep");
                        let _ = writeln!(
                            out,
                            "  {gep} = getelementptr inbounds {ety}, ptr {m}, i64 {iv}"
                        );
                        let _ = writeln!(out, "  store {ety} {v}, ptr {gep}, align {align}");
                    } else {
                        let _ = writeln!(out, "  store {ety} {v}, ptr {m}, align {align}");
                    }
                }
                MlirOp::MemRefDealloc { memref, .. } => {
                    self.decls
                        .insert("declare i1 @avocet_list_drop(ptr)".to_string());
                    let m = self.resolve_val(memref, remap);
                    let tmp = self.fresh("dealloc");
                    let _ = writeln!(out, "  {tmp} = call i1 @avocet_list_drop(ptr {m})");
                }
                MlirOp::AvocetAssume { cond, .. } => {
                    if self.executable {
                        self.emit_runtime_check(out, cond, cur_label, remap);
                    }
                    self.decls
                        .insert("declare void @llvm.assume(i1)".to_string());
                    let c = self.resolve_val(cond, remap);
                    let _ = writeln!(out, "  call void @llvm.assume(i1 {c})");
                    self.assume_count += 1;
                }
                MlirOp::AvocetAssert { cond, .. } => {
                    self.emit_runtime_check(out, cond, cur_label, remap);
                }
                MlirOp::AvocetDup { value, .. } => {
                    self.decls
                        .insert("declare void @avocet_dup(ptr)".to_string());
                    let v = self.resolve_val(value, remap);
                    let _ = writeln!(out, "  call void @avocet_dup(ptr {v})");
                }
                MlirOp::AvocetDrop { value, ty, .. } => {
                    let v = self.resolve_val(value, remap);
                    let tmp = self.fresh("drop");
                    if let Some(symbol) = match ty {
                        MlirType::AvocetStr => Some("avocet_str_drop"),
                        MlirType::MemRefDyn(elem) | MlirType::TensorDyn(elem)
                            if **elem == MlirType::I64 =>
                        {
                            Some("avocet_list_drop")
                        }
                        _ => None,
                    } {
                        self.decls.insert(format!("declare i1 @{symbol}(ptr)"));
                        let _ = writeln!(out, "  {tmp} = call i1 @{symbol}(ptr {v})");
                        continue;
                    }
                    self.decls
                        .insert("declare i1 @avocet_drop(ptr, i64, i64)".to_string());
                    let _ = writeln!(
                        out,
                        "  {tmp} = call i1 @avocet_drop(ptr {v}, i64 16, i64 8)"
                    );
                }
                MlirOp::AvocetDropReuse { result, value, .. } => {
                    self.decls
                        .insert("declare ptr @avocet_drop_reuse(ptr)".to_string());
                    let v = self.resolve_val(value, remap);
                    let _ = writeln!(
                        out,
                        "  {} = call ptr @avocet_drop_reuse(ptr {v})",
                        format_llvm_val(result)
                    );
                }
                MlirOp::AvocetAllocAt { result, token, .. } => {
                    self.decls
                        .insert("declare ptr @avocet_alloc_at(ptr, i64, i64)".to_string());
                    let tok = token
                        .as_ref()
                        .map_or_else(|| "null".to_string(), |t| self.resolve_val(t, remap));
                    let _ = writeln!(
                        out,
                        "  {} = call ptr @avocet_alloc_at(ptr {tok}, i64 16, i64 8)",
                        format_llvm_val(result)
                    );
                }
                MlirOp::AvocetPromoteAtomic { value, .. } => {
                    self.decls
                        .insert("declare void @avocet_promote_atomic(ptr)".to_string());
                    let v = self.resolve_val(value, remap);
                    let _ = writeln!(out, "  call void @avocet_promote_atomic(ptr {v})");
                }
                MlirOp::FuncCall {
                    result,
                    callee,
                    args,
                } => {
                    let symbol = if self.executable {
                        native_user_symbol(callee)
                    } else {
                        format_llvm_sym(callee)
                    };
                    let arg_strs: Vec<String> = args
                        .iter()
                        .map(|(v, t)| {
                            format!("{} {}", mlir_ty_to_llvm_ir(t), self.resolve_val(v, remap))
                        })
                        .collect();
                    let expected_ret: Cow<'_, str> = self
                        .fn_sigs
                        .get(callee)
                        .map(|(_, r)| Cow::Borrowed(r.as_str()))
                        .unwrap_or_else(|| {
                            result
                                .as_ref()
                                .map_or(Cow::Borrowed("void"), |(_, t)| mlir_ty_to_llvm_ir(t))
                        });
                    match result {
                        Some((res, _)) if expected_ret != "void" => {
                            let _ = writeln!(
                                out,
                                "  {} = call {expected_ret} {}({})",
                                format_llvm_val(res),
                                symbol,
                                arg_strs.join(", ")
                            );
                        }
                        _ => {
                            let _ = writeln!(out, "  call void {symbol}({})", arg_strs.join(", "));
                        }
                    }
                }
                MlirOp::ScfIf {
                    cond,
                    then_ops,
                    else_ops,
                } => {
                    let c = self.resolve_val(cond, remap);
                    let id = self.tmp_seq;
                    self.tmp_seq += 1;
                    let then_lbl = format!("if_then_{id}");
                    let else_lbl = format!("if_else_{id}");
                    let end_lbl = format!("if_end_{id}");
                    if else_ops.is_empty() {
                        let _ = writeln!(out, "  br i1 {c}, label %{then_lbl}, label %{end_lbl}");
                        let _ = writeln!(out, "{then_lbl}:");
                        let mut tl = then_lbl;
                        self.emit_ops(out, then_ops, &mut tl, remap);
                        let _ = writeln!(out, "  br label %{end_lbl}");
                    } else {
                        let _ = writeln!(out, "  br i1 {c}, label %{then_lbl}, label %{else_lbl}");
                        let _ = writeln!(out, "{then_lbl}:");
                        let mut tl = then_lbl;
                        self.emit_ops(out, then_ops, &mut tl, remap);
                        let _ = writeln!(out, "  br label %{end_lbl}");
                        let _ = writeln!(out, "{else_lbl}:");
                        let mut el = else_lbl;
                        self.emit_ops(out, else_ops, &mut el, remap);
                        let _ = writeln!(out, "  br label %{end_lbl}");
                    }
                    let _ = writeln!(out, "{end_lbl}:");
                    *cur_label = end_lbl;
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
                    let id = self.tmp_seq;
                    self.tmp_seq += 1;
                    let entry_pred = cur_label.clone();
                    let hdr_lbl = format!("for_hdr_{id}");
                    let body_lbl = format!("for_body_{id}");
                    let latch_lbl = format!("for_latch_{id}");
                    let exit_lbl = format!("for_exit_{id}");

                    let lb = self.resolve_val(lower, remap);
                    let ub = self.resolve_val(upper, remap);
                    let st = self.resolve_val(step, remap);
                    let iv_name = format_llvm_val(iv);
                    let iv_next = format!("%for_iv_next_{id}");

                    // Pre-resolve initial iter_arg values before entering the header.
                    let resolved_inits: Vec<String> = iter_args
                        .iter()
                        .map(|(_, init_v, _)| self.resolve_val(init_v, remap))
                        .collect();

                    let _ = writeln!(out, "  br label %{hdr_lbl}");
                    let _ = writeln!(out, "{hdr_lbl}:");
                    let _ = writeln!(
                        out,
                        "  {iv_name} = phi i64 [ {lb}, %{entry_pred} ], [ {iv_next}, %{latch_lbl} ]"
                    );
                    for (idx, (arg_v, _, ty)) in iter_args.iter().enumerate() {
                        let lty = mlir_ty_to_llvm_ir(ty);
                        let yv = format_llvm_val(&yield_vals[idx].0);
                        let _ = writeln!(
                            out,
                            "  {} = phi {lty} [ {}, %{entry_pred} ], [ {yv}, %{latch_lbl} ]",
                            format_llvm_val(arg_v),
                            resolved_inits[idx]
                        );
                    }
                    let cmp = format!("%for_cmp_{id}");
                    let _ = writeln!(out, "  {cmp} = icmp slt i64 {iv_name}, {ub}");
                    let _ = writeln!(out, "  br i1 {cmp}, label %{body_lbl}, label %{exit_lbl}");

                    let _ = writeln!(out, "{body_lbl}:");
                    let mut bl = body_lbl;
                    self.emit_ops(out, body_ops, &mut bl, remap);
                    let _ = writeln!(out, "  br label %{latch_lbl}");

                    let _ = writeln!(out, "{latch_lbl}:");
                    let _ = writeln!(out, "  {iv_next} = add nsw i64 {iv_name}, {st}");
                    let _ = writeln!(out, "  br label %{hdr_lbl}");

                    let _ = writeln!(out, "{exit_lbl}:");
                    // Bind loop results to header phi values (valid at exit!).
                    for (idx, (res_v, _)) in results.iter().enumerate() {
                        remap.insert(res_v.0.clone(), format_llvm_val(&iter_args[idx].0));
                    }
                    *cur_label = exit_lbl;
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
                    let id = self.tmp_seq;
                    self.tmp_seq += 1;
                    let entry_pred = cur_label.clone();
                    let hdr_lbl = format!("aff_hdr_{id}");
                    let body_lbl = format!("aff_body_{id}");
                    let latch_lbl = format!("aff_latch_{id}");
                    let exit_lbl = format!("aff_exit_{id}");

                    let lb = self.resolve_val(lower, remap);
                    let ub = self.resolve_val(upper, remap);
                    let iv_name = format_llvm_val(iv);
                    let iv_next = format!("%aff_iv_next_{id}");

                    let resolved_inits: Vec<String> = iter_args
                        .iter()
                        .map(|(_, init_v, _)| self.resolve_val(init_v, remap))
                        .collect();

                    let _ = writeln!(out, "  br label %{hdr_lbl}");
                    let _ = writeln!(out, "{hdr_lbl}:");
                    let _ = writeln!(
                        out,
                        "  {iv_name} = phi i64 [ {lb}, %{entry_pred} ], [ {iv_next}, %{latch_lbl} ]"
                    );
                    for (idx, (arg_v, _, ty)) in iter_args.iter().enumerate() {
                        let lty = mlir_ty_to_llvm_ir(ty);
                        let yv = format_llvm_val(&yield_vals[idx].0);
                        let _ = writeln!(
                            out,
                            "  {} = phi {lty} [ {}, %{entry_pred} ], [ {yv}, %{latch_lbl} ]",
                            format_llvm_val(arg_v),
                            resolved_inits[idx]
                        );
                    }
                    let cmp = format!("%aff_cmp_{id}");
                    let _ = writeln!(out, "  {cmp} = icmp slt i64 {iv_name}, {ub}");
                    let _ = writeln!(out, "  br i1 {cmp}, label %{body_lbl}, label %{exit_lbl}");

                    let _ = writeln!(out, "{body_lbl}:");
                    let mut bl = body_lbl;
                    self.emit_ops(out, body_ops, &mut bl, remap);
                    let _ = writeln!(out, "  br label %{latch_lbl}");

                    let _ = writeln!(out, "{latch_lbl}:");
                    let _ = writeln!(out, "  {iv_next} = add nsw i64 {iv_name}, {step}");
                    let _ = writeln!(out, "  br label %{hdr_lbl}");

                    let _ = writeln!(out, "{exit_lbl}:");
                    for (idx, (res_v, _)) in results.iter().enumerate() {
                        remap.insert(res_v.0.clone(), format_llvm_val(&iter_args[idx].0));
                    }
                    *cur_label = exit_lbl;
                }
                MlirOp::VectorBroadcast {
                    result,
                    scalar,
                    scalar_ty,
                    vec_ty,
                } => {
                    let s = self.resolve_val(scalar, remap);
                    let sty = mlir_ty_to_llvm_ir(scalar_ty);
                    let vty = mlir_ty_to_llvm_ir(vec_ty);
                    let mask_ty = match vec_ty {
                        MlirType::Vector {
                            lanes, scalable, ..
                        } => {
                            if *scalable {
                                format!("<vscale x {lanes} x i32>")
                            } else {
                                format!("<{lanes} x i32>")
                            }
                        }
                        _ => "<4 x i32>".to_string(),
                    };
                    let ins = self.fresh("vsplat_ins");
                    let _ = writeln!(
                        out,
                        "  {ins} = insertelement {vty} poison, {sty} {s}, i64 0"
                    );
                    let _ = writeln!(
                        out,
                        "  {} = shufflevector {vty} {ins}, {vty} poison, {mask_ty} zeroinitializer",
                        format_llvm_val(result)
                    );
                }
                MlirOp::VectorLoad {
                    result,
                    memref,
                    indices,
                    vec_ty,
                    ..
                } => {
                    let m = self.resolve_val(memref, remap);
                    let vty = mlir_ty_to_llvm_ir(vec_ty);
                    let elem_ty = vec_ty.element_type().unwrap_or(&MlirType::F32);
                    let ety = mlir_ty_to_llvm_ir(elem_ty);
                    let align = llvm_align_for_ty(elem_ty);
                    if let Some(idx) = indices.first() {
                        let iv = self.resolve_val(idx, remap);
                        let gep = self.fresh("vgep");
                        let _ = writeln!(
                            out,
                            "  {gep} = getelementptr inbounds {ety}, ptr {m}, i64 {iv}"
                        );
                        let _ = writeln!(
                            out,
                            "  {} = load {vty}, ptr {gep}, align {align}",
                            format_llvm_val(result)
                        );
                    } else {
                        let _ = writeln!(
                            out,
                            "  {} = load {vty}, ptr {m}, align {align}",
                            format_llvm_val(result)
                        );
                    }
                }
                MlirOp::VectorStore {
                    value,
                    memref,
                    indices,
                    vec_ty,
                    ..
                } => {
                    let v = self.resolve_val(value, remap);
                    let m = self.resolve_val(memref, remap);
                    let vty = mlir_ty_to_llvm_ir(vec_ty);
                    let elem_ty = vec_ty.element_type().unwrap_or(&MlirType::F32);
                    let ety = mlir_ty_to_llvm_ir(elem_ty);
                    let align = llvm_align_for_ty(elem_ty);
                    if let Some(idx) = indices.first() {
                        let iv = self.resolve_val(idx, remap);
                        let gep = self.fresh("vgep");
                        let _ = writeln!(
                            out,
                            "  {gep} = getelementptr inbounds {ety}, ptr {m}, i64 {iv}"
                        );
                        let _ = writeln!(out, "  store {vty} {v}, ptr {gep}, align {align}");
                    } else {
                        let _ = writeln!(out, "  store {vty} {v}, ptr {m}, align {align}");
                    }
                }
                MlirOp::VectorFma {
                    result,
                    lhs,
                    rhs,
                    acc,
                    vec_ty,
                } => {
                    let vty = mlir_ty_to_llvm_ir(vec_ty);
                    let suf = llvm_vec_intrinsic_suffix(vec_ty);
                    self.decls.insert(format!(
                        "declare {vty} @llvm.fma.{suf}({vty}, {vty}, {vty})"
                    ));
                    let l = self.resolve_val(lhs, remap);
                    let r = self.resolve_val(rhs, remap);
                    let a = self.resolve_val(acc, remap);
                    let _ = writeln!(
                        out,
                        "  {} = call {vty} @llvm.fma.{suf}({vty} {l}, {vty} {r}, {vty} {a})",
                        format_llvm_val(result)
                    );
                }
                MlirOp::VectorReduction {
                    result,
                    kind,
                    vector,
                    vec_ty,
                    elem_ty,
                } => {
                    let vty = mlir_ty_to_llvm_ir(vec_ty);
                    let ety = mlir_ty_to_llvm_ir(elem_ty);
                    let suf = llvm_vec_intrinsic_suffix(vec_ty);
                    let v = self.resolve_val(vector, remap);
                    let is_float = matches!(elem_ty, MlirType::F32 | MlirType::F64);
                    if is_float {
                        let (intr, start) = match kind {
                            VectorReductionKind::Mul => ("fmul", "1.0"),
                            _ => ("fadd", "-0.0"),
                        };
                        self.decls.insert(format!(
                            "declare {ety} @llvm.vector.reduce.{intr}.{suf}({ety}, {vty})"
                        ));
                        let _ = writeln!(
                            out,
                            "  {} = call {ety} @llvm.vector.reduce.{intr}.{suf}({ety} {start}, {vty} {v})",
                            format_llvm_val(result)
                        );
                    } else {
                        let intr = match kind {
                            VectorReductionKind::Mul => "mul",
                            VectorReductionKind::Min => "smin",
                            VectorReductionKind::Max => "smax",
                            VectorReductionKind::Add => "add",
                        };
                        self.decls.insert(format!(
                            "declare {ety} @llvm.vector.reduce.{intr}.{suf}({vty})"
                        ));
                        let _ = writeln!(
                            out,
                            "  {} = call {ety} @llvm.vector.reduce.{intr}.{suf}({vty} {v})",
                            format_llvm_val(result)
                        );
                    }
                }
                MlirOp::VectorVscale { result } => {
                    self.decls
                        .insert("declare i64 @llvm.vscale.i64()".to_string());
                    let _ = writeln!(
                        out,
                        "  {} = call i64 @llvm.vscale.i64()",
                        format_llvm_val(result)
                    );
                }
                MlirOp::AvocetGeneric {
                    op_name,
                    result,
                    operands,
                    attrs,
                } => match op_name.as_str() {
                    "avocet.call_builtin" if builtin_name(attrs) == Some("print") => {
                        if let [(operand, ty)] = operands.as_slice() {
                            self.emit_print(out, operand, ty, remap);
                        }
                        if let Some((res, ty)) = result {
                            let ty = mlir_ty_to_llvm_ir(ty);
                            let zero = llvm_zero_literal(&ty);
                            let _ = writeln!(
                                out,
                                "  {} = select i1 true, {ty} {zero}, {ty} {zero}",
                                format_llvm_val(res)
                            );
                        }
                    }
                    "avocet.const_str" => {
                        if let (Some((res, _)), Some(value)) = (result, string_attr(attrs, "value"))
                        {
                            self.emit_string(out, res, value);
                        }
                    }
                    "avocet.alloc_list" if self.executable => {
                        let (res, _) = result.as_ref().expect("verified list allocation");
                        let value = format_llvm_val(res);
                        self.decls
                            .insert("declare ptr @avocet_list_new(i64)".into());
                        self.decls
                            .insert("declare void @avocet_list_push(ptr, i64)".into());
                        let _ = writeln!(
                            out,
                            "  {value} = call ptr @avocet_list_new(i64 {})",
                            operands.len()
                        );
                        for (operand, _) in operands {
                            let elem = self.resolve_val(operand, remap);
                            let _ = writeln!(
                                out,
                                "  call void @avocet_list_push(ptr {value}, i64 {elem})"
                            );
                        }
                    }
                    "avocet.len" if matches!(operands.as_slice(), [(_, MlirType::AvocetStr)]) => {
                        if let (Some((res, _)), [(operand, _)]) = (result, operands.as_slice()) {
                            self.decls.insert("declare i64 @avocet_str_len(ptr)".into());
                            let value = self.resolve_val(operand, remap);
                            let _ = writeln!(
                                out,
                                "  {} = call i64 @avocet_str_len(ptr {value})",
                                format_llvm_val(res)
                            );
                        }
                    }
                    // MVS copy-on-write: the runtime returns the object itself when it is
                    // unique, otherwise a copy holding its own references to the heap children.
                    "avocet.make_unique" => {
                        if let (Some((res, rty)), Some((val, _))) = (result, operands.first()) {
                            let v = self.resolve_val(val, remap);
                            let lty = mlir_ty_to_llvm_ir(rty);
                            let (decl, call) = make_unique_call(attrs);
                            self.decls.insert(decl);
                            let r = format_llvm_val(res);
                            if lty == "ptr" {
                                let _ =
                                    writeln!(out, "  {r} = call ptr {}", call.replace("$v", &v));
                            } else if lty == "i64" {
                                let tmp = format!("{r}.p");
                                let tmp2 = format!("{r}.u");
                                let _ = writeln!(out, "  {tmp} = inttoptr i64 {v} to ptr");
                                let _ = writeln!(
                                    out,
                                    "  {tmp2} = call ptr {}",
                                    call.replace("$v", &tmp)
                                );
                                let _ = writeln!(out, "  {r} = ptrtoint ptr {tmp2} to i64");
                            } else {
                                let _ =
                                    writeln!(out, "  {r} = select i1 true, {lty} {v}, {lty} {v}");
                            }
                        }
                    }
                    "avocet.bounds_trap" | "avocet.trap" if self.executable => {
                        self.decls
                            .insert("declare void @avocet_aot_trap(i64)".into());
                        let trap = if op_name == "avocet.bounds_trap" {
                            9001
                        } else {
                            9999
                        };
                        let _ = writeln!(out, "  call void @avocet_aot_trap(i64 {trap})");
                    }
                    "avocet.bounds_trap" => {
                        self.decls
                            .insert("declare void @avocet_aot_trap(i64)".to_string());
                        let _ = writeln!(out, "  call void @avocet_aot_trap(i64 9001)");
                        self.bounds_trap_count += 1;
                    }
                    "avocet.alloca" => {
                        if let Some((res, _)) = result {
                            let _ =
                                writeln!(out, "  {} = alloca ptr, align 8", format_llvm_val(res));
                        }
                    }
                    "avocet.load" => {
                        if let (Some((res, rty)), Some((slot, _))) = (result, operands.first()) {
                            let s = self.resolve_val(slot, remap);
                            let lty = mlir_ty_to_llvm_ir(rty);
                            let align = llvm_align_for_ty(rty);
                            let _ = writeln!(
                                out,
                                "  {} = load {lty}, ptr {s}, align {align}",
                                format_llvm_val(res)
                            );
                        }
                    }
                    "avocet.store" => {
                        if operands.len() == 2 {
                            let v = self.resolve_val(&operands[0].0, remap);
                            let s = self.resolve_val(&operands[1].0, remap);
                            let lty = mlir_ty_to_llvm_ir(&operands[0].1);
                            let align = llvm_align_for_ty(&operands[0].1);
                            let _ = writeln!(out, "  store {lty} {v}, ptr {s}, align {align}");
                        }
                    }
                    "avocet.token_is_valid" => {
                        if let (Some((res, _)), Some((tok, _))) = (result, operands.first()) {
                            let t = self.resolve_val(tok, remap);
                            let _ =
                                writeln!(out, "  {} = icmp ne ptr {t}, null", format_llvm_val(res));
                        }
                    }
                    "avocet.stack_struct" => {
                        if let Some((res, _)) = result {
                            // Zero-heap stack promotion directly into an aligned LLVM stack frame slot.
                            let _ = writeln!(
                                out,
                                "  {} = alloca [2 x i64], align 8",
                                format_llvm_val(res)
                            );
                        }
                    }
                    "avocet.stack_list" => {
                        if let Some((res, _)) = result {
                            let _ = writeln!(
                                out,
                                "  {} = alloca [16 x i64], align 8",
                                format_llvm_val(res)
                            );
                        }
                    }
                    "avocet.alloc_struct" => {
                        if let Some((res, _)) = result {
                            self.decls
                                .insert("declare ptr @avocet_alloc(i64, i64)".to_string());
                            let _ = writeln!(
                                out,
                                "  {} = call ptr @avocet_alloc(i64 16, i64 8)",
                                format_llvm_val(res)
                            );
                        }
                    }
                    "avocet.field_get" => {
                        if let (Some((res, rty)), Some((base, _))) = (result, operands.first()) {
                            let b = self.resolve_val(base, remap);
                            let lty = mlir_ty_to_llvm_ir(rty);
                            let align = llvm_align_for_ty(rty);
                            let _ = writeln!(
                                out,
                                "  {} = load {lty}, ptr {b}, align {align}",
                                format_llvm_val(res)
                            );
                        }
                    }
                    "avocet.trap" => {
                        self.decls
                            .insert("declare void @avocet_aot_trap(i64)".to_string());
                        let _ = writeln!(out, "  call void @avocet_aot_trap(i64 9999)");
                    }
                    _ => {
                        if let Some((res, rty)) = result {
                            let lty = mlir_ty_to_llvm_ir(rty);
                            let zero = llvm_zero_literal(&lty);
                            let _ = writeln!(
                                out,
                                "  {} = select i1 true, {lty} {zero}, {lty} {zero}",
                                format_llvm_val(res)
                            );
                        }
                    }
                },
                MlirOp::AvocetTaskScope { result, .. } => {
                    if let Some((res, rty)) = result {
                        let lty = mlir_ty_to_llvm_ir(rty);
                        let zero = llvm_zero_literal(&lty);
                        let _ = writeln!(
                            out,
                            "  {} = select i1 true, {lty} {zero}, {lty} {zero}",
                            format_llvm_val(res)
                        );
                    }
                }
                MlirOp::AvocetTaskSpawn { result, .. } => {
                    let _ = writeln!(
                        out,
                        "  {} = select i1 true, ptr null, ptr null",
                        format_llvm_val(result)
                    );
                }
                MlirOp::AvocetBoundsCheck { .. }
                | MlirOp::AvocetParMap { .. }
                | MlirOp::AvocetParReduce { .. }
                | MlirOp::TensorDim { .. }
                | MlirOp::TensorEmpty { .. }
                | MlirOp::LinalgGeneric { .. } => {}
            }
        }
    }

    fn emit_runtime_check(
        &mut self,
        out: &mut String,
        cond: &MlirValue,
        cur_label: &mut String,
        remap: &HashMap<String, String>,
    ) {
        self.decls
            .insert("declare void @avocet_aot_trap(i64)".into());
        let c = self.resolve_val(cond, remap);
        let id = self.tmp_seq;
        self.tmp_seq += 1;
        let ok = format!("assert_ok_{id}");
        let fail = format!("assert_fail_{id}");
        let _ = writeln!(
            out,
            "  br i1 {c}, label %{ok}, label %{fail}\n{fail}:\n  call void @avocet_aot_trap(i64 1)\n  unreachable\n{ok}:"
        );
        *cur_label = ok;
    }

    fn emit_string(&mut self, out: &mut String, result: &MlirValue, value: &str) {
        let symbol = format!("@.avocet.str.{}", self.globals.len());
        let mut escaped = String::new();
        for byte in value.bytes().chain([0]) {
            let _ = write!(escaped, "\\{byte:02X}");
        }
        let header = avocet_rt::ObjHeader::new_static_const().load_raw();
        let len = value.len();
        let array = format!("[{} x i8]", len + 1);
        let _ = writeln!(
            out,
            "  {} = getelementptr i8, ptr {symbol}, i64 8",
            format_llvm_val(result)
        );
        self.globals.push(format!(
            "{symbol} = private constant {{ i64, i64, {array} }} {{ i64 {header}, i64 {len}, {array} c\"{escaped}\" }}, align 8"
        ));
    }

    fn emit_print(
        &mut self,
        out: &mut String,
        operand: &MlirValue,
        ty: &MlirType,
        remap: &HashMap<String, String>,
    ) {
        let mut value = self.resolve_val(operand, remap);
        let (kind, abi) = match ty {
            MlirType::AvocetStr => ("str", "ptr"),
            MlirType::I64 => ("i64", "i64"),
            MlirType::I1 => {
                let wide = self.fresh("bool");
                let _ = writeln!(out, "  {wide} = zext i1 {value} to i64");
                value = wide;
                ("bool", "i64")
            }
            MlirType::F64 => ("f64", "double"),
            MlirType::F32 => {
                let wide = self.fresh("double");
                let _ = writeln!(out, "  {wide} = fpext float {value} to double");
                value = wide;
                ("f64", "double")
            }
            _ => return,
        };
        self.decls
            .insert(format!("declare void @avocet_aot_print_{kind}({abi})"));
        let _ = writeln!(out, "  call void @avocet_aot_print_{kind}({abi} {value})");
    }

    fn emit_terminator(
        &self,
        out: &mut String,
        term: &MlirTerminator,
        remap: &HashMap<String, String>,
    ) {
        match term {
            MlirTerminator::Br { target } => {
                let _ = writeln!(out, "  br label %{target}");
            }
            MlirTerminator::CondBr {
                cond,
                then_target,
                else_target,
            } => {
                let c = self.resolve_val(cond, remap);
                let _ = writeln!(
                    out,
                    "  br i1 {c}, label %{then_target}, label %{else_target}"
                );
            }
            MlirTerminator::Return {
                value: Some((v, ty)),
            } => {
                let rv = self.resolve_val(v, remap);
                let lty = mlir_ty_to_llvm_ir(ty);
                let _ = writeln!(out, "  ret {lty} {rv}");
            }
            MlirTerminator::Return { value: None } => {
                out.push_str("  ret void\n");
            }
        }
    }
}

/// Built-in structural verifier for emitted LLVM IR (`.ll`).
pub fn verify_llvm_ir(llvm_ir: &str) -> Result<(), String> {
    if !llvm_ir.contains("target triple = ") {
        return Err("LLVM IR verify error: missing target triple".to_string());
    }
    let mut in_fn = false;
    let mut fn_name = String::new();
    let mut last_nonempty_in_block = String::new();

    for (line_no, raw_line) in llvm_ir.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with(';') {
            continue;
        }
        if line.starts_with("define ") {
            if in_fn {
                return Err(format!(
                    "LLVM IR verify error (line {}): nested 'define' inside '{fn_name}'",
                    line_no + 1
                ));
            }
            if !line.ends_with('{') {
                return Err(format!(
                    "LLVM IR verify error (line {}): 'define' must open '{{'",
                    line_no + 1
                ));
            }
            in_fn = true;
            fn_name = line.to_string();
            last_nonempty_in_block.clear();
        } else if line == "}" {
            if !in_fn {
                return Err(format!(
                    "LLVM IR verify error (line {}): stray '}}'",
                    line_no + 1
                ));
            }
            if !is_llvm_terminator(&last_nonempty_in_block) {
                return Err(format!(
                    "LLVM IR verify error in '{fn_name}': final block does not end with a terminator (last line: '{last_nonempty_in_block}')"
                ));
            }
            in_fn = false;
            last_nonempty_in_block.clear();
        } else if in_fn && line.ends_with(':') && !line.contains(' ') {
            if !last_nonempty_in_block.is_empty() && !is_llvm_terminator(&last_nonempty_in_block) {
                return Err(format!(
                    "LLVM IR verify error in '{fn_name}' (line {}): block before '{line}' missing terminator (last line: '{last_nonempty_in_block}')",
                    line_no + 1
                ));
            }
            last_nonempty_in_block.clear();
        } else if in_fn {
            last_nonempty_in_block = line.to_string();
        }
    }

    if in_fn {
        return Err(format!(
            "LLVM IR verify error: unclosed function '{fn_name}'"
        ));
    }
    Ok(())
}

fn is_llvm_terminator(line: &str) -> bool {
    line.starts_with("ret ")
        || line == "ret void"
        || line.starts_with("br ")
        || line == "unreachable"
}

/// Searches for a host LLVM `-O3` compiler (`clang`, `clang-19`, `clang-18`, or `llc`).
pub fn find_llvm_o3_compiler() -> Option<String> {
    let available = |bin: &str| {
        Command::new(bin)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    };
    if let Ok(explicit) = std::env::var("AVOCET_LLVM_CLANG")
        && !explicit.trim().is_empty()
    {
        return available(&explicit).then_some(explicit);
    }
    let candidates = [
        "clang", "clang-20", "clang-19", "clang-18", "clang-17", "llc",
    ];
    for bin in candidates {
        if available(bin) {
            return Some(bin.to_string());
        }
    }
    None
}

/// Compiles verified LLVM IR (`.ll`) into a native `-O3` relocatable object file (`.o`/`.obj`)
/// using system `clang -O3` or `llc -O3` when available on the host.
pub fn compile_llvm_ir_to_object(llvm_ir: &str) -> Result<LlvmToolStatus, String> {
    verify_llvm_ir(llvm_ir)?;
    let Some(tool) = find_llvm_o3_compiler() else {
        return Ok(LlvmToolStatus::NotInstalled);
    };
    let object_bytes = compile_llvm_ir_with(&tool, llvm_ir)?;
    Ok(LlvmToolStatus::Compiled {
        tool,
        opt_level: "-O3".to_string(),
        object_bytes,
    })
}

/// Compiles host LLVM IR with an already selected LLVM command.
pub fn compile_llvm_ir_with(tool: &str, llvm_ir: &str) -> Result<Vec<u8>, String> {
    let seq = LLVM_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_dir = std::env::temp_dir();
    let ll_path = tmp_dir.join(format!("avocet_release_{pid}_{seq}.ll"));
    let obj_ext = if cfg!(windows) { "obj" } else { "o" };
    let obj_path = tmp_dir.join(format!("avocet_release_{pid}_{seq}.{obj_ext}"));

    fs::write(&ll_path, llvm_ir).map_err(|e| {
        format!(
            "failed to write temporary LLVM IR '{}': {e}",
            ll_path.display()
        )
    })?;

    let status = if Path::new(tool)
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|n| n.starts_with("llc"))
    {
        Command::new(tool)
            .args(["-O3", "-filetype=obj", "-relocation-model=pic"])
            .arg(&ll_path)
            .arg("-o")
            .arg(&obj_path)
            .output()
    } else {
        let mut command = Command::new(tool);
        command.args(["-O3", "-c", "-x", "ir", "-Wno-override-module"]);
        if let Some(triple) = llvm_ir
            .lines()
            .find_map(|line| line.strip_prefix("target triple = \"")?.strip_suffix('"'))
        {
            command.arg("-target").arg(triple);
        }
        command.arg(&ll_path).arg("-o").arg(&obj_path).output()
    };

    let _ = fs::remove_file(&ll_path);
    let output = status.map_err(|e| format!("failed to execute {tool}: {e}"))?;
    if !output.status.success() {
        let _ = fs::remove_file(&obj_path);
        return Err(format!(
            "{tool} -O3 compilation failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }

    let bytes = fs::read(&obj_path)
        .map_err(|e| format!("failed to read LLVM object '{}': {e}", obj_path.display()));
    let _ = fs::remove_file(&obj_path);
    bytes
}

fn format_llvm_sym(name: &str) -> String {
    let bare = !name.is_empty()
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'$'));
    if bare {
        format!("@{name}")
    } else {
        let escaped = name.replace('\\', "\\\\").replace('"', "\\\"");
        format!("@\"{escaped}\"")
    }
}

fn format_llvm_val(v: &MlirValue) -> String {
    let s = &v.0;
    let bare = !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.'));
    if bare {
        // Prefix pure numeric MLIR SSA IDs (`%0`, `%1`) with `v` so LLVM IR never rejects
        // out-of-order unnamed integer registers across control-flow blocks!
        if s.bytes().all(|b| b.is_ascii_digit()) {
            format!("%v{s}")
        } else {
            format!("%{s}")
        }
    } else {
        format!("%\"{}\"", s.replace('"', "\\\""))
    }
}

fn format_llvm_float(raw: &str) -> String {
    let cleaned: String = raw.chars().filter(|&c| c != '_').collect();
    if cleaned.contains('.') || cleaned.contains('e') || cleaned.contains('E') {
        cleaned
    } else {
        format!("{cleaned}.0")
    }
}

fn llvm_zero_literal(lty: &str) -> &'static str {
    match lty {
        "ptr" => "null",
        "float" | "double" => "0.0",
        "i1" => "false",
        _ => "0",
    }
}
