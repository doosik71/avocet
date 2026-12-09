//! Perceus Exact Liveness & Borrowing Inference MIR pass (Week 18, RFC-0001 §2.1–2.2).
//!
//! Operates directly on the CFG MIR (`MirCfgBody`) produced in Week 15:
//! 1. **Borrowing Inference**: All read-only RC-managed parameters default to
//!    [`ParamOwnership::Borrowed`], eliminating RC traffic across read-only function calls.
//! 2. **Exact Liveness**: Backward fixed-point liveness analysis over CFG basic blocks tracks
//!    every RC-managed local and temporary.
//! 3. **Minimal RC Insertion**:
//!    - Moves owned values into owning sinks (`return`, `let`, struct/list/tuple/map init,
//!      `Ok`/`Err`/`Some`) with **0 RC ops** when dead afterwards.
//!    - Inserts `dup(...)` ONLY when a `Borrowed`/`MutRef` parameter, RC struct field, or
//!      still-live owned local escapes into an owning sink.
//!    - Inserts `drop(...)` **immediately after the exact last use** of every owned RC local
//!      or temporary — and at the entry of dead branches of `if`/`match`/`?`.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use avocet_hir::{HirStruct, LocalId, Ty};

use crate::cfg::{
    BlockId, MirCfgBody, MirInst, MirOperand, MirPlace, MirRvalue, MirTerminator, ParamOwnership,
};
use crate::mir::MirProgram;

/// Returns `true` if values of type `ty` are heap-managed under Perceus RC.
///
/// Stack scalars (`i8..i64`, `u8..u64`, `f32`, `f64`, `bool`, `()`, `!`) never require RC.
pub fn needs_rc(ty: &Ty) -> bool {
    match ty {
        Ty::I8
        | Ty::I16
        | Ty::I32
        | Ty::I64
        | Ty::U8
        | Ty::U16
        | Ty::U32
        | Ty::U64
        | Ty::F32
        | Ty::F64
        | Ty::Bool
        | Ty::Unit
        | Ty::Error => false,
        // Generational arena handle `std.arena.Id<T>` packs `(index: u32, generation: u32)`
        // into a 64-bit scalar register with zero heap allocation and zero RC overhead (RFC-0001 §5.1).
        Ty::Named { name, .. } if name == "std.arena.Id" => false,
        // Week 50 `std.time.Duration` / `Instant` are signed / monotonic nanosecond counts.
        Ty::Named { name, .. } if name == "std.time.Duration" || name == "std.time.Instant" => {
            false
        }
        // RFC-0004 FFI handles are raw machine words, never Perceus-managed: `ffi.Ptr<T>` and
        // `ffi.View<T>` point at foreign-owned memory, `ffi.CStr` borrows a pinned `str`, and
        // `ffi.PinGuard<T>` holds its +1 RC inside the runtime until `release()`.
        Ty::Named { name, .. } if name.starts_with("ffi.") => false,
        // Opaque C handles (`c:sqlite3.h.sqlite3`) are only ever reached through `ffi.Ptr`.
        Ty::Named { name, .. } if avocet_ffi::is_foreign_module(name) => false,
        // RFC-0004 §3 Python handles: `py.Object` owns a CPython reference and `PyError` a boxed
        // exception record; both are released by the Python runtime glue, not by Perceus.
        Ty::Named { name, .. } if name == avocet_ffi::PY_OBJECT || name == avocet_ffi::PY_ERROR => {
            false
        }
        Ty::Str | Ty::List(_) | Ty::Map { .. } | Ty::Named { .. } | Ty::Fn { .. } => true,
        // `Some`/`Ok`/`Err` allocate a tagged box even around a plain scalar payload.
        Ty::Optional(inner) => needs_rc(inner) || is_plain_scalar(inner),
        Ty::Result { ok, err } => {
            needs_rc(ok) || needs_rc(err) || (is_plain_scalar(ok) && is_plain_scalar(err))
        }
        // Code generation allocates every non-empty tuple, even one of scalars.
        Ty::Tuple(elems) => !elems.is_empty(),
    }
}

/// Numbers, `bool` and `()`: payloads that a tagged box stores inline.
fn is_plain_scalar(ty: &Ty) -> bool {
    matches!(
        ty,
        Ty::I8
            | Ty::I16
            | Ty::I32
            | Ty::I64
            | Ty::U8
            | Ty::U16
            | Ty::U32
            | Ty::U64
            | Ty::F32
            | Ty::F64
            | Ty::Bool
            | Ty::Unit
    )
}

/// Ordered key identifying an RC-tracked local or compiler temporary inside a [`MirCfgBody`].
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum VarKey {
    Local(usize),
    Temp(usize),
}

