use super::{
    AbiParam, AssignOp, BinaryOp, FuncId, FunctionBuilder, FunctionBuilderContext, HirStruct,
    InstBuilder, MemFlags, MirFn, MirInst, MirOperand, MirPlace, MirRvalue, MirTerminator, Module,
    ProgramMeta, RtFuncs, StackSlotData, StackSlotKind, Ty, Type, Value, target_type_name, types,
};
use avocet_mir::{ContractCheckKind, ParamOwnership};
use std::collections::{HashMap, HashSet};

/// Selects the functions emitted from ownership-annotated CFG MIR.
///
/// The tree-MIR translator emits no reference-count operations, so a heap value must never
/// cross between the two paths in a way that lets one side free what the other still uses.
/// Native CFG functions therefore borrow heap parameters, and call only other native CFG
/// functions or FBIP CFG functions. This is the greatest fixed point: mutually recursive
/// candidates stay selected unless one of them calls an unsupported function.
pub(super) fn owned_cfg_functions(
    functions: &[MirFn],
    meta: &ProgramMeta<'_>,
) -> (HashSet<usize>, HashMap<String, usize>) {
    // Monomorphization substitutes types into a generic template's CFG after Perceus ran,
    // so an instance keeps `dup`/`drop` decisions made for a type parameter.
    let instance_prefixes: Vec<String> = functions
        .iter()
        .filter(|f| !f.sig.generic_params.is_empty())
        .map(|f| format!("{}__", f.sig.name))
        .collect();
    let mut by_name: HashMap<String, usize> = HashMap::new();
    let mut ambiguous = HashSet::new();
    for (idx, f) in functions.iter().enumerate() {
        if meta.fn_ids.get(idx).copied().flatten().is_none()
            || instance_prefixes.iter().any(|p| f.sig.name.starts_with(p))
        {
            continue;
        }
        if by_name.insert(f.sig.name.clone(), idx).is_some() {
            ambiguous.insert(f.sig.name.clone());
        }
    }
    for name in ambiguous {
        by_name.remove(&name);
    }

    let fbip: HashSet<usize> = by_name
        .values()
        .copied()
        .filter(|&idx| super::use_fbip_cfg_path(&functions[idx]))
        .collect();
    let mut selected: HashSet<usize> = by_name
        .values()
        .copied()
        .filter(|idx| !fbip.contains(idx))
        .collect();
    loop {
        let callees: HashMap<String, Ty> = by_name
            .iter()
            .filter(|(_, idx)| selected.contains(idx) || fbip.contains(idx))
            .map(|(name, &idx)| (name.clone(), functions[idx].sig.return_type.clone()))
            .collect();
        let before = selected.len();
        selected.retain(|&idx| use_owned_cfg_path(&functions[idx], meta, &callees));
        if selected.len() == before {
            break;
        }
    }
    let callees = by_name
        .into_iter()
        .filter(|(_, idx)| selected.contains(idx) || fbip.contains(idx))
        .collect();
    (selected, callees)
}

