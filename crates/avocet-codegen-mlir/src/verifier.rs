//! Built-in MLIR SSA Dominance / Dialect Verifier & `mlir-opt` Subprocess Verification Bridge
//! (Week 27, RFC-0003).
//!
//! Guarantees that every emitted [`MlirModule`] satisfies:
//! 1. Unique function symbols and unique block labels per function.
//! 2. Valid CFG edges (no dangling targets, no branches directly into the unlabeled entry block).
//! 3. Strict Single-Static-Assignment (SSA) single-definition rule.
//! 4. Full CFG dominator-tree verification (every operand use is strictly dominated by its def).
//! 5. Exact MLIR type checking across `arith`, `cf`, `func`, and `avocet` dialect operations.
//! 6. Optional upstream `mlir-opt --allow-unregistered-dialect` round-trip verification when
//!    `mlir-opt` is installed on the host or CI runner.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::process::{Command, Stdio};

use crate::dialect::{
    MlirFunc, MlirModule, MlirOp, MlirPrintMode, MlirTerminator, MlirType, MlirValue,
};
use crate::sys_bridge::{NativeMlirBridgeStatus, verify_in_process_c_api};

/// Outcome of running external `mlir-opt --allow-unregistered-dialect` verification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MlirOptStatus {
    /// `mlir-opt` executed and accepted the emitted MLIR IR with exit code 0.
    Passed {
        tool: String,
        roundtrip_mlir: String,
    },
    /// No `mlir-opt` executable was found in `MLIR_OPT` or `PATH`.
    NotInstalled,
}

/// Combined verification report from the built-in verifier, optional C-API bridge, and `mlir-opt`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MlirVerifyReport {
    pub builtin_verified: bool,
    pub native_c_api: NativeMlirBridgeStatus,
    pub mlir_opt: MlirOptStatus,
    pub generic_mlir: String,
}

/// Runs strict built-in SSA dominance, CFG, and `avocet` dialect verification on `module`.
pub fn verify_mlir_module(module: &MlirModule) -> Result<(), String> {
    let mut fn_names = HashSet::new();
    for func in &module.functions {
        if !fn_names.insert(func.name.as_str()) {
            return Err(format!(
                "MLIR verify error: duplicate function '@{}'",
                func.name
            ));
        }
        verify_mlir_func(func)?;
    }
    Ok(())
}

/// Runs built-in verification, optional `--features mlir-sys` C-API verification, and optional
/// `mlir-opt --allow-unregistered-dialect` verification on `module`.
pub fn verify_mlir_module_full(module: &MlirModule) -> Result<MlirVerifyReport, String> {
    verify_mlir_module(module)?;
    let generic_mlir = module.print(MlirPrintMode::Generic);
    let native_c_api = verify_in_process_c_api(&generic_mlir)?;
    let mlir_opt = verify_with_mlir_opt(&generic_mlir)?;
    Ok(MlirVerifyReport {
        builtin_verified: true,
        native_c_api,
        mlir_opt,
        generic_mlir,
    })
}