#[derive(Clone, Debug)]
struct VarMeta {
    place: MirPlace,
    ty: Ty,
    is_owned_var: bool,
}

/// Runs Perceus Borrowing Inference and Exact Liveness RC insertion across every function,
/// impl method, and inline test in `program`.
pub fn run_perceus_pass(program: &mut MirProgram) {
    // Build struct field type lookup so field projections (`node.next`) know whether the
    // projected field itself is RC-managed!
    let mut struct_fields: HashMap<String, HashMap<String, Ty>> = HashMap::new();
    for s in &program.structs {
        let mut fmap = HashMap::new();
        for f in &s.fields {
            fmap.insert(f.name.clone(), f.ty.clone());
        }
        struct_fields.insert(s.name.clone(), fmap);
    }

    // Step 1: Collect callee parameter ownership table (all read-only params default to Borrowed).
    let mut callee_ownership: HashMap<String, Vec<ParamOwnership>> = HashMap::new();
    // An `ensures` clause reads the arguments after the body returns, so a function with one
    // keeps borrowing them: reusing an argument in place would hand the check the result.
    let may_promote = |contracts: &[avocet_hir::HirContract]| {
        contracts
            .iter()
            .all(|c| c.kind == avocet_parser::ContractKind::Requires)
    };
    for f in &mut program.functions {
        initialize_param_ownership(&mut f.cfg, may_promote(&f.contracts));
        callee_ownership.insert(
            f.cfg.name.clone(),
            f.cfg.params.iter().map(|p| p.ownership).collect(),
        );
    }
    for imp in &mut program.impls {
        for m in &mut imp.methods {
            initialize_param_ownership(&mut m.cfg, may_promote(&m.contracts));
            let modes: Vec<ParamOwnership> = m.cfg.params.iter().map(|p| p.ownership).collect();
            callee_ownership.insert(m.cfg.name.clone(), modes.clone());
            // Also index by `.method` shorthand emitted in `MirRvalue::Call`
            callee_ownership
                .entry(format!(".{}", m.sig.name))
                .or_insert(modes);
        }
    }

    // Step 2: Run Exact Liveness + Minimal Dup/Drop insertion on every CFG body.
    for f in &mut program.functions {
        transform_body(
            &mut f.cfg,
            &callee_ownership,
            &struct_fields,
            &program.structs,
        );
    }
    for imp in &mut program.impls {
        for m in &mut imp.methods {
            transform_body(
                &mut m.cfg,
                &callee_ownership,
                &struct_fields,
                &program.structs,
            );
        }
    }
    for t in &mut program.tests {
        transform_body(
            &mut t.cfg,
            &callee_ownership,
            &struct_fields,
            &program.structs,
        );
    }
}

fn initialize_param_ownership(body: &mut MirCfgBody, may_promote: bool) {
    for p in &mut body.params {
        p.ownership = if p.is_mut {
            ParamOwnership::MutRef
        } else {
            ParamOwnership::Borrowed
        };
    }

    // Week 19 FBIP Candidate Promotion (RFC-0001 §3.2):
    // Promote a read-only struct parameter `p: S` to `Owned` when the function reads
    // fields of `p` to construct a same-type `StructInit(S)` (functional update pattern
    // like `increment_head(node: Node) -> Node`) and never escapes the whole parameter `p`.
    for idx in 0..body.params.len() {
        if !may_promote || body.params[idx].ownership != ParamOwnership::Borrowed {
            continue;
        }
        let Ty::Named {
            name: ref struct_name,
            ..
        } = body.params[idx].ty
        else {
            continue;
        };
        let param_id = body.params[idx].local;
        if is_fbip_struct_update_param(body, param_id, struct_name) {
            body.params[idx].ownership = ParamOwnership::Owned;
        }
    }
}

