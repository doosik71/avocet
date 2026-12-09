//! Escape Analysis & Stack Promotion MIR pass (Week 20, RFC-0001 §4.3).
//!
//! Identifies local struct allocations (`StructInit`) and small fixed-size arrays (`ListInit`
//! with `len <= MAX_STACK_LIST_ELEMS`) that never escape their enclosing function frame, promotes
//! them directly to the stack (`StackStructInit` / `StackListInit`), and removes **100% of their
//! heap headers and RC (`dup`/`drop`) operations**.

use std::collections::{HashMap, HashSet};

use avocet_hir::Ty;

use crate::cfg::{MirCfgBody, MirInst, MirOperand, MirPlace, MirRvalue, ParamOwnership};
use crate::mir::MirProgram;
use crate::perceus::needs_rc;

/// Default maximum number of elements in a literal `[e0, ..., ek]` eligible for stack promotion.
pub const MAX_STACK_LIST_ELEMS: usize = 16;

/// Release-tuned maximum stack-promoted list length (64 × 8 bytes = 512 bytes) for scratch arrays.
pub const RELEASE_MAX_STACK_LIST_ELEMS: usize = 64;

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
enum VarKey {
    Local(usize),
    Temp(usize),
}

/// Runs Escape Analysis & Stack Promotion across every function, impl method, and inline test
/// using the default stack-list threshold (`MAX_STACK_LIST_ELEMS`).
pub fn run_escape_analysis_pass(program: &mut MirProgram) {
    run_escape_analysis_pass_with_limit(program, MAX_STACK_LIST_ELEMS);
}

/// Runs Escape Analysis & Stack Promotion with a configurable stack-list element limit.
pub fn run_escape_analysis_pass_with_limit(program: &mut MirProgram, max_stack_list_elems: usize) {
    let mut callee_ownership: HashMap<String, Vec<ParamOwnership>> = HashMap::new();
    for f in &program.functions {
        callee_ownership.insert(
            f.cfg.name.clone(),
            f.cfg.params.iter().map(|p| p.ownership).collect(),
        );
    }
    for imp in &program.impls {
        for m in &imp.methods {
            let modes: Vec<ParamOwnership> = m.cfg.params.iter().map(|p| p.ownership).collect();
            callee_ownership.insert(m.cfg.name.clone(), modes.clone());
            callee_ownership
                .entry(format!(".{}", m.sig.name))
                .or_insert(modes);
        }
    }

    for f in &mut program.functions {
        promote_non_escaping_in_body(&mut f.cfg, &callee_ownership, max_stack_list_elems);
    }
    for imp in &mut program.impls {
        for m in &mut imp.methods {
            promote_non_escaping_in_body(&mut m.cfg, &callee_ownership, max_stack_list_elems);
        }
    }
    for t in &mut program.tests {
        promote_non_escaping_in_body(&mut t.cfg, &callee_ownership, max_stack_list_elems);
    }
}