/// Restricts general CFG emission to operations with complete native and ownership semantics.
/// The analysed CFG still contains placeholders for pattern bindings and contracts.
/// `callees` maps each function this body may call to its return type.
fn use_owned_cfg_path(f: &MirFn, meta: &ProgramMeta<'_>, callees: &HashMap<String, Ty>) -> bool {
    fn scalar(ty: &Ty) -> bool {
        matches!(ty, Ty::I64 | Ty::Bool | Ty::Unit)
    }
    fn simple_place(place: &MirPlace) -> bool {
        matches!(
            place,
            MirPlace::Local { .. } | MirPlace::Temp(_) | MirPlace::ReturnSlot
        )
    }
    fn place_supported(place: &MirPlace) -> bool {
        match place {
            MirPlace::Field { base, .. } => simple_place(base),
            // Out-of-range reads yield 0 on both paths (`avocet_list_get`).
            MirPlace::Index { base, index } => {
                simple_place(base)
                    && matches!(
                        **index,
                        MirOperand::ConstInt(_)
                            | MirOperand::Place(MirPlace::Local { .. } | MirPlace::Temp(_))
                    )
            }
            _ => simple_place(place),
        }
    }
    fn op_supported(op: &MirOperand) -> bool {
        match op {
            MirOperand::Place(place) => place_supported(place),
            MirOperand::ConstInt(_)
            | MirOperand::ConstBool(_)
            | MirOperand::ConstStr(_)
            | MirOperand::ConstNone
            | MirOperand::ConstUnit => true,
            _ => false,
        }
    }

    let cfg = &f.cfg;
    let binding_ty = |place: &MirPlace| match place {
        MirPlace::Local { id, .. } => cfg
            .locals
            .iter()
            .find(|l| l.id == *id)
            .map(|l| l.ty.clone()),
        MirPlace::Temp(id) => cfg.temps.get(id.0).map(|t| t.ty.clone()),
        MirPlace::ReturnSlot => Some(cfg.return_type.clone()),
        _ => None,
    };
    let operand_ty = |op: &MirOperand| match op {
        MirOperand::Place(MirPlace::Field { base, field }) => {
            let base_ty = binding_ty(base)?;
            if field == "len" && matches!(base_ty, Ty::Str | Ty::List(_)) {
                Some(Ty::I64)
            } else {
                meta.struct_field_index(&target_type_name(&base_ty), field)
                    .map(|(_, ty)| ty.clone())
            }
        }
        MirOperand::Place(MirPlace::Index { base, .. }) => match binding_ty(base)? {
            Ty::List(elem) => Some(*elem),
            _ => None,
        },
        MirOperand::Place(place) => binding_ty(place),
        MirOperand::ConstInt(_) => Some(Ty::I64),
        MirOperand::ConstBool(_) => Some(Ty::Bool),
        MirOperand::ConstStr(_) => Some(Ty::Str),
        MirOperand::ConstUnit => Some(Ty::Unit),
        _ => None,
    };
    let supported_ty = |ty: &Ty| {
        scalar(ty)
            || *ty == Ty::Str
            || matches!(ty, Ty::List(elem) if scalar(elem))
            || meta.struct_def(optional_inner(ty)).is_some_and(|s| {
                s.generic_params.is_empty()
                    && s.fields.iter().all(|f| {
                        scalar(&f.ty) || f.ty == Ty::Str || is_recursive_field(&f.ty, &s.name)
                    })
            })
    };
    // Heap parameters must be borrowed: a tree-MIR caller neither duplicates an argument
    // nor stops using it, so a callee that consumed its argument could free live memory.
    // `requires`/`ensures` run in a tree-MIR wrapper around the native body (`compile_user_fn`).
    if f.sig.is_async
        || !supported_ty(&cfg.return_type)
        || f.sig
            .params
            .iter()
            .any(|p| p.is_mut || !supported_ty(&p.ty))
        || cfg
            .params
            .iter()
            .any(|p| !scalar(&p.ty) && p.ownership != ParamOwnership::Borrowed)
        || cfg.locals.iter().any(|l| !supported_ty(&l.ty))
        || cfg.temps.iter().any(|t| !supported_ty(&t.ty))
        || (scalar(&cfg.return_type)
            && cfg.locals.iter().all(|l| scalar(&l.ty))
            && cfg.temps.iter().all(|t| scalar(&t.ty)))
    {
        return false;
    }
    let has_stack_list = cfg.blocks.iter().flat_map(|bb| &bb.insts).any(|inst| {
        matches!(
            inst,
            MirInst::Assign {
                rvalue: MirRvalue::StackListInit(_),
                ..
            }
        )
    });
    let call_supported = |callee: &str, args: &[avocet_mir::MirCfgArg], discarded: bool| {
        if callee == "print" {
            return matches!(args, [arg]
                if op_supported(&arg.operand)
                    && matches!(operand_ty(&arg.operand), Some(Ty::Str | Ty::I64 | Ty::Bool)));
        }
        if !callees.contains_key(callee) {
            let Some((method, receiver, rest)) = method_call(cfg, meta, callee, args) else {
                return false;
            };
            let Some(recv_ty) = operand_ty(&receiver.operand) else {
                return false;
            };
            let Some((kind, params, ret)) = native_method(&recv_ty, method) else {
                return false;
            };
            // `push` grows the list in place, which a stack-promoted list cannot do.
            let receiver_ok = if kind == NativeMethod::ListPush {
                matches!(receiver.operand, MirOperand::Place(MirPlace::Local { .. }))
                    && !has_stack_list
            } else {
                !receiver.pass_by_mut && op_supported(&receiver.operand)
            };
            let elem = match &recv_ty {
                Ty::List(elem) => Some(elem.as_ref().clone()),
                _ => None,
            };
            return receiver_ok
                && !(discarded && !scalar(&ret))
                && rest.len() == params.len()
                && rest.iter().zip(params).all(|(arg, param)| {
                    let expected = match param {
                        MethodArg::Str => Some(Ty::Str),
                        MethodArg::Int => Some(Ty::I64),
                        MethodArg::Element => elem.clone(),
                    };
                    !arg.pass_by_mut
                        && op_supported(&arg.operand)
                        && operand_ty(&arg.operand) == expected
                });
        }
        // A discarded heap result would have no owner to release it.
        callees
            .get(callee)
            .is_some_and(|ret| !(discarded && !scalar(ret)))
            && args
                .iter()
                .all(|arg| !arg.pass_by_mut && op_supported(&arg.operand))
    };

    // A stack site owns one frame slot, which a loop overwrites on every iteration.
    let allow_stack = cfg.blocks.len() == 1 || stack_values_stay_in_block(cfg);
    let mut owned_definitions = HashSet::new();
    let struct_supported = |name: &str, fields: &[(String, MirOperand)]| {
        meta.struct_by_name.get(name).is_some_and(|&id| {
            // Struct `invariant` checks run only in the tree-MIR translator.
            meta.structs[id].invariants.is_empty()
                && fields.len() == meta.structs[id].fields.len()
                && fields.iter().all(|(_, op)| op_supported(op))
        })
    };
    cfg.blocks.iter().all(|bb| {
        bb.insts.iter().all(|inst| match inst {
            MirInst::StorageLive { .. }
            | MirInst::StorageDead { .. }
            | MirInst::ContractCheck {
                kind: ContractCheckKind::Requires | ContractCheckKind::Ensures,
                ..
            } => true,
            MirInst::Drop { place, .. } | MirInst::Dup { place, .. } => place_supported(place),
            MirInst::CompoundAssign {
                place, op, operand, ..
            } => {
                matches!(place, MirPlace::Local { .. })
                    && binding_ty(place) == Some(Ty::I64)
                    && matches!(
                        op,
                        AssignOp::AddAssign | AssignOp::SubAssign | AssignOp::MulAssign
                    )
                    && op_supported(operand)
            }
            MirInst::Assign { place, rvalue, .. }
                if simple_place(place)
                    && binding_ty(place).is_some_and(|ty| {
                        // Perceus drops the previous value of a reassigned local, so a
                        // later definition may move another binding's value into it.
                        scalar(&ty)
                            || owned_definitions.insert(place.to_string())
                            || matches!(place, MirPlace::Local { .. })
                                && matches!(
                                    rvalue,
                                    MirRvalue::Use(
                                        MirOperand::Place(
                                            MirPlace::Temp(_) | MirPlace::Local { .. }
                                        ) | MirOperand::ConstNone
                                    )
                                )
                    }) =>
            {
                match rvalue {
                    MirRvalue::Use(op) => op_supported(op),
                    MirRvalue::Call { callee, args } if callee == "Some" => {
                        matches!(args.as_slice(), [arg]
                            if op_supported(&arg.operand)
                                && matches!(binding_ty(place), Some(Ty::Optional(inner))
                                    if meta.struct_def(&inner).is_some()))
                    }
                    MirRvalue::Call { callee, args } => call_supported(callee, args, false),
                    MirRvalue::Binary { op, left, right } => {
                        op_supported(left)
                            && op_supported(right)
                            && match (operand_ty(left), operand_ty(right)) {
                                (Some(Ty::Str), Some(Ty::Str)) => {
                                    matches!(op, BinaryOp::Add | BinaryOp::Eq | BinaryOp::Ne)
                                }
                                (Some(lhs), Some(rhs)) if scalar(&lhs) && scalar(&rhs) => matches!(
                                    op,
                                    BinaryOp::Add
                                        | BinaryOp::Sub
                                        | BinaryOp::Mul
                                        | BinaryOp::Eq
                                        | BinaryOp::Ne
                                        | BinaryOp::Lt
                                        | BinaryOp::Le
                                        | BinaryOp::Gt
                                        | BinaryOp::Ge
                                ),
                                _ => false,
                            }
                    }
                    MirRvalue::StructInit {
                        type_name, fields, ..
                    } => struct_supported(type_name, fields),
                    MirRvalue::StackStructInit {
                        type_name, fields, ..
                    } => allow_stack && struct_supported(type_name, fields),
                    MirRvalue::ListInit(items) => items.iter().all(op_supported),
                    MirRvalue::StackListInit(items) => {
                        allow_stack && items.iter().all(op_supported)
                    }
                    MirRvalue::StringInterp {
                        parts,
                        has_format_spec: false,
                    } => parts.iter().all(|op| {
                        op_supported(op)
                            && matches!(operand_ty(op), Some(Ty::Str | Ty::I64 | Ty::Bool))
                    }),
                    _ => false,
                }
            }
            MirInst::Eval {
                rvalue: MirRvalue::Call { callee, args },
                ..
            } => call_supported(callee, args, true),
            _ => false,
        }) && match &bb.terminator {
            MirTerminator::Goto { .. } | MirTerminator::Unreachable => true,
            MirTerminator::Return { value } => value.as_ref().is_none_or(op_supported),
            MirTerminator::SwitchBool { cond, .. } => op_supported(cond),
            _ => false,
        }
    })
}