fn verify_mlir_func(func: &MlirFunc) -> Result<(), String> {
    if func.blocks.is_empty() {
        return Ok(());
    }

    // 1. Index block labels and verify uniqueness.
    let mut label_to_idx: HashMap<&str, usize> = HashMap::new();
    for (idx, bb) in func.blocks.iter().enumerate() {
        if label_to_idx.insert(bb.label.as_str(), idx).is_some() {
            return Err(format!(
                "MLIR verify error in '@{}': duplicate block label '^{}'",
                func.name, bb.label
            ));
        }
    }

    // 2. Build predecessor lists and verify branch targets.
    let n = func.blocks.len();
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (bb_idx, bb) in func.blocks.iter().enumerate() {
        let targets: Vec<&str> = match &bb.terminator {
            MlirTerminator::Br { target } => vec![target.as_str()],
            MlirTerminator::CondBr {
                then_target,
                else_target,
                ..
            } => vec![then_target.as_str(), else_target.as_str()],
            MlirTerminator::Return { .. } => Vec::new(),
        };
        for t in targets {
            let Some(&t_idx) = label_to_idx.get(t) else {
                return Err(format!(
                    "MLIR verify error in '@{}': block '^{}' branches to unknown label '^{t}'",
                    func.name, bb.label
                ));
            };
            if t_idx == 0 {
                return Err(format!(
                    "MLIR verify error in '@{}': block '^{}' branches into unlabeled entry block '^{t}'",
                    func.name, bb.label
                ));
            }
            preds[t_idx].push(bb_idx);
        }
    }

    // 3. Compute reachability from entry block 0 and exact dominator sets.
    let mut reachable = vec![false; n];
    let mut stack = vec![0usize];
    reachable[0] = true;
    while let Some(cur) = stack.pop() {
        let targets: Vec<&str> = match &func.blocks[cur].terminator {
            MlirTerminator::Br { target } => vec![target.as_str()],
            MlirTerminator::CondBr {
                then_target,
                else_target,
                ..
            } => vec![then_target.as_str(), else_target.as_str()],
            MlirTerminator::Return { .. } => Vec::new(),
        };
        for t in targets {
            let t_idx = label_to_idx[t];
            if !reachable[t_idx] {
                reachable[t_idx] = true;
                stack.push(t_idx);
            }
        }
    }

    let all_blocks: HashSet<usize> = (0..n).collect();
    let mut dom: Vec<HashSet<usize>> = vec![all_blocks.clone(); n];
    dom[0] = HashSet::from([0usize]);
    let mut changed = true;
    while changed {
        changed = false;
        for b in 1..n {
            if !reachable[b] {
                continue;
            }
            let r_preds: Vec<usize> = preds[b].iter().copied().filter(|&p| reachable[p]).collect();
            if r_preds.is_empty() {
                continue;
            }
            let mut new_dom = dom[r_preds[0]].clone();
            for &p in &r_preds[1..] {
                new_dom.retain(|x| dom[p].contains(x));
            }
            new_dom.insert(b);
            if new_dom != dom[b] {
                dom[b] = new_dom;
                changed = true;
            }
        }
    }

    // 4. First pass: record every top-level SSA definition `(def_block, def_op_idx, MlirType)`
    //    and check single-definition SSA property.
    //    Function params live at `(0, None)`.
    let mut defs: HashMap<String, (usize, Option<usize>, MlirType)> = HashMap::new();
    for p in &func.params {
        if defs
            .insert(p.value.0.clone(), (0, None, p.ty.clone()))
            .is_some()
        {
            return Err(format!(
                "MLIR verify error in '@{}': duplicate parameter '{}'",
                func.name, p.value
            ));
        }
    }
    for (bb_idx, bb) in func.blocks.iter().enumerate() {
        for (op_idx, op) in bb.ops.iter().enumerate() {
            for (res, ty) in op_results(op) {
                if defs
                    .insert(res.0.clone(), (bb_idx, Some(op_idx), ty))
                    .is_some()
                {
                    return Err(format!(
                        "MLIR verify error in '@{}': SSA value '{}' defined multiple times",
                        func.name, res
                    ));
                }
            }
        }
    }

    // 5. Second pass: verify dominance, memref element interfaces, nested `scf` regions,
    //    and exact operand types for every op and terminator.
    let check_use = |use_bb: usize,
                     use_op_idx: Option<usize>,
                     val: &MlirValue,
                     expected_ty: &MlirType,
                     region_locals: &HashMap<String, MlirType>|
     -> Result<(), String> {
        if let Some(actual_ty) = region_locals.get(&val.0) {
            if actual_ty != expected_ty {
                return Err(format!(
                    "MLIR verify error in '@{}': type mismatch for region SSA value '{}': expected '{expected_ty}', defined as '{actual_ty}'",
                    func.name, val
                ));
            }
            return Ok(());
        }
        let Some((def_bb, def_op_idx, actual_ty)) = defs.get(&val.0) else {
            return Err(format!(
                "MLIR verify error in '@{}': use of undefined SSA value '{}'",
                func.name, val
            ));
        };
        if actual_ty != expected_ty {
            return Err(format!(
                "MLIR verify error in '@{}': type mismatch for '{}': expected '{expected_ty}', defined as '{actual_ty}'",
                func.name, val
            ));
        }
        if !reachable[use_bb] {
            return Ok(());
        }
        let dominates = if *def_bb == use_bb {
            match (*def_op_idx, use_op_idx) {
                (None, _) => true,
                (Some(_), None) => true,
                (Some(d), Some(u)) => d < u,
            }
        } else {
            dom[use_bb].contains(def_bb)
        };
        if !dominates {
            return Err(format!(
                "MLIR verify error in '@{}': SSA value '{}' defined in '^{}' does not dominate use in '^{}'",
                func.name, val, func.blocks[*def_bb].label, func.blocks[use_bb].label
            ));
        }
        Ok(())
    };

    #[allow(clippy::too_many_arguments)]
    fn verify_op_recursive<F>(
        func_name: &str,
        bb_idx: usize,
        op_idx: Option<usize>,
        op: &MlirOp,
        region_locals: &HashMap<String, MlirType>,
        check_use: &F,
    ) -> Result<(), String>
    where
        F: Fn(
            usize,
            Option<usize>,
            &MlirValue,
            &MlirType,
            &HashMap<String, MlirType>,
        ) -> Result<(), String>,
    {
        // Validate MemRefElementTypeInterface on memref allocation ops.
        if let MlirOp::MemRefAlloca { elem_ty, .. } | MlirOp::MemRefAlloc { elem_ty, .. } = op
            && !elem_ty.is_valid_memref_elem()
        {
            return Err(format!(
                "MLIR verify error in '@{func_name}': invalid memref element type '{elem_ty}'"
            ));
        }

        for (operand, expected_ty) in op_operands(op) {
            check_use(bb_idx, op_idx, operand, &expected_ty, region_locals)?;
        }

        match op {
            MlirOp::ScfIf {
                then_ops, else_ops, ..
            } => {
                let mut then_scope = region_locals.clone();
                for inner in then_ops {
                    verify_op_recursive(func_name, bb_idx, op_idx, inner, &then_scope, check_use)?;
                    for (rv, rty) in op_results(inner) {
                        then_scope.insert(rv.0.clone(), rty);
                    }
                }
                let mut else_scope = region_locals.clone();
                for inner in else_ops {
                    verify_op_recursive(func_name, bb_idx, op_idx, inner, &else_scope, check_use)?;
                    for (rv, rty) in op_results(inner) {
                        else_scope.insert(rv.0.clone(), rty);
                    }
                }
            }
            MlirOp::ScfFor {
                results,
                iv,
                iter_args,
                body_ops,
                yield_vals,
                ..
            } => {
                if results.len() != iter_args.len() || yield_vals.len() != iter_args.len() {
                    return Err(format!(
                        "MLIR verify error in '@{func_name}': scf.for results/iter_args/yield arity mismatch"
                    ));
                }
                let mut body_scope = region_locals.clone();
                body_scope.insert(iv.0.clone(), MlirType::Index);
                for (arg_v, _, ty) in iter_args {
                    body_scope.insert(arg_v.0.clone(), ty.clone());
                }
                for inner in body_ops {
                    verify_op_recursive(func_name, bb_idx, op_idx, inner, &body_scope, check_use)?;
                    for (rv, rty) in op_results(inner) {
                        body_scope.insert(rv.0.clone(), rty);
                    }
                }
                for ((yv, yty), (_, _, expected_ty)) in yield_vals.iter().zip(iter_args.iter()) {
                    if yty != expected_ty {
                        return Err(format!(
                            "MLIR verify error in '@{func_name}': scf.yield type '{yty}' does not match iter_arg type '{expected_ty}'"
                        ));
                    }
                    check_use(bb_idx, op_idx, yv, expected_ty, &body_scope)?;
                }
            }
            MlirOp::LinalgGeneric {
                ins,
                outs,
                block_args,
                body_ops,
                yield_val,
                ..
            } => {
                if block_args.len() != ins.len() + outs.len() {
                    return Err(format!(
                        "MLIR verify error in '@{func_name}': linalg.generic block_args ({}) must equal ins ({}) + outs ({})",
                        block_args.len(),
                        ins.len(),
                        outs.len()
                    ));
                }
                let mut body_scope = region_locals.clone();
                for (arg_v, ty) in block_args {
                    body_scope.insert(arg_v.0.clone(), ty.clone());
                }
                for inner in body_ops {
                    verify_op_recursive(func_name, bb_idx, op_idx, inner, &body_scope, check_use)?;
                    for (rv, rty) in op_results(inner) {
                        body_scope.insert(rv.0.clone(), rty);
                    }
                }
                check_use(bb_idx, op_idx, &yield_val.0, &yield_val.1, &body_scope)?;
            }
            MlirOp::AffineFor {
                results,
                iv,
                iter_args,
                body_ops,
                yield_vals,
                step,
                ..
            } => {
                if *step <= 0 {
                    return Err(format!(
                        "MLIR verify error in '@{func_name}': affine.for step must be positive (got {step})"
                    ));
                }
                if results.len() != iter_args.len() || yield_vals.len() != iter_args.len() {
                    return Err(format!(
                        "MLIR verify error in '@{func_name}': affine.for results/iter_args/yield arity mismatch"
                    ));
                }
                let mut body_scope = region_locals.clone();
                body_scope.insert(iv.0.clone(), MlirType::Index);
                for (arg_v, _, ty) in iter_args {
                    body_scope.insert(arg_v.0.clone(), ty.clone());
                }
                for inner in body_ops {
                    verify_op_recursive(func_name, bb_idx, op_idx, inner, &body_scope, check_use)?;
                    for (rv, rty) in op_results(inner) {
                        body_scope.insert(rv.0.clone(), rty);
                    }
                }
                for ((yv, yty), (_, _, expected_ty)) in yield_vals.iter().zip(iter_args.iter()) {
                    if yty != expected_ty {
                        return Err(format!(
                            "MLIR verify error in '@{func_name}': affine.yield type '{yty}' does not match iter_arg type '{expected_ty}'"
                        ));
                    }
                    check_use(bb_idx, op_idx, yv, expected_ty, &body_scope)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    let empty_region: HashMap<String, MlirType> = HashMap::new();
    for (bb_idx, bb) in func.blocks.iter().enumerate() {
        for (op_idx, op) in bb.ops.iter().enumerate() {
            verify_op_recursive(
                &func.name,
                bb_idx,
                Some(op_idx),
                op,
                &empty_region,
                &check_use,
            )?;
        }
        match &bb.terminator {
            MlirTerminator::Br { .. } => {}
            MlirTerminator::CondBr { cond, .. } => {
                check_use(bb_idx, None, cond, &MlirType::I1, &empty_region)?;
            }
            MlirTerminator::Return { value } => match (&func.return_ty, value) {
                (Some(expected_ret), Some((v, vty))) => {
                    if vty != expected_ret {
                        return Err(format!(
                            "MLIR verify error in '@{}': return type mismatch (expected '{expected_ret}', found '{vty}')",
                            func.name
                        ));
                    }
                    check_use(bb_idx, None, v, expected_ret, &empty_region)?;
                }
                (None, None) => {}
                (expected, actual) => {
                    return Err(format!(
                        "MLIR verify error in '@{}': return arity mismatch (func returns {:?}, terminator returns {:?})",
                        func.name, expected, actual
                    ));
                }
            },
        }
    }

    Ok(())
}

fn op_results(op: &MlirOp) -> Vec<(&MlirValue, MlirType)> {
    match op {
        MlirOp::ConstInt { result, ty, .. }
        | MlirOp::ConstFloat { result, ty, .. }
        | MlirOp::ArithIntBin { result, ty, .. }
        | MlirOp::ArithFloatBin { result, ty, .. } => vec![(result, ty.clone())],
        MlirOp::ConstBool { result, .. }
        | MlirOp::CmpI { result, .. }
        | MlirOp::CmpF { result, .. } => vec![(result, MlirType::I1)],
        MlirOp::ConstIndex { result, .. }
        | MlirOp::MemRefDim { result, .. }
        | MlirOp::TensorDim { result, .. }
        | MlirOp::VectorVscale { result } => {
            vec![(result, MlirType::Index)]
        }
        MlirOp::TensorEmpty {
            result, elem_ty, ..
        } => vec![(result, MlirType::TensorDyn(Box::new(elem_ty.clone())))],
        MlirOp::LinalgGeneric { result, .. } => {
            result.iter().map(|(v, t)| (v, t.clone())).collect()
        }
        MlirOp::AffineFor { results, .. } => results.iter().map(|(v, t)| (v, t.clone())).collect(),
        MlirOp::VectorBroadcast { result, vec_ty, .. }
        | MlirOp::VectorLoad { result, vec_ty, .. }
        | MlirOp::VectorFma { result, vec_ty, .. } => vec![(result, vec_ty.clone())],
        MlirOp::VectorReduction {
            result, elem_ty, ..
        } => vec![(result, elem_ty.clone())],
        MlirOp::IndexCast { result, to_ty, .. } => vec![(result, to_ty.clone())],
        MlirOp::MemRefAlloca {
            result, elem_ty, ..
        } => vec![(result, MlirType::MemRef0D(Box::new(elem_ty.clone())))],
        MlirOp::MemRefAlloc {
            result, elem_ty, ..
        } => vec![(result, MlirType::MemRefDyn(Box::new(elem_ty.clone())))],
        MlirOp::MemRefLoad {
            result, elem_ty, ..
        } => vec![(result, elem_ty.clone())],
        MlirOp::ScfFor { results, .. } => results.iter().map(|(v, t)| (v, t.clone())).collect(),
        MlirOp::FuncCall { result, .. }
        | MlirOp::AvocetTaskScope { result, .. }
        | MlirOp::AvocetGeneric { result, .. } => {
            result.iter().map(|(v, t)| (v, t.clone())).collect()
        }
        MlirOp::AvocetDropReuse { result, .. } => vec![(result, MlirType::AvocetReuseToken)],
        MlirOp::AvocetAllocAt {
            result, result_ty, ..
        }
        | MlirOp::AvocetParMap {
            result, result_ty, ..
        }
        | MlirOp::AvocetParReduce {
            result, result_ty, ..
        } => vec![(result, result_ty.clone())],
        MlirOp::AvocetTaskSpawn { result, .. } => vec![(result, MlirType::AvocetTaskHandle)],
        MlirOp::AvocetDup { .. }
        | MlirOp::AvocetDrop { .. }
        | MlirOp::AvocetPromoteAtomic { .. }
        | MlirOp::AvocetAssume { .. }
        | MlirOp::AvocetAssert { .. }
        | MlirOp::AvocetBoundsCheck { .. }
        | MlirOp::MemRefStore { .. }
        | MlirOp::MemRefDealloc { .. }
        | MlirOp::VectorStore { .. }
        | MlirOp::ScfIf { .. } => Vec::new(),
    }
}

fn op_operands(op: &MlirOp) -> Vec<(&MlirValue, MlirType)> {
    match op {
        MlirOp::ConstInt { .. }
        | MlirOp::ConstFloat { .. }
        | MlirOp::ConstBool { .. }
        | MlirOp::ConstIndex { .. }
        | MlirOp::MemRefAlloca { .. }
        | MlirOp::VectorVscale { .. } => Vec::new(),
        MlirOp::TensorDim {
            tensor,
            dim_idx,
            tensor_ty,
            ..
        } => vec![(tensor, tensor_ty.clone()), (dim_idx, MlirType::Index)],
        MlirOp::TensorEmpty { size, .. } => vec![(size, MlirType::Index)],
        MlirOp::LinalgGeneric { ins, outs, .. } => {
            let mut ops = Vec::with_capacity(ins.len() + outs.len());
            for (v, t) in ins {
                ops.push((v, t.clone()));
            }
            for (v, t) in outs {
                ops.push((v, t.clone()));
            }
            ops
        }
        MlirOp::AffineFor {
            lower,
            upper,
            iter_args,
            ..
        } => {
            let mut ops = vec![(lower, MlirType::Index), (upper, MlirType::Index)];
            for (_, init_v, ty) in iter_args {
                ops.push((init_v, ty.clone()));
            }
            ops
        }
        MlirOp::VectorBroadcast {
            scalar, scalar_ty, ..
        } => vec![(scalar, scalar_ty.clone())],
        MlirOp::VectorLoad {
            memref,
            indices,
            memref_ty,
            ..
        } => {
            let mut ops = vec![(memref, memref_ty.clone())];
            for idx in indices {
                ops.push((idx, MlirType::Index));
            }
            ops
        }
        MlirOp::VectorStore {
            value,
            memref,
            indices,
            memref_ty,
            vec_ty,
        } => {
            let mut ops = vec![(value, vec_ty.clone()), (memref, memref_ty.clone())];
            for idx in indices {
                ops.push((idx, MlirType::Index));
            }
            ops
        }
        MlirOp::VectorFma {
            lhs,
            rhs,
            acc,
            vec_ty,
            ..
        } => vec![
            (lhs, vec_ty.clone()),
            (rhs, vec_ty.clone()),
            (acc, vec_ty.clone()),
        ],
        MlirOp::VectorReduction { vector, vec_ty, .. } => vec![(vector, vec_ty.clone())],
        MlirOp::IndexCast { value, from_ty, .. } => vec![(value, from_ty.clone())],
        MlirOp::MemRefAlloc { size, .. } => vec![(size, MlirType::Index)],
        MlirOp::MemRefDim {
            memref,
            dim_idx,
            memref_ty,
            ..
        } => vec![(memref, memref_ty.clone()), (dim_idx, MlirType::Index)],
        MlirOp::MemRefLoad {
            memref,
            indices,
            memref_ty,
            ..
        } => {
            let mut ops = vec![(memref, memref_ty.clone())];
            for idx in indices {
                ops.push((idx, MlirType::Index));
            }
            ops
        }
        MlirOp::MemRefStore {
            value,
            memref,
            indices,
            memref_ty,
            elem_ty,
        } => {
            let mut ops = vec![(value, elem_ty.clone()), (memref, memref_ty.clone())];
            for idx in indices {
                ops.push((idx, MlirType::Index));
            }
            ops
        }
        MlirOp::MemRefDealloc { memref, memref_ty } => vec![(memref, memref_ty.clone())],
        MlirOp::ScfIf { cond, .. } => vec![(cond, MlirType::I1)],
        MlirOp::ScfFor {
            lower,
            upper,
            step,
            iter_args,
            ..
        } => {
            let mut ops = vec![
                (lower, MlirType::Index),
                (upper, MlirType::Index),
                (step, MlirType::Index),
            ];
            for (_, init_v, ty) in iter_args {
                ops.push((init_v, ty.clone()));
            }
            ops
        }
        MlirOp::ArithIntBin { lhs, rhs, ty, .. }
        | MlirOp::ArithFloatBin { lhs, rhs, ty, .. }
        | MlirOp::CmpI { lhs, rhs, ty, .. }
        | MlirOp::CmpF { lhs, rhs, ty, .. } => vec![(lhs, ty.clone()), (rhs, ty.clone())],
        MlirOp::FuncCall { args, .. }
        | MlirOp::AvocetTaskScope { args, .. }
        | MlirOp::AvocetTaskSpawn { args, .. } => {
            args.iter().map(|(v, t)| (v, t.clone())).collect()
        }
        MlirOp::AvocetDup { value, ty, .. }
        | MlirOp::AvocetDrop { value, ty, .. }
        | MlirOp::AvocetPromoteAtomic { value, ty, .. } => vec![(value, ty.clone())],
        MlirOp::AvocetDropReuse {
            value, value_ty, ..
        } => vec![(value, value_ty.clone())],
        MlirOp::AvocetAllocAt { token, fields, .. } => {
            let mut ops = Vec::new();
            if let Some(tok) = token {
                ops.push((tok, MlirType::AvocetReuseToken));
            }
            for (_, v, t) in fields {
                ops.push((v, t.clone()));
            }
            ops
        }
        MlirOp::AvocetAssume { cond, .. } | MlirOp::AvocetAssert { cond, .. } => {
            vec![(cond, MlirType::I1)]
        }
        MlirOp::AvocetBoundsCheck {
            base,
            base_ty,
            index,
            index_ty,
            ..
        } => vec![(base, base_ty.clone()), (index, index_ty.clone())],
        MlirOp::AvocetParMap { inputs, .. } => inputs.iter().map(|(v, t)| (v, t.clone())).collect(),
        MlirOp::AvocetParReduce { input, init, .. } => {
            vec![(&input.0, input.1.clone()), (&init.0, init.1.clone())]
        }
        MlirOp::AvocetGeneric { operands, .. } => {
            operands.iter().map(|(v, t)| (v, t.clone())).collect()
        }
    }
}

/// Locates an upstream `mlir-opt` binary (`MLIR_OPT` env var or `PATH` candidates).
pub fn find_mlir_opt() -> Option<String> {
    if let Ok(explicit) = std::env::var("MLIR_OPT")
        && !explicit.trim().is_empty()
    {
        return Some(explicit);
    }
    let candidates = [
        "mlir-opt",
        "mlir-opt-20",
        "mlir-opt-19",
        "mlir-opt-18",
        "mlir-opt-17",
    ];
    for bin in candidates {
        if Command::new(bin)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
        {
            return Some(bin.to_string());
        }
    }
    None
}

/// Feeds `generic_mlir` to `mlir-opt --allow-unregistered-dialect` if installed on the host.
pub fn verify_with_mlir_opt(generic_mlir: &str) -> Result<MlirOptStatus, String> {
    let Some(tool) = find_mlir_opt() else {
        return Ok(MlirOptStatus::NotInstalled);
    };
    let mut child = Command::new(&tool)
        .arg("--allow-unregistered-dialect")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn {tool}: {e}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(generic_mlir.as_bytes())
            .map_err(|e| format!("failed to write MLIR to {tool} stdin: {e}"))?;
    }

    let output = child
        .wait_with_output()
        .map_err(|e| format!("failed waiting on {tool}: {e}"))?;

    if output.status.success() {
        let roundtrip_mlir = String::from_utf8_lossy(&output.stdout).into_owned();
        Ok(MlirOptStatus::Passed {
            tool,
            roundtrip_mlir,
        })
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(format!(
            "{tool} --allow-unregistered-dialect verification failed:\n{stderr}"
        ))
    }
}