fn promote_non_escaping_in_body(
    body: &mut MirCfgBody,
    callee_ownership: &HashMap<String, Vec<ParamOwnership>>,
    max_stack_list_elems: usize,
) {
    // 1. Collect variable types and mark parameters as non-promotable (caller-owned/borrowed).
    let mut var_types: HashMap<VarKey, Ty> = HashMap::new();
    let mut non_promotable: HashSet<VarKey> = HashSet::new();

    for p in &body.params {
        let k = VarKey::Local(p.local.0);
        var_types.insert(k, p.ty.clone());
        non_promotable.insert(k);
    }
    for l in &body.locals {
        let k = VarKey::Local(l.id.0);
        var_types.entry(k).or_insert_with(|| l.ty.clone());
        if l.is_param {
            non_promotable.insert(k);
        }
    }
    for t in &body.temps {
        var_types.insert(VarKey::Temp(t.id.0), t.ty.clone());
    }

    // 2. Scan all assignments to discover:
    //    - candidate stack-eligible allocation roots (`StructInit` or small `ListInit`)
    //    - copy/move links (`lhs = rhs`) between local/temp variables
    //    - variables defined by non-promotable sources (calls, AllocAt, large lists, maps, etc.)
    let mut alloc_roots: HashSet<VarKey> = HashSet::new();
    let mut copy_edges: Vec<(VarKey, VarKey)> = Vec::new();
    // `(dst, src)`: `dst` may hold a pointer into `src` without being a copy of it: the result
    // of `a ?? b`, or a heap field read out of `src`. When `dst` escapes, so does `src`.
    let mut alias_edges: Vec<(VarKey, VarKey)> = Vec::new();
    let mut alloc_children: HashMap<VarKey, Vec<MirOperand>> = HashMap::new();

    for bb in &body.blocks {
        for inst in &bb.insts {
            if let MirInst::Assign { place, rvalue, .. } = inst {
                let Some(dst_key) = exact_key(place) else {
                    continue;
                };
                match rvalue {
                    MirRvalue::StructInit { fields, .. } => {
                        alloc_roots.insert(dst_key);
                        let ops: Vec<MirOperand> =
                            fields.iter().map(|(_, op)| op.clone()).collect();
                        alloc_children.entry(dst_key).or_default().extend(ops);
                    }
                    MirRvalue::ListInit(elems) if elems.len() <= max_stack_list_elems => {
                        alloc_roots.insert(dst_key);
                        alloc_children
                            .entry(dst_key)
                            .or_default()
                            .extend(elems.iter().cloned());
                    }
                    MirRvalue::Use(MirOperand::Place(rhs_place)) => {
                        if let Some(src_key) = exact_key(rhs_place) {
                            copy_edges.push((dst_key, src_key));
                        } else {
                            // Loaded from field/index/ReturnSlot -> not a fresh local allocation
                            non_promotable.insert(dst_key);
                            if let Some(src_key) = root_key(rhs_place)
                                && var_types.get(&dst_key).is_some_and(needs_rc)
                            {
                                alias_edges.push((dst_key, src_key));
                            }
                        }
                    }
                    MirRvalue::Binary {
                        op: avocet_parser::BinaryOp::Coalesce,
                        left,
                        right,
                    } => {
                        non_promotable.insert(dst_key);
                        for op in [left, right] {
                            if let MirOperand::Place(p) = op
                                && let Some(src_key) = root_key(p)
                            {
                                alias_edges.push((dst_key, src_key));
                            }
                        }
                    }
                    _ => {
                        non_promotable.insert(dst_key);
                    }
                }
            }
        }
    }

    if alloc_roots.is_empty() {
        return;
    }

    // 3. Direct escape seeds: mark variables that escape the function frame or require heap RC.
    let mut escaped: HashSet<VarKey> = non_promotable.clone();
    // Values that really leave the frame or are mutated, as opposed to merely not being fresh
    // allocations; through `alias_edges` they take what they point into along.
    let mut leaving: HashSet<VarKey> = HashSet::new();
    for bb in &body.blocks {
        for inst in &bb.insts {
            match inst {
                MirInst::Assign { place, rvalue, .. } => {
                    // Returned values and values stored into a field or element.
                    if matches!(
                        place,
                        MirPlace::ReturnSlot | MirPlace::Field { .. } | MirPlace::Index { .. }
                    ) {
                        mark_rvalue_vars(rvalue, &mut leaving);
                    }
                    check_rvalue_escapes(rvalue, callee_ownership, &mut leaving);
                    mark_mutated_receiver(rvalue, body, &mut leaving);
                }
                MirInst::Eval { rvalue, .. } => {
                    check_rvalue_escapes(rvalue, callee_ownership, &mut leaving);
                    mark_mutated_receiver(rvalue, body, &mut leaving);
                }
                _ => {}
            }
        }
    }
    let mut grew = true;
    while grew {
        grew = false;
        for &(dst, src) in &copy_edges {
            if leaving.contains(&dst) && leaving.insert(src) {
                grew = true;
            }
            if leaving.contains(&src) && leaving.insert(dst) {
                grew = true;
            }
        }
        for &(dst, src) in &alias_edges {
            if leaving.contains(&dst) && leaving.insert(src) {
                grew = true;
            }
        }
    }
    escaped.extend(
        alias_edges
            .iter()
            .map(|&(_, src)| src)
            .filter(|k| leaving.contains(k)),
    );

    for bb in &body.blocks {
        for inst in &bb.insts {
            match inst {
                MirInst::Assign { place, rvalue, .. } => {
                    // Return slot assignment -> escapes!
                    if matches!(place, MirPlace::ReturnSlot) {
                        mark_rvalue_vars(rvalue, &mut escaped);
                        continue;
                    }
                    // Storing into a field/index of an already-escaped base (e.g. `self.f = v`)
                    if matches!(place, MirPlace::Field { .. } | MirPlace::Index { .. })
                        && let Some(base_k) = root_key(place)
                        && escaped.contains(&base_k)
                    {
                        mark_rvalue_vars(rvalue, &mut escaped);
                    }
                    // Check rvalue escapes (calls, owning constructors, FBIP drop_reuse, maps/tuples)
                    check_rvalue_escapes(rvalue, callee_ownership, &mut escaped);
                    mark_mutated_receiver(rvalue, body, &mut escaped);
                }
                MirInst::Eval { rvalue, .. } => {
                    check_rvalue_escapes(rvalue, callee_ownership, &mut escaped);
                    mark_mutated_receiver(rvalue, body, &mut escaped);
                }
                // Objects crossing a `task.scope` / `s.spawn` thread boundary MUST stay on the
                // heap with their 8-byte Perceus `ObjHeader` so `00 -> 01` atomic RC promotion
                // is sound. Likewise, FFI-pinned buffers need a real header for `flags.pinned`
                // and are observed by foreign code (RFC-0004 rule 1).
                MirInst::PromoteAtomic { place, .. } | MirInst::FfiPin { place, .. } => {
                    if let Some(k) = root_key(place) {
                        escaped.insert(k);
                    }
                }
                _ => {}
            }
        }
    }

    // 4. Fixed-point propagation:
    //    (a) Copy/alias edges (`a = b`): if either escapes, both escape.
    //    (b) Stored into an escaped/non-promotable aggregate (`StructInit`/`ListInit`): stored value escapes.
    //    (c) Child heap-ownership safety: a stack-promoted allocation can only drop its RC header
    //        safely when every stored field/element is either scalar, constant/none, or itself
    //        stack-promoted (guarantees 0 leaked heap children!).
    let mut changed = true;
    while changed {
        changed = false;

        // (a) Undirected copy propagation
        for &(dst, src) in &copy_edges {
            if escaped.contains(&dst) && escaped.insert(src) {
                changed = true;
            }
            if escaped.contains(&src) && escaped.insert(dst) {
                changed = true;
            }
        }

        // (b) Storing into an escaped struct/list/field causes stored operands to escape
        for bb in &body.blocks {
            for inst in &bb.insts {
                if let MirInst::Assign { place, rvalue, .. } = inst {
                    let dst_escaped = match place {
                        MirPlace::ReturnSlot => true,
                        other => root_key(other).is_some_and(|k| escaped.contains(&k)),
                    };
                    if dst_escaped {
                        match rvalue {
                            MirRvalue::StructInit { fields, .. } => {
                                for (_, op) in fields {
                                    if mark_operand_var(op, &mut escaped) {
                                        changed = true;
                                    }
                                }
                            }
                            MirRvalue::ListInit(ops)
                            | MirRvalue::TupleInit(ops)
                            | MirRvalue::StackListInit(ops) => {
                                for op in ops {
                                    if mark_operand_var(op, &mut escaped) {
                                        changed = true;
                                    }
                                }
                            }
                            MirRvalue::MapInit(entries) => {
                                for (k, v) in entries {
                                    if mark_operand_var(k, &mut escaped) {
                                        changed = true;
                                    }
                                    if mark_operand_var(v, &mut escaped) {
                                        changed = true;
                                    }
                                }
                            }
                            MirRvalue::Use(op)
                            | MirRvalue::UnwrapTry(op)
                            | MirRvalue::PropagateTry(op)
                                if matches!(
                                    place,
                                    MirPlace::Field { .. } | MirPlace::Index { .. }
                                ) && mark_operand_var(op, &mut escaped) =>
                            {
                                changed = true;
                            }
                            _ => {}
                        }
                    }
                }
            }
        }

        // (c) Child heap-ownership safety for candidate stack allocations
        for (&root_k, children) in &alloc_children {
            if escaped.contains(&root_k) {
                continue;
            }
            let all_children_safe = children
                .iter()
                .all(|op| operand_is_stack_safe(op, &var_types, &escaped));
            if !all_children_safe && escaped.insert(root_k) {
                changed = true;
            }
        }
    }

    // 5. Collect the final set of stack-promoted variables (reachable from surviving alloc_roots
    //    via copy edges and NOT in `escaped`).
    let mut promoted: HashSet<VarKey> = alloc_roots
        .into_iter()
        .filter(|k| !escaped.contains(k))
        .collect();

    let mut grow = true;
    while grow {
        grow = false;
        for &(dst, src) in &copy_edges {
            if promoted.contains(&src) && !escaped.contains(&dst) && promoted.insert(dst) {
                grow = true;
            }
            if promoted.contains(&dst) && !escaped.contains(&src) && promoted.insert(src) {
                grow = true;
            }
        }
    }

    if promoted.is_empty() {
        return;
    }

    // 6. Mark `stack_promoted = true` on locals/temps, rewrite allocations to `Stack*Init`,
    //    and strip 100% of `dup`/`drop` instructions for promoted variables!
    for l in &mut body.locals {
        if promoted.contains(&VarKey::Local(l.id.0)) {
            l.stack_promoted = true;
        }
    }
    for t in &mut body.temps {
        if promoted.contains(&VarKey::Temp(t.id.0)) {
            t.stack_promoted = true;
        }
    }

    for bb in &mut body.blocks {
        let mut new_insts = Vec::with_capacity(bb.insts.len());
        for inst in std::mem::take(&mut bb.insts) {
            match inst {
                MirInst::Dup { ref place, .. } | MirInst::Drop { ref place, .. } => {
                    if root_key(place).is_some_and(|k| promoted.contains(&k)) {
                        // Stack-promoted: 0 heap header, 0 RC operations!
                        continue;
                    }
                    new_insts.push(inst);
                }
                MirInst::Assign {
                    place,
                    rvalue,
                    span,
                } => {
                    let is_promoted_dst = exact_key(&place).is_some_and(|k| promoted.contains(&k));
                    let new_rvalue = if is_promoted_dst {
                        match rvalue {
                            MirRvalue::StructInit {
                                struct_id,
                                type_name,
                                fields,
                            } => MirRvalue::StackStructInit {
                                struct_id,
                                type_name,
                                fields,
                            },
                            MirRvalue::ListInit(elems) => MirRvalue::StackListInit(elems),
                            other => other,
                        }
                    } else {
                        rvalue
                    };
                    new_insts.push(MirInst::Assign {
                        place,
                        rvalue: new_rvalue,
                        span,
                    });
                }
                other => new_insts.push(other),
            }
        }
        bb.insts = new_insts;
    }
}