/// Splits a builtin method call into `(method, receiver, arguments)`.
///
/// A resolved method call reaches CFG MIR as callee `.method` with the receiver first.
/// A builtin method on a `str` or list binding is a dynamic callee instead: the receiver is
/// spelled inside the callee (`"s.trim"`) and the arguments omit it. The receiver is then
/// recovered only when the spelling names exactly one binding of this body and no module
/// function of the same path exists.
pub(super) fn method_call<'a>(
    cfg: &avocet_mir::MirCfgBody,
    meta: &ProgramMeta<'_>,
    callee: &'a str,
    args: &'a [avocet_mir::MirCfgArg],
) -> Option<(&'a str, avocet_mir::MirCfgArg, &'a [avocet_mir::MirCfgArg])> {
    if let Some(method) = callee.strip_prefix('.') {
        let (receiver, rest) = args.split_first()?;
        return Some((method, receiver.clone(), rest));
    }
    let (root, method) = callee.split_once('.')?;
    if root.is_empty()
        || method.contains(['.', '['])
        || meta
            .imported_fns
            .contains_key(&(root.to_string(), method.to_string()))
        || meta.foreign_fns.keys().any(|(module, _)| module == root)
    {
        return None;
    }
    let mut named = cfg.locals.iter().filter(|l| l.name == root);
    let place = match (named.next(), named.next()) {
        (Some(local), None) => MirPlace::Local {
            id: local.id,
            name: local.name.clone(),
        },
        (None, None) => {
            let id: usize = root.strip_prefix("_t")?.parse().ok()?;
            cfg.temps.get(id)?;
            let place = MirPlace::Temp(avocet_mir::TempId(id));
            (place.to_string() == root).then_some(place)?
        }
        _ => return None,
    };
    let receiver = avocet_mir::MirCfgArg {
        operand: MirOperand::Place(place),
        pass_by_mut: false,
    };
    Some((method, receiver, args))
}

