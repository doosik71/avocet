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

    // 4. First pass: record every SSA definition `(def_block, def_op_idx, MlirType)` and check
    //    single-definition SSA property.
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
            if let Some((res, ty)) = op_result(op)
                && defs
                    .insert(res.0.clone(), (bb_idx, Some(op_idx), ty.clone()))
                    .is_some()
            {
                return Err(format!(
                    "MLIR verify error in '@{}': SSA value '{}' defined multiple times",
                    func.name, res
                ));
            }
        }
    }

    // 5. Second pass: verify dominance and exact operand types for every op and terminator.
    let check_use = |use_bb: usize,
                     use_op_idx: Option<usize>,
                     val: &MlirValue,
                     expected_ty: &MlirType|
     -> Result<(), String> {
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

    for (bb_idx, bb) in func.blocks.iter().enumerate() {
        for (op_idx, op) in bb.ops.iter().enumerate() {
            for (operand, expected_ty) in op_operands(op) {
                check_use(bb_idx, Some(op_idx), operand, expected_ty)?;
            }
        }
        match &bb.terminator {
            MlirTerminator::Br { .. } => {}
            MlirTerminator::CondBr { cond, .. } => {
                check_use(bb_idx, None, cond, &MlirType::I1)?;
            }
            MlirTerminator::Return { value } => match (&func.return_ty, value) {
                (Some(expected_ret), Some((v, vty))) => {
                    if vty != expected_ret {
                        return Err(format!(
                            "MLIR verify error in '@{}': return type mismatch (expected '{expected_ret}', found '{vty}')",
                            func.name
                        ));
                    }
                    check_use(bb_idx, None, v, expected_ret)?;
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

fn op_result(op: &MlirOp) -> Option<(&MlirValue, &MlirType)> {
    match op {
        MlirOp::ConstInt { result, ty, .. }
        | MlirOp::ConstFloat { result, ty, .. }
        | MlirOp::ArithIntBin { result, ty, .. }
        | MlirOp::ArithFloatBin { result, ty, .. } => Some((result, ty)),
        MlirOp::ConstBool { result, .. }
        | MlirOp::CmpI { result, .. }
        | MlirOp::CmpF { result, .. } => Some((result, &MlirType::I1)),
        MlirOp::FuncCall { result, .. }
        | MlirOp::AvocetTaskScope { result, .. }
        | MlirOp::AvocetGeneric { result, .. } => result.as_ref().map(|(v, t)| (v, t)),
        MlirOp::AvocetDropReuse { result, .. } => Some((result, &MlirType::AvocetReuseToken)),
        MlirOp::AvocetAllocAt {
            result, result_ty, ..
        }
        | MlirOp::AvocetParMap {
            result, result_ty, ..
        }
        | MlirOp::AvocetParReduce {
            result, result_ty, ..
        } => Some((result, result_ty)),
        MlirOp::AvocetTaskSpawn { result, .. } => Some((result, &MlirType::AvocetTaskHandle)),
        MlirOp::AvocetDup { .. }
        | MlirOp::AvocetDrop { .. }
        | MlirOp::AvocetPromoteAtomic { .. }
        | MlirOp::AvocetAssume { .. }
        | MlirOp::AvocetAssert { .. } => None,
    }
}

fn op_operands(op: &MlirOp) -> Vec<(&MlirValue, &MlirType)> {
    match op {
        MlirOp::ConstInt { .. } | MlirOp::ConstFloat { .. } | MlirOp::ConstBool { .. } => {
            Vec::new()
        }
        MlirOp::ArithIntBin { lhs, rhs, ty, .. }
        | MlirOp::ArithFloatBin { lhs, rhs, ty, .. }
        | MlirOp::CmpI { lhs, rhs, ty, .. }
        | MlirOp::CmpF { lhs, rhs, ty, .. } => vec![(lhs, ty), (rhs, ty)],
        MlirOp::FuncCall { args, .. }
        | MlirOp::AvocetTaskScope { args, .. }
        | MlirOp::AvocetTaskSpawn { args, .. } => args.iter().map(|(v, t)| (v, t)).collect(),
        MlirOp::AvocetDup { value, ty, .. }
        | MlirOp::AvocetDrop { value, ty, .. }
        | MlirOp::AvocetPromoteAtomic { value, ty, .. } => vec![(value, ty)],
        MlirOp::AvocetDropReuse {
            value, value_ty, ..
        } => vec![(value, value_ty)],
        MlirOp::AvocetAllocAt { token, fields, .. } => {
            let mut ops = Vec::new();
            if let Some(tok) = token {
                ops.push((tok, &MlirType::AvocetReuseToken));
            }
            for (_, v, t) in fields {
                ops.push((v, t));
            }
            ops
        }
        MlirOp::AvocetAssume { cond, .. } | MlirOp::AvocetAssert { cond, .. } => {
            vec![(cond, &MlirType::I1)]
        }
        MlirOp::AvocetParMap { inputs, .. } => inputs.iter().map(|(v, t)| (v, t)).collect(),
        MlirOp::AvocetParReduce { input, init, .. } => {
            vec![(&input.0, &input.1), (&init.0, &init.1)]
        }
        MlirOp::AvocetGeneric { operands, .. } => operands.iter().map(|(v, t)| (v, t)).collect(),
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