/// A builtin list method that changes the list in place (`xs.push(v)`) reaches CFG MIR as a
/// dynamic callee spelling its receiver (`"xs.push"`), not as an argument. Growing the list
/// reallocates its element buffer, which a fixed-size stack object cannot provide, so the
/// receiver stays on the heap. Same-named locals in different scopes are all kept on the
/// heap, which only forgoes a promotion.
fn mark_mutated_receiver(rvalue: &MirRvalue, body: &MirCfgBody, escaped: &mut HashSet<VarKey>) {
    const MUTATING: [&str; 5] = ["push", "insert", "remove", "clear", "set"];
    let MirRvalue::Call { callee, .. } = rvalue else {
        return;
    };
    let Some((root, method)) = callee.split_once('.') else {
        return;
    };
    if root.is_empty() || !MUTATING.contains(&method) {
        return;
    }
    for l in body.locals.iter().filter(|l| l.name == root) {
        escaped.insert(VarKey::Local(l.id.0));
    }
    for t in &body.temps {
        if MirPlace::Temp(t.id).to_string() == root {
            escaped.insert(VarKey::Temp(t.id.0));
        }
    }
}

fn check_rvalue_escapes(
    rvalue: &MirRvalue,
    callee_ownership: &HashMap<String, Vec<ParamOwnership>>,
    escaped: &mut HashSet<VarKey>,
) {
    match rvalue {
        MirRvalue::DropReuse { place, .. } => {
            if let Some(k) = root_key(place) {
                escaped.insert(k);
            }
        }
        MirRvalue::AllocAt { fields, .. } => {
            for (_, op) in fields {
                mark_operand_var(op, escaped);
            }
        }
        MirRvalue::TupleInit(ops) => {
            for op in ops {
                mark_operand_var(op, escaped);
            }
        }
        MirRvalue::MapInit(entries) => {
            for (k, v) in entries {
                mark_operand_var(k, escaped);
                mark_operand_var(v, escaped);
            }
        }
        MirRvalue::Call { callee, args } => {
            let is_owning_ctor = matches!(callee.as_str(), "Ok" | "Err" | "Some");
            let modes = callee_ownership.get(callee);
            for (i, a) in args.iter().enumerate() {
                // Only passing directly to a known `Borrowed` (non-mut) parameter is non-escaping!
                let is_known_borrowed = !is_owning_ctor
                    && !a.pass_by_mut
                    && modes.and_then(|m| m.get(i).copied()) == Some(ParamOwnership::Borrowed);
                if !is_known_borrowed {
                    mark_operand_var(&a.operand, escaped);
                }
            }
        }
        _ => {}
    }
}