/// The callee and arguments a native call emits: builtin methods become `.method` with the
/// receiver first (see [`method_call`]); every other call is unchanged.
pub(super) fn native_call_parts(
    cfg: &avocet_mir::MirCfgBody,
    meta: &ProgramMeta<'_>,
    callee: &str,
    args: &[avocet_mir::MirCfgArg],
) -> (String, Vec<avocet_mir::MirCfgArg>) {
    if callee != "print"
        && !meta.cfg_callees.contains_key(callee)
        && let Some((method, receiver, rest)) = method_call(cfg, meta, callee, args)
    {
        let mut all = Vec::with_capacity(rest.len() + 1);
        all.push(receiver);
        all.extend_from_slice(rest);
        return (format!(".{method}"), all);
    }
    (callee.to_string(), args.to_vec())
}

/// How a builtin `str` / list method is lowered on the native CFG path.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum NativeMethod {
    StrLen,
    StrContains,
    StrStartsWith,
    ListLen,
    ListPush,
    /// A `std.core` runtime function (see `avocet_rt::CORE_FNS`).
    Core(&'static str),
}

/// Argument kinds of a builtin method after its receiver.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum MethodArg {
    Str,
    Int,
    Element,
}

/// Builtin methods the native CFG path lowers, with their extra arguments and result type.
/// Every runtime function borrows its arguments; the ones returning `str` allocate a fresh
/// string, so the result is owned exactly like a user function's return value. Only scalar
/// lists are supported, matching the element types the native path stores.
pub(super) fn native_method(
    recv: &Ty,
    method: &str,
) -> Option<(NativeMethod, &'static [MethodArg], Ty)> {
    use MethodArg::{Element, Int, Str};
    use NativeMethod::{Core, ListLen, ListPush, StrContains, StrLen, StrStartsWith};
    Some(match (recv, method) {
        (Ty::Str, "len") => (StrLen, &[], Ty::I64),
        (Ty::Str, "contains") => (StrContains, &[Str], Ty::Bool),
        (Ty::Str, "starts_with") => (StrStartsWith, &[Str], Ty::Bool),
        (Ty::Str, "ends_with") => (Core("avocet_str_ends_with"), &[Str], Ty::Bool),
        (Ty::Str, "compare") => (Core("avocet_str_cmp"), &[Str], Ty::I64),
        (Ty::Str, "trim") => (Core("avocet_str_trim"), &[], Ty::Str),
        (Ty::Str, "trim_start") => (Core("avocet_str_trim_start"), &[], Ty::Str),
        (Ty::Str, "trim_end") => (Core("avocet_str_trim_end"), &[], Ty::Str),
        (Ty::Str, "to_upper") => (Core("avocet_str_to_upper"), &[], Ty::Str),
        (Ty::Str, "to_lower") => (Core("avocet_str_to_lower"), &[], Ty::Str),
        (Ty::Str, "replace") => (Core("avocet_str_replace"), &[Str, Str], Ty::Str),
        (Ty::Str, "repeat") => (Core("avocet_str_repeat"), &[Int], Ty::Str),
        (Ty::Str, "slice") => (Core("avocet_str_slice"), &[Int, Int], Ty::Str),
        (Ty::Str, "pad_left") => (Core("avocet_str_pad_left"), &[Int, Str], Ty::Str),
        (Ty::Str, "pad_right") => (Core("avocet_str_pad_right"), &[Int, Str], Ty::Str),
        (Ty::List(elem), "len") if matches!(**elem, Ty::I64 | Ty::Bool) => (ListLen, &[], Ty::I64),
        (Ty::List(elem), "push") if matches!(**elem, Ty::I64 | Ty::Bool) => {
            (ListPush, &[Element], Ty::Unit)
        }
        _ => return None,
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Root {
    Local(usize),
    Temp(usize),
}

fn place_roots(place: &MirPlace, out: &mut Vec<Root>) {
    match place {
        MirPlace::Local { id, .. } => out.push(Root::Local(id.0)),
        MirPlace::Temp(id) => out.push(Root::Temp(id.0)),
        MirPlace::Field { base, .. } => place_roots(base, out),
        MirPlace::Index { base, index } => {
            place_roots(base, out);
            operand_roots(index, out);
        }
        _ => {}
    }
}

fn operand_roots(op: &MirOperand, out: &mut Vec<Root>) {
    if let MirOperand::Place(place) = op {
        place_roots(place, out);
    }
}

/// Every binding the instruction names, including its destination.
/// Only the operations that [`use_owned_cfg_path`] accepts need to be covered.
fn inst_roots(inst: &MirInst) -> Vec<Root> {
    let mut out = Vec::new();
    match inst {
        MirInst::Drop { place, .. } | MirInst::Dup { place, .. } => place_roots(place, &mut out),
        MirInst::CompoundAssign { place, operand, .. } => {
            place_roots(place, &mut out);
            operand_roots(operand, &mut out);
        }
        MirInst::Assign { place, rvalue, .. } => {
            place_roots(place, &mut out);
            rvalue_roots(rvalue, &mut out);
        }
        MirInst::Eval { rvalue, .. } => rvalue_roots(rvalue, &mut out),
        _ => {}
    }
    out
}

fn rvalue_roots(rvalue: &MirRvalue, out: &mut Vec<Root>) {
    match rvalue {
        MirRvalue::Use(op) => operand_roots(op, out),
        MirRvalue::Call { args, .. } => args.iter().for_each(|a| operand_roots(&a.operand, out)),
        MirRvalue::Binary { left, right, .. } => {
            operand_roots(left, out);
            operand_roots(right, out);
        }
        MirRvalue::StructInit { fields, .. } | MirRvalue::StackStructInit { fields, .. } => {
            fields.iter().for_each(|(_, op)| operand_roots(op, out));
        }
        MirRvalue::ListInit(items) | MirRvalue::StackListInit(items) => {
            items.iter().for_each(|op| operand_roots(op, out));
        }
        MirRvalue::StringInterp { parts, .. } => parts.iter().for_each(|op| operand_roots(op, out)),
        _ => {}
    }
}

/// Whether every stack-allocated value, and each local it is moved into, is created, used and
/// dead inside one basic block. Then no binding can observe the slot from an earlier iteration
/// after a loop overwrites it, so the same frame slot can be reused.
fn stack_values_stay_in_block(cfg: &avocet_mir::MirCfgBody) -> bool {
    cfg.blocks.iter().enumerate().all(|(bb_idx, bb)| {
        bb.insts.iter().enumerate().all(|(def_idx, inst)| {
            let MirInst::Assign {
                place,
                rvalue: MirRvalue::StackStructInit { .. } | MirRvalue::StackListInit(_),
                ..
            } = inst
            else {
                return true;
            };
            let mut bound = Vec::new();
            place_roots(place, &mut bound);
            let [definition] = bound[..] else {
                return false;
            };
            // Follow moves of the whole value into further bindings within this block.
            let mut aliases = HashSet::from([definition]);
            for later in &bb.insts[def_idx + 1..] {
                if let MirInst::Assign {
                    place: target @ (MirPlace::Local { .. } | MirPlace::Temp(_)),
                    rvalue: MirRvalue::Use(MirOperand::Place(source)),
                    ..
                } = later
                {
                    let mut source_root = Vec::new();
                    place_roots(source, &mut source_root);
                    if matches!(source, MirPlace::Local { .. } | MirPlace::Temp(_))
                        && aliases.contains(&source_root[0])
                    {
                        let mut target_root = Vec::new();
                        place_roots(target, &mut target_root);
                        aliases.insert(target_root[0]);
                    }
                }
            }
            // A builtin method spells its receiver inside the callee (see `method_call`).
            let alias_names: HashSet<String> = aliases
                .iter()
                .map(|root| match *root {
                    Root::Temp(id) => MirPlace::Temp(avocet_mir::TempId(id)).to_string(),
                    Root::Local(id) => cfg
                        .locals
                        .iter()
                        .find(|l| l.id.0 == id)
                        .map_or_else(String::new, |l| l.name.clone()),
                })
                .collect();
            let mentions = |inst: &MirInst| {
                let spelled_receiver = match inst {
                    MirInst::Assign {
                        rvalue: MirRvalue::Call { callee, .. },
                        ..
                    }
                    | MirInst::Eval {
                        rvalue: MirRvalue::Call { callee, .. },
                        ..
                    } => callee
                        .split(['.', '['])
                        .next()
                        .is_some_and(|root| alias_names.contains(root)),
                    _ => false,
                };
                spelled_receiver || inst_roots(inst).iter().any(|r| aliases.contains(r))
            };
            let term_mentions = |term: &MirTerminator| {
                let mut roots = Vec::new();
                match term {
                    MirTerminator::Return { value: Some(op) }
                    | MirTerminator::SwitchBool { cond: op, .. } => operand_roots(op, &mut roots),
                    _ => {}
                }
                roots.iter().any(|r| aliases.contains(r))
            };
            !bb.insts[..def_idx].iter().any(mentions)
                && !term_mentions(&bb.terminator)
                && cfg.blocks.iter().enumerate().all(|(other_idx, other)| {
                    other_idx == bb_idx
                        || (!other.insts.iter().any(mentions) && !term_mentions(&other.terminator))
                })
        })
    })
}

pub(super) fn optional_inner(ty: &Ty) -> &Ty {
    match ty {
        Ty::Optional(inner) => inner,
        _ => ty,
    }
}

fn is_recursive_field(ty: &Ty, name: &str) -> bool {
    matches!(ty, Ty::Optional(inner) if matches!(inner.as_ref(), Ty::Named { name: field_name, args } if field_name == name && args.is_empty()))
}

pub(super) fn stack_object(builder: &mut FunctionBuilder<'_>, ptr_ty: Type, size: usize) -> Value {
    let slot = builder.create_sized_stack_slot(StackSlotData::new(
        StackSlotKind::ExplicitSlot,
        (size + 8) as u32,
        3,
    ));
    let header = avocet_rt::ObjHeader::new_static_const().load_raw() as i64;
    let header = builder.ins().iconst(types::I64, header);
    builder.ins().stack_store(header, slot, 0);
    builder.ins().stack_addr(ptr_ty, slot, 8)
}

pub(super) fn compile_record_scanners<M: Module>(
    module: &mut M,
    rt: &RtFuncs,
    def: &HirStruct,
    ptr_ty: Type,
) -> Result<(FuncId, FuncId), String> {
    let mut sig = module.make_signature();
    sig.params.push(AbiParam::new(ptr_ty));
    let record = module
        .declare_anonymous_function(&sig)
        .map_err(|e| e.to_string())?;
    let optional = module
        .declare_anonymous_function(&sig)
        .map_err(|e| e.to_string())?;
    for (id, is_optional) in [(record, false), (optional, true)] {
        let mut ctx = module.make_context();
        ctx.func.signature = sig.clone();
        let drop_str = module.declare_func_in_func(rt.str_drop, &mut ctx.func);
        let enqueue = module.declare_func_in_func(rt.enqueue_deferred_child, &mut ctx.func);
        let child_scan =
            module.declare_func_in_func(if is_optional { record } else { optional }, &mut ctx.func);
        let mut builder_ctx = FunctionBuilderContext::new();
        let mut builder = FunctionBuilder::new(&mut ctx.func, &mut builder_ctx);
        let entry = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.switch_to_block(entry);
        let payload = builder.block_params(entry)[0];
        let queue_child = |builder: &mut FunctionBuilder<'_>, offset, size| {
            let child = builder.ins().load(ptr_ty, MemFlags::new(), payload, offset);
            let size = builder.ins().iconst(types::I64, size);
            let align = builder.ins().iconst(types::I64, 8);
            let scan = builder.ins().func_addr(ptr_ty, child_scan);
            builder.ins().call(enqueue, &[child, size, align, scan]);
        };
        if is_optional {
            queue_child(&mut builder, 8, (def.fields.len().max(1) * 8) as i64);
        } else {
            for (index, field) in def.fields.iter().enumerate() {
                let offset = (index * 8) as i32;
                if field.ty == Ty::Str {
                    let child = builder.ins().load(ptr_ty, MemFlags::new(), payload, offset);
                    builder.ins().call(drop_str, &[child]);
                } else if is_recursive_field(&field.ty, &def.name) {
                    queue_child(&mut builder, offset, 16);
                }
            }
        }
        builder.ins().return_(&[]);
        builder.seal_all_blocks();
        builder.finalize();
        module
            .define_function(id, &mut ctx)
            .map_err(|e| e.to_string())?;
    }
    Ok((record, optional))
}