fn is_fbip_struct_update_param(body: &MirCfgBody, param_id: LocalId, struct_name: &str) -> bool {
    let mut constructs_same_struct = false;
    let mut reads_param_field = false;
    let mut escapes_whole_param = false;

    for bb in &body.blocks {
        for inst in &bb.insts {
            if let MirInst::Assign { rvalue, .. } = inst {
                match rvalue {
                    MirRvalue::StructInit {
                        type_name, fields, ..
                    } => {
                        if type_name == struct_name {
                            constructs_same_struct = true;
                        }
                        for (_, op) in fields {
                            if operand_reads_field_of(op, param_id) {
                                reads_param_field = true;
                            }
                            if operand_is_whole_local(op, param_id) {
                                escapes_whole_param = true;
                            }
                        }
                    }
                    MirRvalue::Use(op) | MirRvalue::UnwrapTry(op) | MirRvalue::PropagateTry(op) => {
                        if operand_is_whole_local(op, param_id) {
                            escapes_whole_param = true;
                        }
                        if operand_reads_field_of(op, param_id) {
                            reads_param_field = true;
                        }
                    }
                    MirRvalue::Binary { left, right, .. } => {
                        if operand_reads_field_of(left, param_id)
                            || operand_reads_field_of(right, param_id)
                        {
                            reads_param_field = true;
                        }
                    }
                    MirRvalue::Unary { operand, .. } => {
                        if operand_reads_field_of(operand, param_id) {
                            reads_param_field = true;
                        }
                    }
                    MirRvalue::ListInit(ops) | MirRvalue::TupleInit(ops) => {
                        for op in ops {
                            if operand_is_whole_local(op, param_id) {
                                escapes_whole_param = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    constructs_same_struct && reads_param_field && !escapes_whole_param
}

fn operand_is_whole_local(op: &MirOperand, id: LocalId) -> bool {
    matches!(op, MirOperand::Place(MirPlace::Local { id: lid, .. }) if *lid == id)
}

fn operand_reads_field_of(op: &MirOperand, id: LocalId) -> bool {
    match op {
        MirOperand::Place(MirPlace::Field { base, .. }) => place_root_is_local(base, id),
        _ => false,
    }
}

pub(crate) fn place_root_is_local(place: &MirPlace, id: LocalId) -> bool {
    match place {
        MirPlace::Local { id: lid, .. } => *lid == id,
        MirPlace::Field { base, .. } | MirPlace::Index { base, .. } => {
            place_root_is_local(base, id)
        }
        _ => false,
    }
}

fn transform_body(
    body: &mut MirCfgBody,
    callee_ownership: &HashMap<String, Vec<ParamOwnership>>,
    struct_fields: &HashMap<String, HashMap<String, Ty>>,
    _structs: &[HirStruct],
) {
    // Collect metadata for all RC-managed locals and temps in this body.
    let mut vars: BTreeMap<VarKey, VarMeta> = BTreeMap::new();
    for p in &body.params {
        if needs_rc(&p.ty) {
            vars.insert(
                VarKey::Local(p.local.0),
                VarMeta {
                    place: MirPlace::Local {
                        id: p.local,
                        name: p.name.clone(),
                    },
                    ty: p.ty.clone(),
                    is_owned_var: p.ownership == ParamOwnership::Owned,
                },
            );
        }
    }
    for l in &body.locals {
        if !l.is_param && needs_rc(&l.ty) {
            vars.insert(
                VarKey::Local(l.id.0),
                VarMeta {
                    place: MirPlace::Local {
                        id: l.id,
                        name: l.name.clone(),
                    },
                    ty: l.ty.clone(),
                    is_owned_var: true,
                },
            );
        }
    }
    for t in &body.temps {
        if needs_rc(&t.ty) {
            vars.insert(
                VarKey::Temp(t.id.0),
                VarMeta {
                    place: MirPlace::Temp(t.id),
                    ty: t.ty.clone(),
                    is_owned_var: true,
                },
            );
        }
    }

    if vars.is_empty() {
        return;
    }

    // Build predecessor map for branch-entry dead drops.
    let n = body.blocks.len();
    let mut preds: Vec<Vec<BlockId>> = vec![Vec::new(); n];
    for bb in &body.blocks {
        for succ in bb.terminator.successors() {
            if succ.0 < n {
                preds[succ.0].push(bb.id);
            }
        }
    }

    // Replacing a local consumes its old slot ownership. Keep that reference live until
    // the overwrite even if the previous value is also passed into an owning constructor.
    let overwrites: Vec<Vec<_>> = body
        .blocks
        .iter()
        .map(|bb| {
            let mut storage_live = None;
            bb.insts
                .iter()
                .map(|inst| {
                    let previous = storage_live.take();
                    match inst {
                        MirInst::StorageLive { local, .. } => {
                            storage_live = Some(*local);
                            None
                        }
                        MirInst::Assign {
                            place: MirPlace::Local { id, .. },
                            ..
                        } if previous != Some(*id) => {
                            let key = VarKey::Local(id.0);
                            vars.get(&key)
                                .is_some_and(|v| v.is_owned_var)
                                .then_some(key)
                        }
                        _ => None,
                    }
                })
                .collect()
        })
        .collect();

    // Backward fixed-point liveness analysis (`live_in[bb]`, `live_out[bb]`).
    let (live_in, live_out) = compute_liveness(body, &vars, &overwrites);

    // Precompute entry drops for single-predecessor branch targets where an owned RC var
    // was live in the predecessor (at branch point) but dead in this branch.
    let mut branch_entry_drops: Vec<Vec<VarKey>> = vec![Vec::new(); n];
    for bb_idx in 0..n {
        if preds[bb_idx].len() == 1 {
            let pred_id = preds[bb_idx][0];
            let pred_bb = &body.blocks[pred_id.0];
            let succs = pred_bb.terminator.successors();
            if succs.len() > 1 {
                // Any owned RC var live at the end of `pred` (live_out[pred] or read by pred's terminator)
                // that is NOT live_in to this branch must be dropped immediately on entering this branch!
                let mut pred_live_at_branch = live_out[pred_id.0].clone();
                collect_terminator_uses(&pred_bb.terminator, &vars, &mut pred_live_at_branch);

                // If `pred` is a loop header (`while.cond` / `for.header`), do not drop locals
                // that weren't live in the loop; only drop vars live in at least one sibling or read at terminator.
                let mut drops: Vec<VarKey> = pred_live_at_branch
                    .into_iter()
                    .filter(|v| {
                        vars.get(v).is_some_and(|m| m.is_owned_var) && !live_in[bb_idx].contains(v)
                    })
                    .collect();
                drops.sort();
                branch_entry_drops[bb_idx] = drops;
            }
        }
    }

    // Rewrite each basic block with exact `dup(...)` and `drop(...)` insertions.
    for bb_idx in 0..n {
        let bb = &body.blocks[bb_idx];
        let inst_count = bb.insts.len();

        // Compute `live_after[i]` for every instruction `i` in `bb`.
        let mut live_after: Vec<BTreeSet<VarKey>> = vec![BTreeSet::new(); inst_count];
        let mut cur_live = live_out[bb_idx].clone();
        collect_terminator_uses(&bb.terminator, &vars, &mut cur_live);
        for i in (0..inst_count).rev() {
            live_after[i] = cur_live.clone();
            apply_inst_liveness(&bb.insts[i], overwrites[bb_idx][i], &vars, &mut cur_live);
        }

        let mut new_insts = Vec::with_capacity(inst_count + 4);

        // Emit branch-entry exact drops first (for owned RC vars dead along this branch).
        for v in &branch_entry_drops[bb_idx] {
            if let Some(meta) = vars.get(v) {
                new_insts.push(MirInst::Drop {
                    place: meta.place.clone(),
                    ty: meta.ty.clone(),
                });
            }
        }

        // Track locals initialized via `StorageLive` immediately before assignment
        // so we don't drop uninitialized storage on initial `let`.
        let mut just_storage_live: Option<LocalId> = None;

        for (i, inst) in bb.insts.iter().enumerate() {
            if let MirInst::StorageLive { local, .. } = inst {
                just_storage_live = Some(*local);
                new_insts.push(inst.clone());
                continue;
            }

            let is_initial_let = matches!(
                (just_storage_live, inst),
                (
                    Some(live_id),
                    MirInst::Assign {
                        place: MirPlace::Local { id, .. },
                        ..
                    }
                ) if live_id == *id
            );
            just_storage_live = None;

            // Collect owning-sink transfers (values whose ownership is taken by this instruction).
            let owning_sources = collect_owning_sources(
                inst,
                &body.return_type,
                callee_ownership,
                &vars,
                struct_fields,
            );

            // Count how many times each root owned variable is consumed in this single instruction
            // (e.g. `Pair { a: x, b: x }` consumes `x` twice -> first must `dup(x)`!).
            let mut remaining_owned_uses: HashMap<VarKey, usize> = HashMap::new();
            for (src_place, _) in &owning_sources {
                if let Some(key) = exact_var_key(src_place)
                    && vars.get(&key).is_some_and(|m| m.is_owned_var)
                {
                    *remaining_owned_uses.entry(key).or_insert(0) += 1;
                }
            }

            let mut consumed_owned_vars: BTreeSet<VarKey> = BTreeSet::new();
            let mut pre_dups: Vec<MirInst> = Vec::new();

            for (src_place, src_ty) in &owning_sources {
                if let Some(key) = exact_var_key(src_place) {
                    if let Some(meta) = vars.get(&key) {
                        if meta.is_owned_var {
                            let rem = remaining_owned_uses.get_mut(&key).unwrap();
                            *rem -= 1;
                            let still_needed_here = *rem > 0;
                            let still_live_after = live_after[i].contains(&key);
                            if still_needed_here || still_live_after {
                                pre_dups.push(MirInst::Dup {
                                    place: src_place.clone(),
                                    ty: src_ty.clone(),
                                });
                            } else {
                                // Last use of owned RC variable: zero-cost move!
                                consumed_owned_vars.insert(key);
                            }
                        } else {
                            // Borrowed or MutRef parameter escaping into an owning sink -> must dup!
                            pre_dups.push(MirInst::Dup {
                                place: src_place.clone(),
                                ty: src_ty.clone(),
                            });
                        }
                    }
                } else {
                    // Field or index projection of an RC child (e.g. `node.next`) escaping into
                    // an owning sink -> must dup the child field!
                    pre_dups.push(MirInst::Dup {
                        place: src_place.clone(),
                        ty: src_ty.clone(),
                    });
                }
            }

            // Collect all RC variables read by this instruction (for exact last-use drops).
            let mut read_vars: BTreeSet<VarKey> = BTreeSet::new();
            collect_inst_uses(inst, &vars, &mut read_vars);

            // Check if overwriting an already-initialized owned RC local (reassignment `x = new_val`)
            // when `x` was NOT moved into the RHS: drop old value before overwriting (unless RHS reads `x`).
            let mut pre_overwrite_drop: Option<MirInst> = None;
            let mut post_overwrite_drop: Option<MirInst> = None;
            if !is_initial_let
                && let MirInst::Assign {
                    place: MirPlace::Local { id, .. },
                    ..
                } = inst
            {
                let key = VarKey::Local(id.0);
                if let Some(meta) = vars.get(&key)
                    && meta.is_owned_var
                    && !consumed_owned_vars.contains(&key)
                {
                    if read_vars.contains(&key) {
                        // RHS reads `x` (e.g. `x = next(x)` where `next` borrows `x`):
                        // `x` is still needed while evaluating RHS, so note overwrite carefully.
                        // (In SSA/temp-lowered MIR, RHS is already in a temp `_tK` before `x = _tK`,
                        // so `read_vars` does not contain `x` except for `x = x`!)
                        post_overwrite_drop = None;
                    } else {
                        pre_overwrite_drop = Some(MirInst::Drop {
                            place: meta.place.clone(),
                            ty: meta.ty.clone(),
                        });
                    }
                }
            }

            // Emit pre-instruction `dup`s and any overwrite drop, then the instruction itself.
            new_insts.extend(pre_dups);
            if let Some(drop_old) = pre_overwrite_drop {
                new_insts.push(drop_old);
            }
            new_insts.push(inst.clone());
            if let Some(drop_old) = post_overwrite_drop {
                new_insts.push(drop_old);
            }
            // A pattern binding borrows a payload out of its box; the destination owns a copy.
            if let MirInst::Assign {
                place,
                rvalue: MirRvalue::VariantField { .. },
                ..
            } = inst
                && let Some(ty) = resolve_place_ty(place, &vars, struct_fields)
                && needs_rc(&ty)
            {
                new_insts.push(MirInst::Dup {
                    place: place.clone(),
                    ty,
                });
            }

            // Exact Liveness Rule: drop every owned RC variable read by this instruction
            // that was NOT moved/consumed and is dead immediately after this instruction!
            let mut post_drops: BTreeSet<VarKey> = BTreeSet::new();
            for v in &read_vars {
                if vars.get(v).is_some_and(|m| m.is_owned_var)
                    && !consumed_owned_vars.contains(v)
                    && !live_after[i].contains(v)
                {
                    post_drops.insert(*v);
                }
            }

            // Also drop an owned RC variable that was defined right here and is immediately dead
            // (e.g. `let _unused = Node { ... }` or a discarded RC temp!).
            if let Some(def_key) = direct_def_var(inst)
                && vars.get(&def_key).is_some_and(|m| m.is_owned_var)
                && !live_after[i].contains(&def_key)
            {
                post_drops.insert(def_key);
            }

            for v in post_drops {
                if let Some(meta) = vars.get(&v) {
                    new_insts.push(MirInst::Drop {
                        place: meta.place.clone(),
                        ty: meta.ty.clone(),
                    });
                }
            }
        }

        // Handle terminator last-use drops for single-successor or Return terminators
        // (multi-successor branch dead drops are already emitted at target block entries!).
        let succs = body.blocks[bb_idx].terminator.successors();
        if succs.len() <= 1 {
            let mut term_uses = BTreeSet::new();
            collect_terminator_uses(&body.blocks[bb_idx].terminator, &vars, &mut term_uses);
            for v in term_uses {
                if vars.get(&v).is_some_and(|m| m.is_owned_var)
                    && !live_out[bb_idx].contains(&v)
                    && let Some(meta) = vars.get(&v)
                {
                    new_insts.push(MirInst::Drop {
                        place: meta.place.clone(),
                        ty: meta.ty.clone(),
                    });
                }
            }
        }

        body.blocks[bb_idx].insts = new_insts;
    }
}

fn compute_liveness(
    body: &MirCfgBody,
    vars: &BTreeMap<VarKey, VarMeta>,
    overwrites: &[Vec<Option<VarKey>>],
) -> (Vec<BTreeSet<VarKey>>, Vec<BTreeSet<VarKey>>) {
    let n = body.blocks.len();
    let mut live_in: Vec<BTreeSet<VarKey>> = vec![BTreeSet::new(); n];
    let mut live_out: Vec<BTreeSet<VarKey>> = vec![BTreeSet::new(); n];

    let mut changed = true;
    while changed {
        changed = false;
        for bb_idx in (0..n).rev() {
            let bb = &body.blocks[bb_idx];
            let mut out = BTreeSet::new();
            for succ in bb.terminator.successors() {
                if succ.0 < n {
                    for v in &live_in[succ.0] {
                        out.insert(*v);
                    }
                }
            }

            let mut cur = out.clone();
            collect_terminator_uses(&bb.terminator, vars, &mut cur);
            for (inst, &overwrite) in bb.insts.iter().zip(&overwrites[bb_idx]).rev() {
                apply_inst_liveness(inst, overwrite, vars, &mut cur);
            }

            if out != live_out[bb_idx] || cur != live_in[bb_idx] {
                live_out[bb_idx] = out;
                live_in[bb_idx] = cur;
                changed = true;
            }
        }
    }

    (live_in, live_out)
}

fn apply_inst_liveness(
    inst: &MirInst,
    overwrite: Option<VarKey>,
    vars: &BTreeMap<VarKey, VarMeta>,
    live: &mut BTreeSet<VarKey>,
) {
    if let Some(def) = direct_def_var(inst) {
        live.remove(&def);
    }
    collect_inst_uses(inst, vars, live);
    live.extend(overwrite);
}

fn direct_def_var(inst: &MirInst) -> Option<VarKey> {
    match inst {
        MirInst::Assign { place, .. } => exact_var_key(place),
        _ => None,
    }
}

fn exact_var_key(place: &MirPlace) -> Option<VarKey> {
    match place {
        MirPlace::Local { id, .. } => Some(VarKey::Local(id.0)),
        MirPlace::Temp(t) => Some(VarKey::Temp(t.0)),
        _ => None,
    }
}

fn root_var_key(place: &MirPlace) -> Option<VarKey> {
    match place {
        MirPlace::Local { id, .. } => Some(VarKey::Local(id.0)),
        MirPlace::Temp(t) => Some(VarKey::Temp(t.0)),
        MirPlace::Field { base, .. } | MirPlace::Index { base, .. } => root_var_key(base),
        MirPlace::ReturnSlot => None,
    }
}

fn collect_place_uses(
    place: &MirPlace,
    vars: &BTreeMap<VarKey, VarMeta>,
    out: &mut BTreeSet<VarKey>,
) {
    match place {
        MirPlace::Local { id, .. } => {
            let k = VarKey::Local(id.0);
            if vars.contains_key(&k) {
                out.insert(k);
            }
        }
        MirPlace::Temp(t) => {
            let k = VarKey::Temp(t.0);
            if vars.contains_key(&k) {
                out.insert(k);
            }
        }
        MirPlace::Field { base, .. } => collect_place_uses(base, vars, out),
        MirPlace::Index { base, index } => {
            collect_place_uses(base, vars, out);
            collect_operand_uses(index, vars, out);
        }
        MirPlace::ReturnSlot => {}
    }
}

fn collect_operand_uses(
    op: &MirOperand,
    vars: &BTreeMap<VarKey, VarMeta>,
    out: &mut BTreeSet<VarKey>,
) {
    if let MirOperand::Place(p) = op {
        collect_place_uses(p, vars, out);
    }
}

/// Built-in methods (`s.contains(x)`, `xs.len()`) reach CFG MIR as a dynamic callee whose
/// receiver is spelled inside the callee string (`"s.contains"`), not as an argument. The
/// call still reads the receiver, so its root variable must stay live until the call;
/// otherwise its `drop` lands before the call and frees the value the call reads.
/// Same-named locals in different scopes are all kept live, which can only delay a drop.
fn collect_callee_receiver_uses(
    callee: &str,
    vars: &BTreeMap<VarKey, VarMeta>,
    out: &mut BTreeSet<VarKey>,
) {
    let root = callee.split(['.', '[']).next().unwrap_or("");
    if root.is_empty() {
        return;
    }
    for (key, meta) in vars {
        let named = match &meta.place {
            MirPlace::Local { name, .. } => name.as_str() == root,
            MirPlace::Temp(_) => meta.place.to_string() == root,
            _ => false,
        };
        if named {
            out.insert(*key);
        }
    }
}

fn collect_rvalue_uses(
    rv: &MirRvalue,
    vars: &BTreeMap<VarKey, VarMeta>,
    out: &mut BTreeSet<VarKey>,
) {
    match rv {
        MirRvalue::Use(op)
        | MirRvalue::Unary { operand: op, .. }
        | MirRvalue::UnwrapTry(op)
        | MirRvalue::PropagateTry(op)
        | MirRvalue::IterNext(op)
        | MirRvalue::VariantTag(op)
        | MirRvalue::VariantField { operand: op, .. } => collect_operand_uses(op, vars, out),
        MirRvalue::Binary { left, right, .. } => {
            collect_operand_uses(left, vars, out);
            collect_operand_uses(right, vars, out);
        }
        MirRvalue::Call { callee, args } => {
            collect_callee_receiver_uses(callee, vars, out);
            for a in args {
                collect_operand_uses(&a.operand, vars, out);
            }
        }
        MirRvalue::StructInit { fields, .. } | MirRvalue::StackStructInit { fields, .. } => {
            for (_, op) in fields {
                collect_operand_uses(op, vars, out);
            }
        }
        MirRvalue::DropReuse { place, .. } => collect_place_uses(place, vars, out),
        MirRvalue::AllocAt { token, fields, .. } => {
            if let Some(tok) = token {
                collect_operand_uses(tok, vars, out);
            }
            for (_, op) in fields {
                collect_operand_uses(op, vars, out);
            }
        }
        MirRvalue::ListInit(ops)
        | MirRvalue::StackListInit(ops)
        | MirRvalue::TupleInit(ops)
        | MirRvalue::StringInterp { parts: ops, .. } => {
            for op in ops {
                collect_operand_uses(op, vars, out);
            }
        }
        MirRvalue::MapInit(entries) => {
            for (k, v) in entries {
                collect_operand_uses(k, vars, out);
                collect_operand_uses(v, vars, out);
            }
        }
        MirRvalue::Lambda { .. } | MirRvalue::OldSnapshot(_) | MirRvalue::AsyncSpawn(_) => {}
    }
}

fn collect_inst_uses(inst: &MirInst, vars: &BTreeMap<VarKey, VarMeta>, out: &mut BTreeSet<VarKey>) {
    match inst {
        MirInst::Assign { place, rvalue, .. } => {
            // If assigning to a field/index (`p.x = v`), `p` itself is used as a base!
            match place {
                MirPlace::Field { base, .. } => collect_place_uses(base, vars, out),
                MirPlace::Index { base, index } => {
                    collect_place_uses(base, vars, out);
                    collect_operand_uses(index, vars, out);
                }
                _ => {}
            }
            collect_rvalue_uses(rvalue, vars, out);
        }
        MirInst::CompoundAssign { place, operand, .. } => {
            collect_place_uses(place, vars, out);
            collect_operand_uses(operand, vars, out);
        }
        MirInst::Eval { rvalue, .. } => collect_rvalue_uses(rvalue, vars, out),
        // `ffi_pin` / `ffi_unpin` keep the pinned buffer live across the foreign call, so the
        // Perceus `drop` (and any FBIP `drop_reuse`) lands after `ffi_unpin` (RFC-0004 rule 1).
        MirInst::PromoteAtomic { place, .. }
        | MirInst::MakeUnique { place, .. }
        | MirInst::FfiPin { place, .. }
        | MirInst::FfiUnpin { place, .. } => collect_place_uses(place, vars, out),
        MirInst::StorageLive { .. }
        | MirInst::StorageDead { .. }
        | MirInst::ContractCheck { .. }
        | MirInst::DeferCleanup { .. }
        | MirInst::Dup { .. }
        | MirInst::Drop { .. } => {}
    }
}

fn collect_terminator_uses(
    term: &MirTerminator,
    vars: &BTreeMap<VarKey, VarMeta>,
    out: &mut BTreeSet<VarKey>,
) {
    match term {
        MirTerminator::SwitchBool { cond, .. } => collect_operand_uses(cond, vars, out),
        MirTerminator::SwitchTry { scrutinee, .. }
        | MirTerminator::SwitchMatch { scrutinee, .. } => {
            collect_operand_uses(scrutinee, vars, out);
        }
        MirTerminator::SwitchReuse { token, .. } => collect_operand_uses(token, vars, out),
        MirTerminator::Return { value: Some(v) } => collect_operand_uses(v, vars, out),
        MirTerminator::Goto { .. }
        | MirTerminator::Return { value: None }
        | MirTerminator::Unreachable => {}
    }
}

/// Resolves the type of a [`MirPlace`] using local/temp metadata and struct field types.
fn resolve_place_ty(
    place: &MirPlace,
    vars: &BTreeMap<VarKey, VarMeta>,
    struct_fields: &HashMap<String, HashMap<String, Ty>>,
) -> Option<Ty> {
    match place {
        MirPlace::Local { id, .. } => vars.get(&VarKey::Local(id.0)).map(|m| m.ty.clone()),
        MirPlace::Temp(t) => vars.get(&VarKey::Temp(t.0)).map(|m| m.ty.clone()),
        MirPlace::Field { base, field } => {
            let base_ty = resolve_place_ty(base, vars, struct_fields)?;
            match base_ty {
                Ty::Named { name, .. } => struct_fields
                    .get(&name)
                    .and_then(|fmap| fmap.get(field))
                    .cloned(),
                Ty::Tuple(elems) => field
                    .parse::<usize>()
                    .ok()
                    .and_then(|idx| elems.get(idx).cloned()),
                _ => None,
            }
        }
        MirPlace::Index { base, .. } => {
            let base_ty = resolve_place_ty(base, vars, struct_fields)?;
            match base_ty {
                Ty::List(elem) => Some(*elem),
                Ty::Map { value, .. } => Some(*value),
                _ => None,
            }
        }
        MirPlace::ReturnSlot => None,
    }
}

fn push_if_rc_place(
    op: &MirOperand,
    vars: &BTreeMap<VarKey, VarMeta>,
    struct_fields: &HashMap<String, HashMap<String, Ty>>,
    out: &mut Vec<(MirPlace, Ty)>,
) {
    if let MirOperand::Place(place) = op {
        // Only consider places rooted at an RC-tracked variable (or field/index whose own type needs RC)
        if let Some(ty) = resolve_place_ty(place, vars, struct_fields)
            && needs_rc(&ty)
            && root_var_key(place).is_some()
        {
            out.push((place.clone(), ty));
        }
    }
}

/// Collects all RC-managed source places flowing into **owning sinks** in `inst`.
///
/// Crucially, passing a value to a `ParamOwnership::Borrowed` (or `MutRef`) function parameter
/// is **NOT** an owning sink and produces **0** entries here!
fn collect_owning_sources(
    inst: &MirInst,
    return_type: &Ty,
    callee_ownership: &HashMap<String, Vec<ParamOwnership>>,
    vars: &BTreeMap<VarKey, VarMeta>,
    struct_fields: &HashMap<String, HashMap<String, Ty>>,
) -> Vec<(MirPlace, Ty)> {
    let mut out = Vec::new();
    let (dest_place, rvalue) = match inst {
        MirInst::Assign { place, rvalue, .. } => (Some(place), rvalue),
        MirInst::Eval { rvalue, .. } => (None, rvalue),
        _ => return out,
    };

    let dest_needs_rc = dest_place.is_none_or(|p| match p {
        MirPlace::ReturnSlot => needs_rc(return_type),
        other => resolve_place_ty(other, vars, struct_fields).is_some_and(|t| needs_rc(&t)),
    });

    match rvalue {
        MirRvalue::Use(op) => {
            push_if_rc_place(op, vars, struct_fields, &mut out);
        }
        MirRvalue::UnwrapTry(op) | MirRvalue::PropagateTry(op) => {
            if dest_needs_rc {
                push_if_rc_place(op, vars, struct_fields, &mut out);
            }
        }
        MirRvalue::StructInit { fields, .. } => {
            for (_, op) in fields {
                push_if_rc_place(op, vars, struct_fields, &mut out);
            }
        }
        MirRvalue::ListInit(ops) | MirRvalue::TupleInit(ops) => {
            for op in ops {
                push_if_rc_place(op, vars, struct_fields, &mut out);
            }
        }
        MirRvalue::MapInit(entries) => {
            for (k, v) in entries {
                push_if_rc_place(k, vars, struct_fields, &mut out);
                push_if_rc_place(v, vars, struct_fields, &mut out);
            }
        }
        MirRvalue::Call { callee, args } => {
            // Builtin owning constructors (`Ok`, `Err`, `Some`) store their argument into an owned value!
            if matches!(callee.as_str(), "Ok" | "Err" | "Some") {
                for a in args {
                    push_if_rc_place(&a.operand, vars, struct_fields, &mut out);
                }
            } else if let Some(modes) = callee_ownership.get(callee) {
                for (i, a) in args.iter().enumerate() {
                    if modes.get(i).copied() == Some(ParamOwnership::Owned) {
                        push_if_rc_place(&a.operand, vars, struct_fields, &mut out);
                    }
                }
            }
        }
        _ => {}
    }

    out
}