fn operand_is_stack_safe(
    op: &MirOperand,
    var_types: &HashMap<VarKey, Ty>,
    escaped: &HashSet<VarKey>,
) -> bool {
    match op {
        MirOperand::ConstInt(_)
        | MirOperand::ConstFloat(_)
        | MirOperand::ConstBool(_)
        | MirOperand::ConstNone
        | MirOperand::ConstUnit
        | MirOperand::ConstRef(_)
        | MirOperand::FnRef { .. }
        | MirOperand::EnumVariant { .. } => true,
        // String literals are static constants in Avocet (`StaticConst`), safe to reference without heap drop.
        MirOperand::ConstStr(_) => true,
        MirOperand::Place(place) => match exact_key(place) {
            Some(k) => match var_types.get(&k) {
                Some(ty) if !needs_rc(ty) => true,
                Some(_) => !escaped.contains(&k),
                None => false,
            },
            // Field/index read: safe only if the root variable is not RC-managed or is stack-promoted
            None => root_key(place).is_some_and(|k| {
                var_types.get(&k).is_some_and(|ty| !needs_rc(ty)) || !escaped.contains(&k)
            }),
        },
    }
}

fn exact_key(place: &MirPlace) -> Option<VarKey> {
    match place {
        MirPlace::Local { id, .. } => Some(VarKey::Local(id.0)),
        MirPlace::Temp(t) => Some(VarKey::Temp(t.0)),
        _ => None,
    }
}

fn root_key(place: &MirPlace) -> Option<VarKey> {
    match place {
        MirPlace::Local { id, .. } => Some(VarKey::Local(id.0)),
        MirPlace::Temp(t) => Some(VarKey::Temp(t.0)),
        MirPlace::Field { base, .. } | MirPlace::Index { base, .. } => root_key(base),
        MirPlace::ReturnSlot => None,
    }
}

fn mark_operand_var(op: &MirOperand, set: &mut HashSet<VarKey>) -> bool {
    if let MirOperand::Place(p) = op
        && let Some(k) = root_key(p)
    {
        return set.insert(k);
    }
    false
}

fn mark_rvalue_vars(rvalue: &MirRvalue, set: &mut HashSet<VarKey>) {
    match rvalue {
        MirRvalue::Use(op)
        | MirRvalue::Unary { operand: op, .. }
        | MirRvalue::UnwrapTry(op)
        | MirRvalue::PropagateTry(op)
        | MirRvalue::IterNext(op)
        | MirRvalue::VariantTag(op)
        | MirRvalue::VariantField { operand: op, .. } => {
            mark_operand_var(op, set);
        }
        MirRvalue::Binary { left, right, .. } => {
            mark_operand_var(left, set);
            mark_operand_var(right, set);
        }
        MirRvalue::StructInit { fields, .. }
        | MirRvalue::StackStructInit { fields, .. }
        | MirRvalue::AllocAt { fields, .. } => {
            for (_, op) in fields {
                mark_operand_var(op, set);
            }
        }
        MirRvalue::ListInit(ops)
        | MirRvalue::StackListInit(ops)
        | MirRvalue::TupleInit(ops)
        | MirRvalue::StringInterp { parts: ops, .. } => {
            for op in ops {
                mark_operand_var(op, set);
            }
        }
        MirRvalue::MapInit(entries) => {
            for (k, v) in entries {
                mark_operand_var(k, set);
                mark_operand_var(v, set);
            }
        }
        MirRvalue::Call { args, .. } => {
            for a in args {
                mark_operand_var(&a.operand, set);
            }
        }
        MirRvalue::DropReuse { place, .. } => {
            if let Some(k) = root_key(place) {
                set.insert(k);
            }
        }
        MirRvalue::Lambda { .. } | MirRvalue::OldSnapshot(_) | MirRvalue::AsyncSpawn(_) => {}
    }
}
