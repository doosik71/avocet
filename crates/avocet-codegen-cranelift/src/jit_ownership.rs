use super::{
    AbiParam, AssignOp, BinaryOp, FuncId, FunctionBuilder, FunctionBuilderContext, HirStruct,
    InstBuilder, MemFlags, MirFn, MirInst, MirOperand, MirPlace, MirRvalue, MirTerminator, Module,
    ProgramMeta, RtFuncs, StackSlotData, StackSlotKind, Ty, Type, Value, target_type_name, types,
};
use avocet_mir::{ContractCheckKind, InvariantPhase, ParamOwnership};
use cranelift_codegen::ir::condcodes::IntCC;
use std::collections::{HashMap, HashSet};

/// Selects the functions emitted from ownership-annotated CFG MIR.
///
/// The tree-MIR translator emits no reference-count operations, so a heap value must never
/// cross between the two paths in a way that lets one side free what the other still uses.
/// Native CFG functions therefore borrow heap parameters, and call only other native CFG
/// functions or FBIP CFG functions. This is the greatest fixed point: mutually recursive
/// candidates stay selected unless one of them calls an unsupported function.
pub(super) fn owned_cfg_functions(
    candidates: &[(String, FuncId, &MirFn)],
    meta: &ProgramMeta<'_>,
) -> (HashSet<FuncId>, HashMap<String, (FuncId, Ty)>) {
    // An FBIP body is emitted natively, so it may call only imports that follow the native
    // calling convention.
    let fbip: HashSet<usize> = (0..candidates.len())
        .filter(|&idx| {
            (super::use_fbip_cfg_path(candidates[idx].2)
                || super::contracted_fbip_general(candidates[idx].2).is_some())
                && imports_native(&candidates[idx].2.cfg, meta)
        })
        .collect();
    // Functions that never hold a heap value stay on the tree path, where they need no
    // reference counting; native callers may still call them, since nothing heap-owned
    // crosses the call in either direction.
    let scalar_only: HashSet<usize> = (0..candidates.len())
        .filter(|&idx| !fbip.contains(&idx) && scalar_only_fn(candidates[idx].2))
        .collect();
    // `std.par` kernels stay on the tree path, which keeps their SIMD and GPU lowering; they
    // borrow their lists and return a fresh list or a scalar, as native callees do.
    let par_kernels: HashSet<usize> = (0..candidates.len())
        .filter(|&idx| !fbip.contains(&idx) && par_kernel_fn(candidates[idx].2))
        .collect();
    let mut selected: HashSet<usize> = (0..candidates.len())
        .filter(|idx| !fbip.contains(idx) && !par_kernels.contains(idx))
        .collect();
    let callable = |selected: &HashSet<usize>, idx: usize| {
        selected.contains(&idx)
            || fbip.contains(&idx)
            || scalar_only.contains(&idx)
            || par_kernels.contains(&idx)
    };
    // Functions of modules compiled earlier that follow the native calling convention.
    let imported: Vec<(String, FuncId, Ty)> = meta
        .imported_native
        .iter()
        .filter(|(name, _)| meta.can_call_native_import(name))
        .filter_map(|(spelling, export)| {
            let ty = &export.return_type;
            // A method of another module's type, by its `method_key`.
            if let Some((type_name, method)) = spelling.split_once("::") {
                let (id, ..) = meta
                    .methods
                    .get(&(type_name.to_string(), method.to_string()))?;
                return Some((spelling.clone(), *id, ty.clone()));
            }
            let (module, name) = spelling.rsplit_once('.')?;
            let id = meta
                .imported_fns
                .get(&(module.to_string(), name.to_string()))?;
            Some((spelling.clone(), *id, ty.clone()))
        })
        .collect();
    loop {
        let callees: HashMap<String, Ty> = (0..candidates.len())
            .filter(|&idx| callable(&selected, idx))
            .map(|idx| {
                (
                    candidates[idx].0.clone(),
                    candidates[idx].2.cfg.return_type.clone(),
                )
            })
            .chain(
                imported
                    .iter()
                    .map(|(name, _, ty)| (name.clone(), ty.clone())),
            )
            .collect();
        let before = selected.len();
        selected.retain(|&idx| use_owned_cfg_path(candidates[idx].2, meta, &callees));
        if selected.len() == before {
            break;
        }
    }
    let callees = (0..candidates.len())
        .filter(|&idx| callable(&selected, idx))
        .map(|idx| {
            let (name, id, f) = &candidates[idx];
            (name.clone(), (*id, f.cfg.return_type.clone()))
        })
        .chain(imported.into_iter().map(|(name, id, ty)| (name, (id, ty))))
        .collect();
    let selected = selected.into_iter().map(|idx| candidates[idx].1).collect();
    (selected, callees)
}

/// Whether every call in `cfg` to a function of another module names one that follows the
/// native calling convention (`ProgramMeta::imported_native`).
fn imports_native(cfg: &avocet_mir::MirCfgBody, meta: &ProgramMeta<'_>) -> bool {
    cfg.blocks.iter().flat_map(|bb| &bb.insts).all(|inst| {
        let (MirInst::Assign {
            rvalue: MirRvalue::Call { callee, .. },
            ..
        }
        | MirInst::Eval {
            rvalue: MirRvalue::Call { callee, .. },
            ..
        }) = inst
        else {
            return true;
        };
        let imported = callee.rsplit_once('.').is_some_and(|(module, name)| {
            meta.imported_fns
                .contains_key(&(module.to_string(), name.to_string()))
        });
        !imported || meta.can_call_native_import(callee)
    })
}

/// Whether every `invariant` of `def` is a condition the native emitter evaluates (see
/// `emit_invariant_condition`): field reads, literals, `-`, `not`, `and`, `or`, `+`, `-`, `*`,
/// comparisons of numbers and `bool`, `==`/`!=` on `str`, and `.len()` of a `str` field.
pub(super) fn native_invariants(def: &HirStruct) -> bool {
    fn supported(expr: &avocet_hir::HirExpr, def: &HirStruct) -> bool {
        use avocet_hir::HirExprKind as K;
        let number = |ty: &Ty| matches!(ty, Ty::I64 | Ty::F64);
        match &expr.kind {
            K::Local(id) => def
                .fields
                .get(id.0)
                .is_some_and(|f| matches!(f.ty, Ty::I64 | Ty::F64 | Ty::Bool | Ty::Str)),
            K::IntLit(_) | K::BoolLit(_) | K::StringLit(_) => true,
            K::FloatLit(_) => expr.ty == Ty::F64,
            K::Unary { op, operand } => {
                supported(operand, def)
                    && match op {
                        avocet_parser::UnaryOp::Neg => number(&operand.ty),
                        avocet_parser::UnaryOp::Not => operand.ty == Ty::Bool,
                        avocet_parser::UnaryOp::Await => false,
                    }
            }
            K::Binary { op, left, right } => {
                use avocet_parser::BinaryOp as B;
                supported(left, def)
                    && supported(right, def)
                    && left.ty == right.ty
                    && match op {
                        B::And | B::Or => left.ty == Ty::Bool,
                        B::Add | B::Sub | B::Mul => number(&left.ty),
                        B::Eq | B::Ne => number(&left.ty) || matches!(left.ty, Ty::Bool | Ty::Str),
                        B::Lt | B::Le | B::Gt | B::Ge => number(&left.ty),
                        B::Div | B::Mod | B::Coalesce => false,
                    }
            }
            K::Field { base, field, .. } => {
                field == "len" && base.ty == Ty::Str && supported(base, def)
            }
            _ => false,
        }
    }
    def.invariants
        .iter()
        .all(|inv| supported(&inv.condition, def))
}

/// The callee name a native body uses for method `method` of type `type_name`. No callee
/// string in CFG MIR contains `::`, so these names never collide with functions.
pub(super) fn method_key(type_name: &str, method: &str) -> String {
    format!("{type_name}::{method}")
}

/// The [`method_key`] of a user method call `.m(recv, ...)` whose receiver is a local or
/// temporary of a non-generic named type, when `known` accepts it.
pub(super) fn user_method_key(
    cfg: &avocet_mir::MirCfgBody,
    callee: &str,
    args: &[avocet_mir::MirCfgArg],
    known: impl Fn(&str) -> bool,
) -> Option<String> {
    let method = callee.strip_prefix('.')?;
    let ty = match &args.first()?.operand {
        MirOperand::Place(MirPlace::Local { id, .. }) => {
            &cfg.locals.iter().find(|l| l.id == *id)?.ty
        }
        MirOperand::Place(MirPlace::Temp(id)) => &cfg.temps.get(id.0)?.ty,
        _ => return None,
    };
    let Ty::Named { name, args } = ty else {
        return None;
    };
    let key = method_key(name, method);
    (args.is_empty() && known(&key)).then_some(key)
}

/// A synchronous function whose parameters, return value, locals and temporaries are all
/// `i64`, `bool` or `()`. Constants it passes on are literals, which callees only borrow.
/// A `mut` parameter takes the caller's slot address on both paths (`spill_mut_args`).
/// Types the CFG bindings of `cfg` as `i64` wherever they hold an integer of another width,
/// and as `()` wherever they hold an empty tuple (see `prepare_program`).
pub(super) fn widen_int_types(cfg: &mut avocet_mir::MirCfgBody) {
    check_narrow_results(cfg);
    fn widen(ty: &mut Ty) {
        match ty {
            // `u64` keeps its own formatting and ordering (`__fmt`, `__sorted_u64`).
            Ty::I8 | Ty::I16 | Ty::I32 | Ty::U8 | Ty::U16 | Ty::U32 => *ty = Ty::I64,
            Ty::List(elem) | Ty::Optional(elem) => widen_part(elem),
            // An empty tuple is `()`.
            Ty::Tuple(elems) if elems.is_empty() => *ty = Ty::Unit,
            Ty::Tuple(elems) => elems.iter_mut().for_each(widen_part),
            Ty::Result { ok, err } => {
                widen_part(ok);
                widen_part(err);
            }
            _ => {}
        }
    }
    /// A component nothing in the body gives a type (the error side of `let r = Ok(1)`, the
    /// element of `none`) never holds a value: type checking refines the binding whenever one
    /// reaches it. It is laid out as `()`.
    fn widen_part(ty: &mut Ty) {
        if ty.is_error() {
            *ty = Ty::Unit;
        } else {
            widen(ty);
        }
    }
    widen(&mut cfg.return_type);
    cfg.params.iter_mut().for_each(|p| widen(&mut p.ty));
    cfg.locals.iter_mut().for_each(|l| widen(&mut l.ty));
    cfg.temps.iter_mut().for_each(|t| widen(&mut t.ty));
    // Ownership instructions carry the type of their place; `drop` of a `Result<i32, E>` must
    // release the same box layout that `Ok(...)` allocated for the widened binding.
    for inst in cfg.blocks.iter_mut().flat_map(|bb| bb.insts.iter_mut()) {
        if let MirInst::Dup { ty, .. }
        | MirInst::Drop { ty, .. }
        | MirInst::MakeUnique { ty, .. }
        | MirInst::PromoteAtomic { ty, .. }
        | MirInst::FfiPin { ty, .. }
        | MirInst::FfiUnpin { ty, .. } = inst
        {
            widen(ty);
        }
    }
    // `()` written as an empty tuple literal is the unit constant.
    for inst in cfg.blocks.iter_mut().flat_map(|bb| bb.insts.iter_mut()) {
        if let MirInst::Assign { rvalue, .. } = inst
            && matches!(rvalue, MirRvalue::TupleInit(items) if items.is_empty())
        {
            *rvalue = MirRvalue::Use(MirOperand::ConstUnit);
        }
    }
}

/// Follows each arithmetic result of a sized integer narrower than 64 bits (`+ - * /`, a
/// negation, or a compound assignment) with a conversion of the result to its own type, so
/// that a value outside the type's range raises `E3021` once `widen_int_types` has made every
/// width a 64-bit word. A struct field keeps its declared type in the program metadata and
/// the native translator checks a compound assignment to it there.
fn check_narrow_results(cfg: &mut avocet_mir::MirCfgBody) {
    fn declared_ty(cfg: &avocet_mir::MirCfgBody, place: &MirPlace) -> Option<Ty> {
        match place {
            MirPlace::Field { base, field } => match declared_ty(cfg, base)? {
                Ty::Tuple(elems) => elems.get(field.parse::<usize>().ok()?).cloned(),
                _ => None,
            },
            MirPlace::Index { base, .. } => match declared_ty(cfg, base)? {
                Ty::List(elem) => Some(*elem),
                _ => None,
            },
            _ => cfg_binding_ty(cfg, place),
        }
    }
    let mut checks = Vec::new();
    for (b, bb) in cfg.blocks.iter().enumerate() {
        for (i, inst) in bb.insts.iter().enumerate() {
            let (place, span) = match inst {
                MirInst::Assign {
                    place,
                    rvalue:
                        MirRvalue::Binary {
                            op: BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div,
                            ..
                        }
                        | MirRvalue::Unary {
                            op: avocet_parser::UnaryOp::Neg,
                            ..
                        },
                    span,
                }
                | MirInst::CompoundAssign { place, span, .. } => (place, *span),
                _ => continue,
            };
            if let Some(ty) = declared_ty(cfg, place)
                && ty.narrow_int_range().is_some()
            {
                checks.push((b, i, place.clone(), ty, span));
            }
        }
    }
    for (b, i, place, ty, span) in checks.into_iter().rev() {
        cfg.blocks[b].insts.insert(
            i + 1,
            MirInst::Assign {
                place: place.clone(),
                rvalue: MirRvalue::Call {
                    callee: ty.to_string(),
                    args: vec![avocet_mir::MirCfgArg {
                        operand: MirOperand::Place(place),
                        pass_by_mut: false,
                    }],
                },
                span,
            },
        );
    }
}

/// The result type of a numeric conversion call (`f64(n)`, `i32(x)`) on the native path. Every
/// integer width is a 64-bit word there (see `widen_int_types`), so integer targets are `i64`;
/// `u64` keeps its own type and stays on the tree path.
pub(super) fn numeric_cast(callee: &str) -> Option<Ty> {
    match callee {
        "f64" => Some(Ty::F64),
        "f32" => Some(Ty::F32),
        "i64" | "i32" | "i16" | "i8" | "u32" | "u16" | "u8" => Some(Ty::I64),
        _ => None,
    }
}

/// Wraps every float literal that `cfg` uses as an `f32` in an `f32(...)` conversion, so the
/// native path sees typed operands. The tree translator also rounds an `f32` literal from its
/// `f64` value, so the result is the same. `params` maps a function name to its parameter types.
pub(super) fn type_f32_literals(
    cfg: &mut avocet_mir::MirCfgBody,
    structs: &[HirStruct],
    params: &HashMap<String, Vec<Ty>>,
) {
    let f32_ty = Ty::F32;
    let uses_f32 = |ty: &Ty| ty.to_string().contains("f32");
    if !cfg
        .locals
        .iter()
        .map(|l| &l.ty)
        .chain(cfg.temps.iter().map(|t| &t.ty))
        .any(uses_f32)
        && !uses_f32(&cfg.return_type)
    {
        return;
    }
    let struct_field = |name: &str, field: &str| {
        structs
            .iter()
            .find(|s| s.name == name)
            .and_then(|s| s.fields.iter().find(|f| f.name == field))
            .map(|f| f.ty.clone())
    };
    let mut temps = std::mem::take(&mut cfg.temps);
    let locals: HashMap<usize, Ty> = cfg.locals.iter().map(|l| (l.id.0, l.ty.clone())).collect();
    let return_type = cfg.return_type.clone();
    // Locals by name, for receivers CFG MIR names in a callee (`xs.push`); a shadowed name
    // whose bindings differ in type is left untyped.
    let mut locals_named: HashMap<String, Option<Ty>> = HashMap::new();
    for l in &cfg.locals {
        locals_named
            .entry(l.name.clone())
            .and_modify(|t| {
                if t.as_ref() != Some(&l.ty) {
                    *t = None;
                }
            })
            .or_insert_with(|| Some(l.ty.clone()));
    }
    fn cfg_locals_named(named: &HashMap<String, Option<Ty>>, name: &str) -> Option<Ty> {
        named.get(name).cloned().flatten()
    }
    fn place_ty(
        place: &MirPlace,
        locals: &HashMap<usize, Ty>,
        temps: &[avocet_mir::MirTempInfo],
        return_type: &Ty,
        struct_field: &dyn Fn(&str, &str) -> Option<Ty>,
    ) -> Option<Ty> {
        match place {
            MirPlace::Local { id, .. } => locals.get(&id.0).cloned(),
            MirPlace::Temp(id) => temps.get(id.0).map(|t| t.ty.clone()),
            MirPlace::ReturnSlot => Some(return_type.clone()),
            MirPlace::Field { base, field } => {
                match place_ty(base, locals, temps, return_type, struct_field)? {
                    Ty::Named { name, .. } => struct_field(&name, field),
                    Ty::Tuple(tys) => field
                        .parse::<usize>()
                        .ok()
                        .and_then(|i| tys.get(i).cloned()),
                    _ => None,
                }
            }
            MirPlace::Index { base, .. } => {
                match place_ty(base, locals, temps, return_type, struct_field)? {
                    Ty::List(elem) => Some(*elem),
                    _ => None,
                }
            }
        }
    }
    for bb in &mut cfg.blocks {
        let mut out = Vec::with_capacity(bb.insts.len());
        for mut inst in std::mem::take(&mut bb.insts) {
            // `(operand, expected type)` pairs of this instruction.
            let mut wrap: Vec<(&mut MirOperand, Ty)> = Vec::new();
            let ty_of = |place: &MirPlace, temps: &[avocet_mir::MirTempInfo]| {
                place_ty(place, &locals, temps, &return_type, &struct_field)
            };
            let operand_ty = |op: &MirOperand, temps: &[avocet_mir::MirTempInfo]| match op {
                MirOperand::Place(p) => ty_of(p, temps),
                _ => None,
            };
            let span;
            match &mut inst {
                MirInst::Assign {
                    place,
                    rvalue,
                    span: s,
                } => {
                    span = *s;
                    let dest = ty_of(place, &temps);
                    match rvalue {
                        MirRvalue::Use(op) | MirRvalue::Unary { operand: op, .. } => {
                            if let Some(d) = dest {
                                wrap.push((op, d));
                            }
                        }
                        MirRvalue::Binary { left, right, .. } => {
                            // `a ?? 1.0` reads the fallback as the optional's payload.
                            let payload = |t: Option<Ty>| match t {
                                Some(Ty::Optional(inner)) => Some(*inner),
                                other => other,
                            };
                            let lt = payload(operand_ty(left, &temps));
                            let rt = payload(operand_ty(right, &temps));
                            if let Some(t) = rt.or(dest.clone()) {
                                wrap.push((left, t));
                            }
                            if let Some(t) = lt.or(dest) {
                                wrap.push((right, t));
                            }
                        }
                        MirRvalue::Call { callee, args } => {
                            let expected: Vec<Ty> = match (callee.as_str(), dest) {
                                ("Some", Some(Ty::Optional(inner))) => vec![*inner],
                                ("Ok", Some(Ty::Result { ok, .. })) => vec![*ok],
                                ("Err", Some(Ty::Result { err, .. })) => vec![*err],
                                (name, _) => params.get(name).cloned().unwrap_or_default(),
                            };
                            for (arg, t) in args.iter_mut().zip(expected) {
                                wrap.push((&mut arg.operand, t));
                            }
                        }
                        MirRvalue::StructInit {
                            type_name, fields, ..
                        }
                        | MirRvalue::StackStructInit {
                            type_name, fields, ..
                        }
                        | MirRvalue::AllocAt {
                            type_name, fields, ..
                        } => {
                            for (name, op) in fields.iter_mut() {
                                if let Some(t) = struct_field(type_name, name) {
                                    wrap.push((op, t));
                                }
                            }
                        }
                        MirRvalue::ListInit(ops) | MirRvalue::StackListInit(ops) => {
                            if let Some(Ty::List(elem)) = dest {
                                for op in ops.iter_mut() {
                                    wrap.push((op, elem.as_ref().clone()));
                                }
                            }
                        }
                        MirRvalue::TupleInit(ops) => {
                            if let Some(Ty::Tuple(tys)) = dest {
                                for (op, t) in ops.iter_mut().zip(tys) {
                                    wrap.push((op, t));
                                }
                            }
                        }
                        _ => {}
                    }
                }
                MirInst::Eval {
                    rvalue: MirRvalue::Call { callee, args },
                    span: s,
                } => {
                    span = *s;
                    // `xs.push(1.0)` pushes an element of the receiver list, which CFG MIR
                    // names in the callee.
                    let push_elem = callee.strip_suffix(".push").and_then(|recv| {
                        cfg_locals_named(&locals_named, recv).and_then(|ty| match ty {
                            Ty::List(elem) => Some(*elem),
                            _ => None,
                        })
                    });
                    if let Some(elem) = push_elem {
                        if let [arg] = args.as_mut_slice() {
                            wrap.push((&mut arg.operand, elem));
                        }
                    } else {
                        let expected = params.get(callee.as_str()).cloned().unwrap_or_default();
                        for (arg, t) in args.iter_mut().zip(expected) {
                            wrap.push((&mut arg.operand, t));
                        }
                    }
                }
                MirInst::CompoundAssign {
                    place,
                    operand,
                    span: s,
                    ..
                } => {
                    span = *s;
                    if let Some(t) = ty_of(place, &temps) {
                        wrap.push((operand, t));
                    }
                }
                _ => {
                    out.push(inst);
                    continue;
                }
            }
            for (op, expected) in wrap {
                if expected != f32_ty || !matches!(op, MirOperand::ConstFloat(_)) {
                    continue;
                }
                let id = avocet_mir::TempId(temps.len());
                temps.push(avocet_mir::MirTempInfo {
                    id,
                    ty: Ty::F32,
                    stack_promoted: false,
                });
                let literal = std::mem::replace(op, MirOperand::Place(MirPlace::Temp(id)));
                out.push(MirInst::Assign {
                    place: MirPlace::Temp(id),
                    rvalue: MirRvalue::Call {
                        callee: "f32".to_string(),
                        args: vec![avocet_mir::MirCfgArg {
                            operand: literal,
                            pass_by_mut: false,
                        }],
                    },
                    span,
                });
            }
            out.push(inst);
        }
        bb.insts = out;
    }
    cfg.temps = temps;
}

/// Calls `f` on every operand of an instruction or terminator of `cfg` (not on the index
/// operands inside places).
pub(super) fn for_each_operand_mut(
    cfg: &mut avocet_mir::MirCfgBody,
    f: &mut dyn FnMut(&mut MirOperand),
) {
    fn rvalue(rv: &mut MirRvalue, f: &mut dyn FnMut(&mut MirOperand)) {
        match rv {
            MirRvalue::Use(op)
            | MirRvalue::Unary { operand: op, .. }
            | MirRvalue::UnwrapTry(op)
            | MirRvalue::PropagateTry(op)
            | MirRvalue::VariantTag(op)
            | MirRvalue::VariantField { operand: op, .. }
            | MirRvalue::IterNext(op) => f(op),
            MirRvalue::Binary { left, right, .. } => {
                f(left);
                f(right);
            }
            MirRvalue::Call { args, .. } => args.iter_mut().for_each(|a| f(&mut a.operand)),
            MirRvalue::StructInit { fields, .. } | MirRvalue::StackStructInit { fields, .. } => {
                fields.iter_mut().for_each(|(_, op)| f(op));
            }
            MirRvalue::AllocAt { token, fields, .. } => {
                token.iter_mut().for_each(&mut *f);
                fields.iter_mut().for_each(|(_, op)| f(op));
            }
            MirRvalue::ListInit(ops)
            | MirRvalue::StackListInit(ops)
            | MirRvalue::TupleInit(ops)
            | MirRvalue::StringInterp { parts: ops, .. } => ops.iter_mut().for_each(f),
            MirRvalue::MapInit(entries) => entries.iter_mut().for_each(|(k, v)| {
                f(k);
                f(v);
            }),
            MirRvalue::Lambda { .. }
            | MirRvalue::OldSnapshot(_)
            | MirRvalue::AsyncSpawn(_)
            | MirRvalue::DropReuse { .. } => {}
        }
    }
    for bb in &mut cfg.blocks {
        for inst in &mut bb.insts {
            match inst {
                MirInst::Assign { rvalue: rv, .. } | MirInst::Eval { rvalue: rv, .. } => {
                    rvalue(rv, f);
                }
                MirInst::CompoundAssign { operand, .. } => f(operand),
                MirInst::ContractCheck {
                    operand: Some(op), ..
                } => f(op),
                _ => {}
            }
        }
        match &mut bb.terminator {
            MirTerminator::SwitchBool { cond: op, .. }
            | MirTerminator::SwitchTry { scrutinee: op, .. }
            | MirTerminator::SwitchReuse { token: op, .. }
            | MirTerminator::SwitchMatch { scrutinee: op, .. }
            | MirTerminator::Return { value: Some(op) } => f(op),
            _ => {}
        }
    }
}

/// A function whose body only checks its `requires`, reads scalar fields of its parameters
/// into locals and returns `std.par.map` / `zip_map` / `reduce` over its parameters with a
/// lambda. The tree translator compiles the call into a fresh result list (or a scalar) and
/// allocates nothing else, so native callers may treat the result as their own.
pub(super) fn par_kernel_fn(f: &MirFn) -> bool {
    let cfg = &f.cfg;
    let scalar = |ty: &Ty| matches!(ty, Ty::I64 | Ty::F64 | Ty::F32 | Ty::Bool);
    let result_ok = match &cfg.return_type {
        Ty::List(elem) => scalar(elem),
        other => scalar(other),
    };
    let is_param = |place: &MirPlace| matches!(place, MirPlace::Local { id, .. } if cfg.params.iter().any(|p| p.local == *id));
    let [bb] = cfg.blocks.as_slice() else {
        return false;
    };
    let mut lambda = None;
    let mut result = None;
    let mut consumed_map = None;
    let mut maps = 0;
    let insts_ok = bb.insts.iter().all(|inst| match inst {
        MirInst::StorageLive { .. } | MirInst::StorageDead { .. } => true,
        MirInst::ContractCheck {
            kind: ContractCheckKind::Requires,
            ..
        } => true,
        MirInst::Assign {
            place: MirPlace::Local { id, .. },
            rvalue: MirRvalue::Use(MirOperand::Place(MirPlace::Field { base, .. })),
            ..
        } => is_param(base) && cfg.locals.iter().any(|l| l.id == *id && scalar(&l.ty)),
        MirInst::Assign {
            place: MirPlace::Temp(id),
            rvalue: MirRvalue::Lambda { .. },
            ..
        } if lambda.is_none() => {
            lambda = Some(*id);
            true
        }
        MirInst::Assign {
            place: MirPlace::Temp(id),
            rvalue: MirRvalue::Call { callee, args },
            ..
        } if matches!(
                callee.as_str(),
                "std.par.map" | "std.par.zip_map" | "std.par.reduce"
            ) =>
        {
            let previous = result;
            if let Some(previous) = previous {
                if maps == 0 || consumed_map.is_some() || callee != "std.par.map"
                    || !matches!(args.as_slice(), [first, last]
                        if matches!(first.operand, MirOperand::Place(MirPlace::Temp(id)) if id == previous)
                            && matches!(last.operand, MirOperand::Place(MirPlace::Temp(id)) if Some(id) == lambda))
                {
                    return false;
                }
                consumed_map = Some(previous);
            }
            maps += usize::from(callee == "std.par.map");
            result = Some(*id);
            previous.is_some() || args.iter().all(|arg| match &arg.operand {
                MirOperand::Place(MirPlace::Temp(t)) => Some(*t) == lambda,
                MirOperand::Place(place) => is_param(place),
                MirOperand::ConstInt(_) | MirOperand::ConstFloat(_) => true,
                _ => false,
            })
        }
        MirInst::Drop {
            place: MirPlace::Temp(id),
            ..
        } if Some(*id) == lambda => {
            lambda = None;
            true
        }
        MirInst::Drop { place: MirPlace::Temp(id), .. } if Some(*id) == consumed_map => {
            consumed_map = None;
            true
        }
        MirInst::Assign {
            place: MirPlace::ReturnSlot,
            rvalue: MirRvalue::Use(MirOperand::Place(MirPlace::Temp(id))),
            ..
        } => Some(*id) == result,
        _ => false,
    });
    !f.sig.is_async
        && result_ok
        && insts_ok
        && result.is_some()
        && consumed_map.is_none()
        && (maps <= 1 || single_nested_map_expr(&f.body, maps))
        && matches!(bb.terminator, MirTerminator::Return { .. })
}

fn single_nested_map_expr(body: &avocet_mir::MirBlock, maps: usize) -> bool {
    use avocet_mir::{MirCallee, MirExprKind, MirStmt};
    let mut expr = match (body.stmts.as_slice(), body.tail_expr.as_deref()) {
        ([], Some(expr))
        | (
            [
                MirStmt::Return {
                    value: Some(expr), ..
                },
            ],
            None,
        ) => expr,
        _ => return false,
    };
    for _ in 0..maps {
        let MirExprKind::Call {
            callee: MirCallee::ImportedFunction { module, name },
            args,
        } = &expr.kind
        else {
            return false;
        };
        if module != "std.par" || name != "map" {
            return false;
        }
        let [input, _] = args.as_slice() else {
            return false;
        };
        expr = &input.expr;
    }
    matches!(expr.kind, MirExprKind::Local(_))
}

fn scalar_only_fn(f: &MirFn) -> bool {
    let scalar = |ty: &Ty| matches!(ty, Ty::I64 | Ty::Bool | Ty::Unit);
    !f.sig.is_async
        && scalar(&f.cfg.return_type)
        && f.cfg.params.iter().all(|p| scalar(&p.ty))
        && f.cfg.locals.iter().all(|l| scalar(&l.ty))
        && f.cfg.temps.iter().all(|t| scalar(&t.ty))
}

/// Gives each concrete generic record in CFG MIR its own layout and scanner key.
/// Tree MIR and public signatures retain the source types.
pub(super) fn specialize_cfg_records(program: &mut avocet_mir::MirProgram) {
    fn specialize(
        ty: &mut Ty,
        templates: &HashMap<String, HirStruct>,
        instances: &mut HashMap<String, HirStruct>,
        depth: usize,
    ) {
        if depth == 8 {
            return;
        }
        let mut visit = |ty: &mut Ty| specialize(ty, templates, instances, depth + 1);
        match ty {
            Ty::List(elem) | Ty::Optional(elem) => visit(elem),
            Ty::Tuple(elems) => elems.iter_mut().for_each(visit),
            Ty::Result { ok, err } => {
                visit(ok);
                visit(err);
            }
            Ty::Named { name, args } => {
                let Some(template) = templates.get(name) else {
                    args.iter_mut().for_each(visit);
                    return;
                };
                if args.len() != template.generic_params.len() {
                    return;
                }
                let substitutions = template
                    .generic_params
                    .iter()
                    .cloned()
                    .zip(args.iter().cloned())
                    .collect();
                let instance = ty.to_string();
                if !instances.contains_key(&instance) {
                    let mut def = template.clone();
                    def.generic_params.clear();
                    def.name.clone_from(&instance);
                    // Register recursive references before specializing the fields.
                    instances.insert(instance.clone(), def.clone());
                    for field in &mut def.fields {
                        field.ty = field.ty.substitute(&substitutions);
                        specialize(&mut field.ty, templates, instances, depth + 1);
                    }
                    for invariant in &mut def.invariants {
                        avocet_mir::monomorph::subst_hir_expr(
                            &mut invariant.condition,
                            &substitutions,
                        );
                    }
                    instances.insert(instance.clone(), def);
                }
                *ty = Ty::Named {
                    name: instance,
                    args: Vec::new(),
                };
            }
            _ => {}
        }
    }

    let templates: HashMap<_, _> = program
        .structs
        .iter()
        .filter(|s| !s.generic_params.is_empty())
        .map(|s| (s.name.clone(), s.clone()))
        .collect();
    if templates.is_empty() {
        return;
    }
    let mut instances = HashMap::new();
    let bodies = program
        .functions
        .iter_mut()
        .chain(program.impls.iter_mut().flat_map(|imp| &mut imp.methods))
        .filter(|f| f.sig.generic_params.is_empty())
        .map(|f| &mut f.cfg)
        .chain(program.tests.iter_mut().map(|t| &mut t.cfg));
    for cfg in bodies {
        let mut visit = |ty: &mut Ty| specialize(ty, &templates, &mut instances, 0);
        visit(&mut cfg.return_type);
        cfg.params.iter_mut().for_each(|p| visit(&mut p.ty));
        cfg.locals.iter_mut().for_each(|l| visit(&mut l.ty));
        cfg.temps.iter_mut().for_each(|t| visit(&mut t.ty));
        let mut blocks = std::mem::take(&mut cfg.blocks);
        for inst in blocks.iter_mut().flat_map(|bb| &mut bb.insts) {
            match inst {
                MirInst::Dup { ty, .. }
                | MirInst::Drop { ty, .. }
                | MirInst::MakeUnique { ty, .. } => {
                    visit(ty);
                }
                MirInst::ContractCheck {
                    kind: ContractCheckKind::Invariant { struct_name, .. },
                    operand: Some(MirOperand::Place(record)),
                    ..
                } if templates.contains_key(struct_name) => {
                    if let Some(Ty::Named { name, args }) = cfg_binding_ty(cfg, record)
                        && args.is_empty()
                    {
                        *struct_name = name;
                    }
                }
                MirInst::Assign { place, rvalue, .. } => {
                    let (record, type_name) = match rvalue {
                        MirRvalue::StructInit { type_name, .. }
                        | MirRvalue::StackStructInit { type_name, .. }
                        | MirRvalue::AllocAt { type_name, .. } => (place, type_name),
                        MirRvalue::DropReuse { place, type_name } => (place, type_name),
                        _ => continue,
                    };
                    if templates.contains_key(type_name)
                        && let Some(Ty::Named { name, args }) = cfg_binding_ty(cfg, record)
                        && args.is_empty()
                    {
                        *type_name = name;
                    }
                }
                _ => {}
            }
        }
        cfg.blocks = blocks;
    }
    let mut instances: Vec<_> = instances.into_values().collect();
    instances.sort_by(|a, b| a.name.cmp(&b.name));
    for mut def in instances {
        def.id = avocet_hir::StructId(program.structs.len());
        program.structs.push(def);
    }
}

fn use_owned_cfg_path(f: &MirFn, meta: &ProgramMeta<'_>, callees: &HashMap<String, Ty>) -> bool {
    (!f.sig.is_async || avocet_mir::codegen_support::native_async_frame_supported(f))
        && cfg_body_supported(&f.cfg, meta, callees, f.sig.is_async)
}

/// Whether an inline `test` body can be emitted natively: it may call every function
/// [`owned_cfg_functions`] selected, and reports a failed `assert` through the trap state.
pub(super) fn use_owned_cfg_test(cfg: &avocet_mir::MirCfgBody, meta: &ProgramMeta<'_>) -> bool {
    let callees: HashMap<String, Ty> = meta
        .cfg_callees
        .iter()
        .map(|(name, (_, ty))| (name.clone(), ty.clone()))
        .collect();
    cfg_body_supported(cfg, meta, &callees, false)
}

/// Whether a call in `cfg` passes a string literal or an operator reads one (`s == "ok"`).
/// The tree translator allocates such a literal and never releases it, so even an otherwise
/// scalar body is emitted natively.
pub(super) fn passes_str_literal(cfg: &avocet_mir::MirCfgBody) -> bool {
    let literal = |op: &MirOperand| matches!(op, MirOperand::ConstStr(_));
    cfg.blocks
        .iter()
        .flat_map(|bb| &bb.insts)
        .any(|inst| match inst {
            MirInst::Assign { rvalue, .. } | MirInst::Eval { rvalue, .. } => match rvalue {
                MirRvalue::Call { args, .. } => args.iter().any(|a| literal(&a.operand)),
                MirRvalue::Binary { left, right, .. } => literal(left) || literal(right),
                _ => false,
            },
            _ => false,
        })
}

/// Restricts general CFG emission to operations with complete native and ownership semantics.
/// The analysed CFG still contains placeholders for pattern bindings and contracts.
/// `callees` maps each function this body may call to its return type.
fn cfg_body_supported(
    cfg: &avocet_mir::MirCfgBody,
    meta: &ProgramMeta<'_>,
    callees: &HashMap<String, Ty>,
    is_async: bool,
) -> bool {
    fn scalar(ty: &Ty) -> bool {
        matches!(ty, Ty::I64 | Ty::Bool | Ty::Unit)
    }
    /// A machine word without a heap part: the scalars, `std.time` values and arena handles.
    fn word(ty: &Ty) -> bool {
        scalar(ty) || plain_word(ty)
    }
    /// A plain value without a heap part: the words and `f64`.
    fn value(ty: &Ty) -> bool {
        word(ty) || matches!(ty, Ty::F64 | Ty::F32)
    }
    fn simple_place(place: &MirPlace) -> bool {
        matches!(
            place,
            MirPlace::Local { .. } | MirPlace::Temp(_) | MirPlace::ReturnSlot
        )
    }
    fn place_supported(place: &MirPlace) -> bool {
        match place {
            // A path of fields from a binding or a list element, such as `r.size.x` or
            // `xs[i].name`.
            MirPlace::Field { base, .. } => match base.as_ref() {
                MirPlace::Field { .. } | MirPlace::Index { .. } => place_supported(base),
                other => simple_place(other),
            },
            // `xs[i]`, an element of a list field such as `r.items[i]`, or of an inner list
            // (`xss[i][j]`). Out-of-range reads yield 0 on both paths (`avocet_list_get`).
            MirPlace::Index { base, index } => {
                (simple_place(base)
                    || matches!(**base, MirPlace::Field { .. } | MirPlace::Index { .. })
                        && place_supported(base))
                    && matches!(
                        **index,
                        MirOperand::ConstInt(_)
                            | MirOperand::ConstStr(_)
                            | MirOperand::ConstBool(_)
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
            | MirOperand::ConstFloat(_)
            | MirOperand::ConstBool(_)
            | MirOperand::ConstStr(_)
            | MirOperand::ConstNone
            | MirOperand::ConstUnit => true,
            _ => false,
        }
    }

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
    // The type of a binding or of a field path from one.
    let path_ty = |place: &MirPlace| {
        let mut path = Vec::new();
        let mut root = place;
        while let MirPlace::Field { base, field } = root {
            path.push(field);
            root = base;
        }
        let mut ty = match root {
            MirPlace::Index { base, .. } => match binding_ty(base)? {
                Ty::List(elem) => *elem,
                _ => return None,
            },
            _ => binding_ty(root)?,
        };
        for step in path.into_iter().rev() {
            ty = match &ty {
                Ty::Tuple(elems) => elems.get(step.parse::<usize>().ok()?)?.clone(),
                _ => meta
                    .struct_field_index(&target_type_name(&ty), step)
                    .map(|(_, fty)| fty.clone())?,
            };
        }
        Some(ty)
    };
    let operand_ty = |op: &MirOperand| match op {
        MirOperand::Place(MirPlace::Field { base, field }) => {
            let base_ty = path_ty(base)?;
            if arena_id(&base_ty) {
                // `id.index` / `id.generation` unpack the handle's two 32-bit halves.
                matches!(field.as_str(), "index" | "generation").then_some(Ty::I64)
            } else if field == "len" && matches!(base_ty, Ty::Str | Ty::List(_) | Ty::Map { .. }) {
                Some(Ty::I64)
            } else if let Ty::Tuple(elems) = &base_ty {
                elems.get(field.parse::<usize>().ok()?).cloned()
            } else {
                meta.struct_field_index(&target_type_name(&base_ty), field)
                    .map(|(_, ty)| ty.clone())
            }
        }
        MirOperand::Place(MirPlace::Index { base, .. }) => match path_ty(base)? {
            Ty::List(elem) => Some(*elem),
            Ty::Map { value, .. } => Some(*value),
            _ => None,
        },
        MirOperand::Place(place) => binding_ty(place),
        MirOperand::ConstInt(_) => Some(Ty::I64),
        MirOperand::ConstFloat(_) => Some(Ty::F64),
        MirOperand::ConstBool(_) => Some(Ty::Bool),
        MirOperand::ConstStr(_) => Some(Ty::Str),
        MirOperand::ConstUnit => Some(Ty::Unit),
        MirOperand::EnumVariant { name, .. } => Some(Ty::Named {
            name: name.rsplit_once('.')?.0.to_string(),
            args: Vec::new(),
        }),
        _ => None,
    };
    // List elements that are heap boxes released by `avocet_list_drop_boxed`: tuples and
    // records of values and strings, and the 16-byte boxes of optionals and results.
    let boxed_elem = |ty: &Ty| {
        native_tuple(ty)
            || matches!(ty, Ty::Optional(_) | Ty::Result { .. })
                && !super::jit_ffi::is_niche_optional(ty)
                && tagged_variants(meta, ty).is_some()
            || matches!(ty, Ty::Named { args, .. } if args.is_empty())
                && meta
                    .struct_def(ty)
                    .is_some_and(|s| native_record(meta, s, 0))
    };
    // Values a native `Pool<T>` stores and releases (see `pool_release`).
    let storable = |ty: &Ty| value(ty) || *ty == Ty::Str || boxed_elem(ty);
    let supported_ty = |ty: &Ty| {
        pool_elem(ty).is_some_and(|elem| storable(&elem))
            || super::jit_values::drop_symbol(ty).is_some()
            || value(ty)
            || *ty == Ty::Str
            || matches!(ty, Ty::List(elem) if value(elem) || **elem == Ty::Str || boxed_elem(elem)
                // `[[i64]]`, `[[str]]`: released by `avocet_list_drop_lists`.
                || list_field(elem).is_some())
            || meta
                .struct_def(optional_inner(ty))
                .is_some_and(|s| native_record(meta, s, 0))
            || tagged_variants(meta, ty).is_some()
            || native_tuple(ty)
    };
    // The payload type a `?` or `??` reads out of an optional or `Result` operand.
    let unwrapped_ty = |op: &MirOperand| {
        let ty = operand_ty(op).filter(supported_ty)?;
        match ty {
            Ty::Optional(inner) => Some(*inner),
            Ty::Result { ok, .. } => Some(*ok),
            _ => None,
        }
    };
    // `(tag, arity, payload types)` of an enum constructor callee such as `"Error.Code"`.
    let enum_ctor = |callee: &str| {
        let (enum_name, variant) = callee.rsplit_once('.')?;
        let def = leaf_enum(meta, enum_name)?;
        let (tag, v) = def
            .variants
            .iter()
            .enumerate()
            .find(|(_, v)| v.name == variant)?;
        match &v.kind {
            avocet_hir::HirEnumVariantKind::Unit => Some((tag, Vec::<Option<Ty>>::new())),
            // `None` stands for a type parameter, which any scalar or `str` instantiates.
            avocet_hir::HirEnumVariantKind::Tuple(tys) => Some((
                tag,
                tys.iter()
                    .map(|t| (!enum_type_param(def, t)).then(|| t.clone()))
                    .collect::<Vec<_>>(),
            )),
            avocet_hir::HirEnumVariantKind::Struct(_) => None,
        }
    };
    // FBIP reuse tokens (`u64`), defined only by `drop_reuse`.
    let reuse_tokens: HashSet<usize> = cfg
        .blocks
        .iter()
        .flat_map(|bb| &bb.insts)
        .filter_map(|inst| match inst {
            MirInst::Assign {
                place: MirPlace::Temp(id),
                rvalue: MirRvalue::DropReuse { .. },
                ..
            } => Some(id.0),
            _ => None,
        })
        .collect();
    // Reuse keeps the old record's memory; the emitter releases its string, list and
    // optional self-record fields (`next: Node?`, through the optional record scanner) when
    // the record is reused. A stack record has a static header, for which
    // `avocet_drop_reuse` returns no token, so its fields are never released.
    let reusable = |type_name: &str| {
        meta.struct_by_name.get(type_name).is_some_and(|&id| {
            let def = &meta.structs[id];
            def.generic_params.is_empty()
                && def.fields.iter().all(|f| {
                    value(&f.ty)
                        || f.ty == Ty::Str
                        || list_field(&f.ty).is_some()
                        || is_recursive_field(&f.ty, &def.name)
                })
        })
    };
    let token = |op: &MirOperand| matches!(op, MirOperand::Place(MirPlace::Temp(id)) if reuse_tokens.contains(&id.0));
    // Heap parameters are borrowed, or `owned` when Perceus promoted an FBIP update: the body
    // then consumes the argument, and tree-MIR callers pass a reference of their own
    // (`ProgramMeta::owned_params`). `requires`/`ensures` run in a tree-MIR wrapper around the
    // native body (`compile_user_fn`); Perceus keeps the arguments of an `ensures` borrowed.
    if !supported_ty(&cfg.return_type)
        || cfg.params.iter().any(|p| !supported_ty(&p.ty))
        || cfg.params.iter().any(|p| {
            !value(&p.ty)
                && if p.is_mut {
                    p.ownership != ParamOwnership::MutRef
                } else {
                    !matches!(
                        p.ownership,
                        ParamOwnership::Borrowed | ParamOwnership::Owned
                    )
                }
        })
        || cfg.locals.iter().any(|l| !supported_ty(&l.ty))
        || cfg
            .temps
            .iter()
            .any(|t| !supported_ty(&t.ty) && !reuse_tokens.contains(&t.id.0))
        || (!is_async
            && scalar(&cfg.return_type)
            && cfg.params.iter().all(|p| scalar(&p.ty))
            && cfg.locals.iter().all(|l| scalar(&l.ty))
            && cfg.temps.iter().all(|t| scalar(&t.ty))
            && !super::jit_task::uses_task_closures(cfg)
            && !passes_str_literal(cfg))
    {
        return false;
    }
    // Bindings that may hold a stack-promoted list: its definition, and every binding a
    // stack list moves into.
    let stack_lists = {
        let mut set: HashSet<String> = HashSet::new();
        loop {
            let before = set.len();
            for inst in cfg.blocks.iter().flat_map(|bb| &bb.insts) {
                if let MirInst::Assign { place, rvalue, .. } = inst {
                    let holds = match rvalue {
                        MirRvalue::StackListInit(_) => true,
                        MirRvalue::Use(MirOperand::Place(src)) => set.contains(&format!("{src:?}")),
                        _ => false,
                    };
                    if holds {
                        set.insert(format!("{place:?}"));
                    }
                }
            }
            if set.len() == before {
                break set;
            }
        }
    };
    // Bindings that may hold a stack-promoted record, which releases none of its fields.
    let stack_records: HashSet<String> = cfg
        .blocks
        .iter()
        .flat_map(|bb| &bb.insts)
        .filter_map(|inst| match inst {
            MirInst::Assign {
                place,
                rvalue: MirRvalue::StackStructInit { .. },
                ..
            } => Some(place),
            _ => None,
        })
        .flat_map(|place| {
            let mut set = vec![format!("{place:?}")];
            // Every binding a stack record moves into.
            let mut changed = true;
            while changed {
                changed = false;
                for inst in cfg.blocks.iter().flat_map(|bb| &bb.insts) {
                    if let MirInst::Assign {
                        place: dst,
                        rvalue: MirRvalue::Use(MirOperand::Place(src)),
                        ..
                    } = inst
                    {
                        let (src, dst) = (format!("{src:?}"), format!("{dst:?}"));
                        if set.contains(&src) && !set.contains(&dst) {
                            set.push(dst);
                            changed = true;
                        }
                    }
                }
            }
            set
        })
        .collect();
    // CFG MIR evaluates both operands of `and`/`or` before combining them. That matches the
    // source only when evaluating the right operand early cannot be observed: no output, no
    // user call (which may trap on a contract) and no in-place list mutation.
    let eager_logic_ok = !cfg.blocks.iter().flat_map(|bb| &bb.insts).any(|inst| {
        matches!(
            inst,
            MirInst::Assign { rvalue: MirRvalue::Call { callee, .. }, .. }
                | MirInst::Eval { rvalue: MirRvalue::Call { callee, .. }, .. }
                if callee == "print" || callees.contains_key(callee) || callee.ends_with(".push")
        )
    });
    // A `mut` argument is a local the emitter passes by address (`spill_mut_args`).
    let arg_supported = |arg: &avocet_mir::MirCfgArg| {
        if arg.pass_by_mut {
            matches!(arg.operand, MirOperand::Place(MirPlace::Local { .. }))
        } else {
            op_supported(&arg.operand)
        }
    };
    let call_supported = |callee: &str, args: &[avocet_mir::MirCfgArg], discarded: bool| {
        if callee.starts_with(avocet_ffi::C_MODULE_PREFIX)
            && let [callback, value] = args
            && matches!(operand_ty(&callback.operand), Some(Ty::Fn { params, ret }) if params == [Ty::I64] && *ret == Ty::I64)
        {
            return arg_supported(callback)
                && arg_supported(value)
                && operand_ty(&value.operand) == Some(Ty::I64);
        }
        if super::jit_py::module_call(callee).is_some() {
            return args.iter().all(|arg| {
                arg_supported(arg)
                    && operand_ty(&arg.operand)
                        .is_some_and(|ty| super::jit_py::argument_supported(&ty))
            });
        }
        if matches!(callee, "py.available" | "py.free_threaded" | "py.version") {
            return args.is_empty();
        }
        if matches!(callee, "py.as_buffer" | "py.as_writable_buffer") {
            return matches!(args, [arg, kind] if arg_supported(arg) && arg_supported(kind));
        }
        if matches!(
            callee,
            "py.to_dlpack" | "py.from_dlpack" | "py.dlpack_to_list"
        ) {
            return matches!(args, [arg] if arg_supported(arg));
        }
        if let Some(receiver) = args.first().and_then(|arg| operand_ty(&arg.operand))
            && super::jit_py::method(&receiver, callee).is_some()
        {
            return args.iter().all(arg_supported);
        }
        if let Some(target) = super::jit_values::closure_target(callee) {
            return callees.contains_key(target)
                && args.iter().all(|arg| {
                    !arg.pass_by_mut
                        && operand_ty(&arg.operand)
                            .and_then(|ty| super::jit_values::value_kind(&ty))
                            .is_some()
                });
        }
        if callee == "value.__map_get" {
            return matches!(args, [map, key] if args.iter().all(arg_supported)
                && matches!(operand_ty(&map.operand), Some(Ty::Map { key: k, .. }) if operand_ty(&key.operand).as_ref() == Some(k.as_ref())));
        }
        if callee == "value.__invoke" {
            return matches!(args, [value, rest @ ..] if args.iter().all(|arg| !arg.pass_by_mut && arg_supported(arg))
                && matches!(operand_ty(&value.operand), Some(Ty::Fn { params, .. }) if params.len() == rest.len()));
        }
        if let Some((kind, target)) = super::jit_task::closure_call(callee) {
            return callees.get(target).is_some_and(|ret| {
                kind != "timeout" || super::jit_task::timeout_variant(meta, ret).is_some()
            }) && args.iter().all(arg_supported)
                && (kind == "scope"
                    || args.iter().skip(1).all(|arg| {
                        operand_ty(&arg.operand).is_some_and(|ty| {
                            super::jit_task::promotable(meta, &ty, 0)
                                && !matches!(ty, Ty::F32 | Ty::F64)
                        })
                    }));
        }
        if matches!(callee, "task.__await" | "task.__cancel") {
            return matches!(args, [arg] if arg_supported(arg));
        }
        if is_async && callee == "task.sleep_ms" {
            return discarded
                && matches!(args, [arg] if arg_supported(arg)
                    && operand_ty(&arg.operand) == Some(Ty::I64));
        }
        if is_async && callee == "task.is_cancelled" {
            return args.is_empty();
        }
        if callee == "print" {
            return matches!(args, [arg]
                if op_supported(&arg.operand)
                    && matches!(operand_ty(&arg.operand), Some(Ty::Str | Ty::I64 | Ty::F64 | Ty::F32 | Ty::Bool)));
        }
        // `Pool.new<T>()` / `Pool.with_capacity<T>(n)` allocate a pool that owns its values.
        if pool_ctor(callee).is_some() {
            return !discarded
                && args.iter().all(|arg| {
                    !arg.pass_by_mut
                        && op_supported(&arg.operand)
                        && operand_ty(&arg.operand) == Some(Ty::I64)
                });
        }
        if super::jit_json::runtime_symbol(callee).is_some() {
            return matches!(args, [arg] if !arg.pass_by_mut && op_supported(&arg.operand));
        }
        if super::jit_values::is_native_handle_call(callee) {
            return native_sys_call(callee).is_some()
                && args
                    .iter()
                    .all(|arg| !arg.pass_by_mut && op_supported(&arg.operand));
        }
        // The runtime borrows its arguments and returns a fresh box or string.
        if native_sys_call(callee).is_some() {
            return args.iter().all(|arg| {
                !arg.pass_by_mut
                    && op_supported(&arg.operand)
                    && operand_ty(&arg.operand).is_some_and(|ty| value(&ty) || ty == Ty::Str)
            });
        }
        if numeric_cast(callee).is_some() {
            return !discarded
                && matches!(args, [arg]
                    if !arg.pass_by_mut
                        && op_supported(&arg.operand)
                        && matches!(operand_ty(&arg.operand), Some(Ty::I64 | Ty::F64 | Ty::F32)));
        }
        if let Some((_, payloads)) = enum_ctor(callee) {
            // Perceus treats the arguments as borrowed; the emitter duplicates heap payloads.
            return !discarded
                && args.len() == payloads.len()
                && args.iter().zip(&payloads).all(|(arg, ty)| {
                    !arg.pass_by_mut
                        && op_supported(&arg.operand)
                        && match (operand_ty(&arg.operand), ty) {
                            (Some(actual), Some(ty)) => actual == *ty,
                            (Some(actual), None) => leaf_payload(&actual),
                            (None, _) => false,
                        }
                });
        }
        if let Some(key) = user_method_key(cfg, callee, args, |k| callees.contains_key(k)) {
            return callees
                .get(&key)
                .is_some_and(|ret| !discarded || value(ret))
                && args.iter().all(arg_supported);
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
            // `push` grows the list object in place, so a list in a record field may grow too.
            // A pool also changes in place: its `mut` receiver passes the pool itself.
            let receiver_ok = match kind {
                NativeMethod::ListPush => match &receiver.operand {
                    MirOperand::Place(place @ MirPlace::Local { .. }) => {
                        !stack_lists.contains(&format!("{place:?}"))
                    }
                    // A list in a record field or list element (`o[0].items`, `xss[0]`), which
                    // copy-on-write made unique first.
                    MirOperand::Place(
                        place @ (MirPlace::Field { .. } | MirPlace::Index { .. }),
                    ) => {
                        let root = cow_root(place);
                        place_supported(place)
                            && matches!(root, MirPlace::Local { .. })
                            && (matches!(place, MirPlace::Field { .. }) && place_root_local(place)
                                || !stack_records.contains(&format!("{root:?}"))
                                    && !stack_lists.contains(&format!("{root:?}")))
                    }
                    _ => false,
                },
                NativeMethod::Arena(_) => {
                    matches!(&receiver.operand, MirOperand::Place(place) if simple_place(place))
                }
                _ => !receiver.pass_by_mut && op_supported(&receiver.operand),
            };
            let elem = match &recv_ty {
                Ty::List(elem) => Some(elem.as_ref().clone()),
                _ => pool_elem(&recv_ty),
            };
            // `d.div(n)` traps on a zero divisor, which the native path does not lower.
            let divisor_ok = kind != NativeMethod::Sys(SysOp::DivBy)
                || matches!(rest, [arg] if matches!(&arg.operand,
                    MirOperand::ConstInt(raw) if super::parse_int_literal(raw)
                        .is_ok_and(|d| d != 0 && d != -1)));
            return receiver_ok
                && divisor_ok
                && (!discarded || value(&ret))
                && rest.len() == params.len()
                && rest.iter().zip(params).all(|(arg, param)| {
                    let expected = match param {
                        MethodArg::Str => Some(Ty::Str),
                        MethodArg::Int => Some(Ty::I64),
                        MethodArg::Element => elem.clone(),
                        MethodArg::Same => Some(recv_ty.clone()),
                        MethodArg::Duration => Some(time_ty(DURATION)),
                        MethodArg::Id => elem.clone().map(|t| Ty::Named {
                            name: super::jit_core::ARENA_ID.to_string(),
                            args: vec![t],
                        }),
                    };
                    // `none` is the null element of an optional list.
                    let none_elem = matches!(arg.operand, MirOperand::ConstNone)
                        && matches!(expected, Some(Ty::Optional(_)));
                    !arg.pass_by_mut
                        && op_supported(&arg.operand)
                        && (operand_ty(&arg.operand) == expected || none_elem)
                });
        }
        // A discarded heap result would have no owner to release it.
        callees
            .get(callee)
            .is_some_and(|ret| !discarded || value(ret))
            && args.iter().all(arg_supported)
    };

    // A stack site owns one frame slot, which a loop overwrites on every iteration.
    let allow_stack = cfg.blocks.len() == 1 || stack_values_stay_in_block(cfg);
    let mut owned_definitions = HashSet::new();
    // Reassignments such as `cur = m.next` in a loop over an optional chain: Perceus dups the
    // field earlier in the block (and drops the old value), so the binding owns what it takes.
    let duped_field_moves: HashSet<*const MirInst> = cfg
        .blocks
        .iter()
        .flat_map(|bb| {
            bb.insts.iter().enumerate().filter_map(|(i, inst)| match inst {
                MirInst::Assign {
                    place: MirPlace::Local { .. },
                    rvalue: MirRvalue::Use(MirOperand::Place(src @ MirPlace::Field { .. })),
                    ..
                } if bb.insts[..i].iter().any(|prev| {
                    matches!(prev, MirInst::Dup { place, .. } if format!("{place:?}") == format!("{src:?}"))
                }) =>
                {
                    Some(inst as *const MirInst)
                }
                _ => None,
            })
        })
        .collect();
    // Perceus does not release the old value of a reassigned `mut` parameter, which the
    // caller owns; such bodies stay on the tree path.
    let heap_mut_param = |place: &MirPlace| {
        matches!(place, MirPlace::Local { id, .. }
            if cfg.params.iter().any(|p| p.is_mut && p.local == *id && !value(&p.ty)))
    };
    let struct_supported = |name: &str, fields: &[(String, MirOperand)]| {
        meta.struct_by_name.get(name).is_some_and(|&id| {
            native_invariants(&meta.structs[id])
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
            MirInst::ContractCheck {
                kind: ContractCheckKind::Assert,
                operand: Some(condition),
                ..
            } => op_supported(condition) && operand_ty(condition) == Some(Ty::Bool),
            // The tree translator checks `invariant` where a value is built or a field is
            // assigned; it does not check parameters on entry or values on exit.
            MirInst::ContractCheck {
                kind:
                    ContractCheckKind::Invariant {
                        phase: InvariantPhase::Entry | InvariantPhase::Exit,
                        ..
                    },
                ..
            } => true,
            MirInst::ContractCheck {
                kind:
                    ContractCheckKind::Invariant {
                        struct_name,
                        phase: InvariantPhase::Construct,
                    },
                target: Some(target),
                ..
            } => {
                target.starts_with("_t")
                    && meta
                        .struct_by_name
                        .get(struct_name)
                        .is_some_and(|&id| native_invariants(&meta.structs[id]))
            }
            // After a field assignment the changed record is checked in place, as the tree
            // translator does.
            MirInst::ContractCheck {
                kind:
                    ContractCheckKind::Invariant {
                        struct_name,
                        phase: InvariantPhase::FieldAssign,
                    },
                target: Some(_),
                operand: Some(MirOperand::Place(record @ MirPlace::Local { .. })),
                site: Some(_),
                ..
            } => {
                binding_ty(record)
                    .is_some_and(|ty| target_type_name(&ty) == *struct_name)
                    && meta
                        .struct_by_name
                        .get(struct_name)
                        .is_some_and(|&id| native_invariants(&meta.structs[id]))
            }
            MirInst::Drop { place, .. } | MirInst::Dup { place, .. } => place_supported(place),
            MirInst::PromoteAtomic { place, ty, .. } =>
                place_supported(place) && super::jit_task::promotable(meta, ty, 0),
            // MVS copy-on-write of a record, tuple, list or pool binding before an update writes
            // into it (`jit_cow`).
            MirInst::MakeUnique { place, .. } => match place {
                MirPlace::Local { .. } | MirPlace::Temp(_) => binding_ty(place)
                    .is_some_and(|ty| supported_ty(&ty) && super::jit_cow::copyable(meta, &ty)),
                // A record or list inside a heap record or list element, such as `o.inner` or
                // `xs[0]`: its copy is written back into the (already unique) container.
                MirPlace::Field { .. } | MirPlace::Index { .. } => {
                    let root = cow_root(place);
                    place_supported(place)
                        && matches!(root, MirPlace::Local { .. })
                        && !stack_records.contains(&format!("{root:?}"))
                        && !stack_lists.contains(&format!("{root:?}"))
                        && operand_ty(&MirOperand::Place(place.clone())).is_some_and(|ty| {
                            supported_ty(&ty) && super::jit_cow::copyable(meta, &ty)
                        })
                }
                MirPlace::ReturnSlot => false,
            },
            // CFG MIR lowers each `defer` body inline after this marker.
            MirInst::DeferCleanup { .. } => true,
            // Fields of a heap record change in place, as in the tree translator. A heap field
            // takes a value Perceus made owned (from a binding: string literals are shared
            // constants) and releases the one it displaces; escape analysis keeps a record that
            // takes one on the heap, whose release reaches it.
            MirInst::Assign {
                place: place @ MirPlace::Field { base, .. },
                rvalue: MirRvalue::Use(op),
                ..
            } => {
                let field_ty = operand_ty(&MirOperand::Place(place.clone()));
                // `a.x`, or a path into a heap container such as `o.inner.x` or `xs[0].x`,
                // which copy-on-write made unique first.
                let root = cow_root(base);
                let nested = !matches!(**base, MirPlace::Local { .. });
                let heap_root = !stack_records.contains(&format!("{root:?}"))
                    && !stack_lists.contains(&format!("{root:?}"));
                matches!(root, MirPlace::Local { .. })
                    && (!nested || place_supported(place) && heap_root)
                    && operand_ty(&MirOperand::Place((**base).clone()))
                        .is_some_and(|ty| record_ty(meta, &ty))
                    && field_ty.as_ref().is_some_and(|ty| {
                        value(ty)
                            || supported_ty(ty)
                                // String literals are immortal constants (`StaticConst`).
                                && (matches!(op, MirOperand::Place(_))
                                    || matches!(op, MirOperand::ConstStr(_)) && *ty == Ty::Str)
                                && heap_root
                    })
                    && operand_ty(op) == field_ty
                    && op_supported(op)
            }
            // Elements of a list change in place; out-of-range writes do nothing on both
            // paths (`avocet_list_set`). A heap element takes a value Perceus made owned and
            // releases the one it displaces (`avocet_list_replace`); string literals are
            // shared constants, so a heap element comes from a binding.
            MirInst::Assign {
                place: place @ MirPlace::Index { base, .. },
                rvalue: MirRvalue::Use(op),
                ..
            } => {
                let root = cow_root(base);
                place_supported(place)
                    && matches!(root, MirPlace::Local { .. })
                    // A list field (`r.items[0]`) lives in a heap record made unique first.
                    && (matches!(**base, MirPlace::Local { .. })
                        || !stack_records.contains(&format!("{root:?}"))
                            && !stack_lists.contains(&format!("{root:?}")))
                    && match operand_ty(&MirOperand::Place((**base).clone())) {
                        Some(ty @ Ty::Map { .. }) =>
                            matches!(**base, MirPlace::Local { .. }) && supported_ty(&ty),
                        Some(Ty::List(elem)) if value(&elem) => true,
                        // String literals are immortal constants (`StaticConst`).
                        Some(Ty::List(elem)) => {
                            supported_ty(&Ty::List(elem.clone()))
                                && (matches!(op, MirOperand::Place(_))
                                    || matches!(op, MirOperand::ConstStr(_)) && *elem == Ty::Str)
                        }
                        _ => false,
                    }
                    && operand_ty(op) == operand_ty(&MirOperand::Place(place.clone()))
                    && op_supported(op)
            }
            MirInst::CompoundAssign {
                place: place @ MirPlace::Index { base, .. },
                op,
                operand,
                ..
            } => {
                place_supported(place)
                    && matches!(**base, MirPlace::Local { .. })
                    && matches!(binding_ty(base), Some(Ty::List(elem)) if matches!(*elem, Ty::I64 | Ty::F64 | Ty::F32))
                    && operand_ty(operand) == operand_ty(&MirOperand::Place(place.clone()))
                    && matches!(
                        op,
                        AssignOp::AddAssign | AssignOp::SubAssign | AssignOp::MulAssign
                    )
                    && op_supported(operand)
            }
            // Scalar fields of a heap record change in place, as in the tree translator.
            MirInst::CompoundAssign {
                place: place @ MirPlace::Field { base, .. },
                op,
                operand,
                ..
            } => {
                matches!(**base, MirPlace::Local { .. })
                    && binding_ty(base).is_some_and(|ty| record_ty(meta, &ty))
                    && matches!(
                        operand_ty(&MirOperand::Place(place.clone())),
                        Some(Ty::I64 | Ty::F64 | Ty::F32)
                    )
                    && operand_ty(operand) == operand_ty(&MirOperand::Place(place.clone()))
                    && matches!(
                        op,
                        AssignOp::AddAssign | AssignOp::SubAssign | AssignOp::MulAssign
                    )
                    && op_supported(operand)
            }
            MirInst::CompoundAssign {
                place, op, operand, ..
            } => {
                matches!(place, MirPlace::Local { .. })
                    && matches!(binding_ty(place), Some(Ty::I64 | Ty::F64 | Ty::F32))
                    && operand_ty(operand) == binding_ty(place)
                    && matches!(
                        op,
                        AssignOp::AddAssign | AssignOp::SubAssign | AssignOp::MulAssign
                    )
                    && op_supported(operand)
            }
            MirInst::Assign { place, rvalue, .. }
                if simple_place(place)
                    && !heap_mut_param(place)
                    && binding_ty(place).is_some_and(|ty| {
                        // Perceus drops the previous value of a reassigned local, so a
                        // later definition may move another binding's value into it.
                        // Every `return` writes the return slot once, right before leaving, and
                        // each arm of an `if`/`match` expression writes its result temp once.
                        value(&ty)
                            || matches!(place, MirPlace::ReturnSlot)
                            || matches!(place, MirPlace::Temp(_))
                                && matches!(rvalue, MirRvalue::Use(_) | MirRvalue::AllocAt { .. })
                            || owned_definitions.insert(format!("{place:?}"))
                            || matches!(place, MirPlace::Local { .. })
                                && matches!(
                                    rvalue,
                                    MirRvalue::Use(
                                        MirOperand::Place(
                                            MirPlace::Temp(_) | MirPlace::Local { .. }
                                        ) | MirOperand::ConstNone
                                    )
                                )
                            || duped_field_moves.contains(&(inst as *const MirInst))
                    }) =>
            {
                match rvalue {
                    // A unit enum variant allocates a fresh box that the destination owns.
                    MirRvalue::Use(MirOperand::EnumVariant { name, .. }) => {
                        enum_ctor(name).is_some_and(|(_, payloads)| payloads.is_empty())
                            && match (
                                binding_ty(place),
                                operand_ty(&MirOperand::EnumVariant {
                                    enum_id: avocet_hir::EnumId(0),
                                    name: name.clone(),
                                }),
                            ) {
                                // `Maybe.Nothing` into a `Maybe<i64>` binding: the variant
                                // names the enum without its instance.
                                (
                                    Some(dest @ Ty::Named { .. }),
                                    Some(Ty::Named { name: enum_name, .. }),
                                ) => {
                                    dest.named_type_name() == Some(enum_name.as_str())
                                        && tagged_variants(meta, &dest).is_some()
                                }
                                (dest, variant) => dest == variant,
                            }
                    }
                    MirRvalue::Use(op) => op_supported(op),
                    MirRvalue::Call { callee, args }
                        if matches!(callee.as_str(), "Some" | "Ok" | "Err") =>
                    {
                        let payload = match (callee.as_str(), binding_ty(place)) {
                            ("Some", Some(Ty::Optional(inner))) => Some(*inner),
                            ("Ok", Some(Ty::Result { ok, .. })) => Some(*ok),
                            ("Err", Some(Ty::Result { err, .. })) => Some(*err),
                            _ => None,
                        };
                        // A unit enum variant argument is a fresh box the constructor owns.
                        let unit_variant = |op: &MirOperand| {
                            matches!(op, MirOperand::EnumVariant { name, .. }
                                if enum_ctor(name).is_some_and(|(_, p)| p.is_empty()))
                        };
                        matches!(args.as_slice(), [arg]
                            if (op_supported(&arg.operand) || unit_variant(&arg.operand))
                                && payload.is_some()
                                && operand_ty(&arg.operand) == payload)
                    }
                    // A heap payload consumes the box, which the emitter then releases through
                    // its tagged layout; an optional record has none.
                    MirRvalue::UnwrapTry(op) => {
                        op_supported(op)
                            && unwrapped_ty(op).is_some_and(|ty| {
                                supported_ty(&ty)
                                    && (!avocet_mir::needs_rc(&ty)
                                        || meta.struct_def(&ty).is_some()
                                        || operand_ty(op)
                                            .is_some_and(|t| tagged_variants(meta, &t).is_some()))
                            })
                    }
                    MirRvalue::DropReuse {
                        place: old,
                        type_name,
                    } => {
                        matches!(place, MirPlace::Temp(_))
                            && matches!(old, MirPlace::Local { .. } | MirPlace::Temp(_))
                            && reusable(type_name)
                    }
                    // `fbip.fast` stores the changed fields into the reused record and keeps the
                    // preserved ones; `fbip.cow` allocates and stores every field. The native
                    // emitter fills no field defaults, so the stored fields must be complete.
                    MirRvalue::AllocAt {
                        token: tok,
                        type_name,
                        fields,
                        preserved_fields,
                        ..
                    } => {
                        tok.as_ref().is_none_or(token)
                            && reusable(type_name)
                            && meta
                                .struct_by_name
                                .get(type_name.as_str())
                                .is_some_and(|&id| {
                                    native_invariants(&meta.structs[id])
                                        && fields.len() + preserved_fields.len()
                                            == meta.structs[id].fields.len()

                                        && fields.iter().all(|(_, op)| op_supported(op))
                                })
                    }
                    // Pattern tests read the tag of a non-null enum box.
                    MirRvalue::VariantTag(op) => {
                        op_supported(op)
                            && binding_ty(place) == Some(Ty::I64)
                            && operand_ty(op).is_some_and(|ty| {
                                matches!(ty, Ty::Named { .. })
                                    && tagged_variants(meta, &ty).is_some()
                            })
                    }
                    // Pattern bindings load a payload slot; Perceus duplicates heap payloads.
                    MirRvalue::VariantField { operand, index } => {
                        let dest = binding_ty(place);
                        op_supported(operand)
                            && dest.as_ref().is_some_and(supported_ty)
                            && match operand_ty(operand) {
                                Some(Ty::Optional(inner)) => {
                                    *index == 0 && dest.as_ref() == Some(inner.as_ref())
                                }
                                Some(Ty::Result { ok, err }) => {
                                    *index == 0
                                        && (dest.as_ref() == Some(ok.as_ref())
                                            || dest.as_ref() == Some(err.as_ref()))
                                }
                                Some(ty @ Ty::Named { .. }) => {
                                    tagged_variants(meta, &ty).is_some_and(|variants| {
                                        variants.iter().any(|(_, slots)| *index < slots.len())
                                    }) && dest
                                        .as_ref()
                                        .is_some_and(|ty| value(ty) || boxed_payload(meta, ty))
                                }
                                _ => false,
                            }
                    }
                    MirRvalue::PropagateTry(op) => {
                        matches!(place, MirPlace::ReturnSlot)
                            && op_supported(op)
                            && unwrapped_ty(op).is_some()
                    }
                    MirRvalue::Binary {
                        op: BinaryOp::Coalesce,
                        left,
                        right,
                    } => {
                        op_supported(left)
                            && op_supported(right)
                            && unwrapped_ty(left).is_some_and(|ty| operand_ty(right) == Some(ty))
                    }
                    MirRvalue::Binary {
                        op: BinaryOp::And | BinaryOp::Or,
                        left,
                        right,
                    } => {
                        eager_logic_ok
                            && op_supported(left)
                            && op_supported(right)
                            && operand_ty(left) == Some(Ty::Bool)
                            && operand_ty(right) == Some(Ty::Bool)
                    }
                    MirRvalue::Call { callee, args } => call_supported(callee, args, false),
                    MirRvalue::Unary { op, operand } => {
                        op_supported(operand)
                            && match op {
                                avocet_parser::UnaryOp::Neg => {
                                    matches!(operand_ty(operand), Some(Ty::I64 | Ty::F64 | Ty::F32))
                                }
                                avocet_parser::UnaryOp::Not => {
                                    operand_ty(operand) == Some(Ty::Bool)
                                }
                                avocet_parser::UnaryOp::Await => is_async,
                            }
                    }
                    MirRvalue::Binary { op, left, right } => {
                        op_supported(left)
                            && op_supported(right)
                            && match (operand_ty(left), operand_ty(right)) {
                                // `x == none` tests for the null optional.
                                (Some(Ty::Optional(_)), _)
                                    if matches!(right, MirOperand::ConstNone) =>
                                {
                                    matches!(op, BinaryOp::Eq | BinaryOp::Ne)
                                }
                                // Optionals, results and lists compare by variant, payload and
                                // element, as in the tree translator.
                                (Some(lhs), Some(rhs))
                                    if lhs == rhs && super::needs_structural_eq(&lhs) =>
                                {
                                    matches!(op, BinaryOp::Eq | BinaryOp::Ne)
                                }
                                (Some(Ty::Str), Some(Ty::Str)) => {
                                    matches!(op, BinaryOp::Add | BinaryOp::Eq | BinaryOp::Ne)
                                }
                                // IEEE division needs no trap; `%` is not lowered for floats.
                                (Some(Ty::F64), Some(Ty::F64)) | (Some(Ty::F32), Some(Ty::F32)) => matches!(
                                    op,
                                    BinaryOp::Add
                                        | BinaryOp::Sub
                                        | BinaryOp::Mul
                                        | BinaryOp::Div
                                        | BinaryOp::Eq
                                        | BinaryOp::Ne
                                        | BinaryOp::Lt
                                        | BinaryOp::Le
                                        | BinaryOp::Gt
                                        | BinaryOp::Ge
                                ),
                                (Some(lhs), Some(rhs)) if word(&lhs) && word(&rhs) => {
                                    matches!(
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
                                    ) || matches!(op, BinaryOp::Div | BinaryOp::Mod)
                                    // The native emitter has no zero-divisor or overflow trap.
                                    && matches!(right, MirOperand::ConstInt(raw)
                                        if super::parse_int_literal(raw)
                                            .is_ok_and(|d| d != 0 && d != -1))
                                }
                                _ => false,
                            }
                    }
                    MirRvalue::StructInit {
                        type_name, fields, ..
                    } => struct_supported(type_name, fields),
                    MirRvalue::TupleInit(items) => {
                        binding_ty(place).is_some_and(|ty| match ty {
                            Ty::Tuple(elems) => {
                                native_tuple(&Ty::Tuple(elems.clone()))
                                    && elems.len() == items.len()
                                    && items.iter().zip(&elems).all(|(op, ty)| {
                                        op_supported(op) && operand_ty(op).as_ref() == Some(ty)
                                    })
                            }
                            _ => false,
                        })
                    }
                    MirRvalue::StackStructInit {
                        type_name, fields, ..
                    } => allow_stack && struct_supported(type_name, fields),
                    MirRvalue::MapInit(entries) => entries.iter().all(|(k, v)| op_supported(k) && op_supported(v)),
                    MirRvalue::ListInit(items) => items.iter().all(op_supported),
                    MirRvalue::StackListInit(items) => {
                        allow_stack && items.iter().all(op_supported)
                    }
                    MirRvalue::StringInterp {
                        parts,
                        has_format_spec: false,
                    } => parts.iter().all(|op| {
                        op_supported(op)
                            && matches!(
                                operand_ty(op),
                                Some(Ty::Str | Ty::I64 | Ty::F64 | Ty::F32 | Ty::Bool)
                            )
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
            MirTerminator::SwitchReuse { token: tok, .. } => token(tok),
            MirTerminator::SwitchTry { scrutinee, .. } => {
                op_supported(scrutinee) && unwrapped_ty(scrutinee).is_some()
            }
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
    let (root, rest) = callee.split_once('.')?;
    if root.is_empty()
        || rest.contains('[')
        || callee.rsplit_once('.').is_some_and(|(module, name)| {
            meta.imported_fns
                .contains_key(&(module.to_string(), name.to_string()))
        })
        || meta.foreign_fns.keys().any(|(module, _)| module == root)
    {
        return None;
    }
    // A binding by its unique name, or a temp by its `_tN` spelling.
    let binding = |name: &str| unique_binding(cfg, name);
    receiver_path(callee, args, &binding)
}

/// A local by its name when no other local shares it (see `resolve_shadowed_receivers`), or
/// a temp by its `_tN` spelling.
fn unique_binding(cfg: &avocet_mir::MirCfgBody, name: &str) -> Option<MirPlace> {
    let mut named = cfg.locals.iter().filter(|l| l.name == name);
    match (named.next(), named.next()) {
        (Some(local), None) => Some(MirPlace::Local {
            id: local.id,
            name: local.name.clone(),
        }),
        (None, None) => {
            let id: usize = name.strip_prefix("_t")?.parse().ok()?;
            cfg.temps.get(id)?;
            let place = MirPlace::Temp(avocet_mir::TempId(id));
            (place.to_string() == name).then_some(place)
        }
        _ => None,
    }
}

/// The method and receiver of a builtin method callee that names its receiver, such as
/// `s.label.len` or `rows[i].name.len`, with `binding` resolving the names it spells.
fn receiver_path<'a>(
    callee: &'a str,
    args: &'a [avocet_mir::MirCfgArg],
    binding: &dyn Fn(&str) -> Option<MirPlace>,
) -> Option<(&'a str, avocet_mir::MirCfgArg, &'a [avocet_mir::MirCfgArg])> {
    let (root, rest) = callee.split_once('.')?;
    if root.is_empty() || rest.contains('[') {
        return None;
    }
    // `s.label.len` reads field `label` of the record in `s`, and `e.from.name.len` a path of
    // fields; Perceus keeps `s` live.
    let (fields, method) = match rest.rsplit_once('.') {
        Some((fields, method)) => (fields.split('.').collect::<Vec<_>>(), method),
        None => (Vec::new(), rest),
    };
    // `cols[1].trim` and `rows[i].name.len` index the root binding by a literal or a binding.
    let place = match root.strip_suffix(']').and_then(|r| r.split_once('[')) {
        Some((list, index)) => {
            let index = if !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit()) {
                MirOperand::ConstInt(index.to_string())
            } else {
                MirOperand::Place(binding(index)?)
            };
            MirPlace::Index {
                base: Box::new(binding(list)?),
                index: Box::new(index),
            }
        }
        None => binding(root)?,
    };
    let place = fields
        .into_iter()
        .fold(place, |base, field| MirPlace::Field {
            base: Box::new(base),
            field: field.to_string(),
        });
    let receiver = avocet_mir::MirCfgArg {
        operand: MirOperand::Place(place),
        pass_by_mut: false,
    };
    Some((method, receiver, args))
}

/// Rewrites a builtin method callee that spells a receiver by a name several locals share
/// (`v.items.len` where two `match` arms bind `v`) as `.len(v.items)`, naming the local whose
/// storage is live at the call. The tree translator reads the structured body, so only CFG
/// consumers see the change; a call whose receiver stays ambiguous is left as it is.
pub(super) fn resolve_shadowed_receivers(cfg: &mut avocet_mir::MirCfgBody) {
    use avocet_hir::LocalId;
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for local in &cfg.locals {
        *counts.entry(local.name.as_str()).or_default() += 1;
    }
    let shadowed: HashSet<String> = counts
        .into_iter()
        .filter(|&(_, n)| n > 1)
        .map(|(name, _)| name.to_string())
        .collect();
    if shadowed.is_empty() {
        return;
    }
    let step = |live: &mut HashSet<LocalId>, inst: &MirInst| match inst {
        MirInst::StorageLive { local, .. } => {
            live.insert(*local);
        }
        MirInst::StorageDead { local, .. } => {
            live.remove(local);
        }
        _ => {}
    };
    // Locals whose storage may be live on entry to each block.
    let mut entry: Vec<HashSet<LocalId>> = vec![HashSet::new(); cfg.blocks.len()];
    let mut changed = true;
    while changed {
        changed = false;
        for (idx, bb) in cfg.blocks.iter().enumerate() {
            let mut live = entry[idx].clone();
            for inst in &bb.insts {
                step(&mut live, inst);
            }
            for succ in bb.terminator.successors() {
                let Some(target) = entry.get_mut(succ.0) else {
                    continue;
                };
                let before = target.len();
                target.extend(live.iter().copied());
                changed |= target.len() != before;
            }
        }
    }
    let locals = cfg.locals.clone();
    let temps = cfg.temps.len();
    for (idx, bb) in cfg.blocks.iter_mut().enumerate() {
        let mut live = entry[idx].clone();
        for inst in &mut bb.insts {
            step(&mut live, inst);
            let (MirInst::Assign { rvalue, .. } | MirInst::Eval { rvalue, .. }) = inst else {
                continue;
            };
            let MirRvalue::Call { callee, args } = rvalue else {
                continue;
            };
            let names_shadowed = callee
                .split(['.', '[', ']'])
                .any(|part| shadowed.contains(part));
            if callee.starts_with('.')
                || callee.contains("::")
                || builtin_callee(&locals, callee)
                || !names_shadowed
            {
                continue;
            }
            let binding = |name: &str| {
                let mut named = locals.iter().filter(|l| l.name == name);
                let first = named.next();
                if first.is_some() && named.next().is_some() {
                    let mut in_scope = locals
                        .iter()
                        .filter(|l| l.name == name && live.contains(&l.id));
                    return match (in_scope.next(), in_scope.next()) {
                        (Some(l), None) => Some(MirPlace::Local {
                            id: l.id,
                            name: l.name.clone(),
                        }),
                        _ => None,
                    };
                }
                match first {
                    Some(l) => Some(MirPlace::Local {
                        id: l.id,
                        name: l.name.clone(),
                    }),
                    None => {
                        let id: usize = name.strip_prefix("_t")?.parse().ok()?;
                        (id < temps).then_some(())?;
                        let place = MirPlace::Temp(avocet_mir::TempId(id));
                        (place.to_string() == name).then_some(place)
                    }
                }
            };
            if let Some((method, receiver, rest)) = receiver_path(callee, args, &binding) {
                let new_args: Vec<_> = std::iter::once(receiver)
                    .chain(rest.iter().cloned())
                    .collect();
                *callee = format!(".{method}");
                *args = new_args;
            }
        }
    }
}

/// Whether `callee` names a call the compiler emits itself (`value.__invoke`,
/// `value.__map_get`, `task.__await`, `task.__cancel`, the `task.is_cancelled` checkpoint,
/// or a `$`-qualified target such as `value.__closure$…`, `task.__scope$…`, `py.__call$…`)
/// or a `task`/`py` module function. A method on a local named `value`, `task` or `py`
/// (`value.__fmt`, `task.__find`, `py.len`) is neither: builtin method names never contain
/// `$`, and a local shadows the module of the same name.
fn builtin_callee(locals: &[avocet_mir::MirCfgLocal], callee: &str) -> bool {
    if matches!(
        callee,
        "value.__invoke"
            | "value.__map_get"
            | "task.__await"
            | "task.__cancel"
            | "task.is_cancelled"
    ) || ["value.__", "task.__", "py.__"].iter().any(|prefix| {
        callee
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.contains('$'))
    }) {
        return true;
    }
    let Some(root) = ["task", "py"].into_iter().find(|root| {
        callee
            .strip_prefix(root)
            .is_some_and(|r| r.starts_with('.'))
    }) else {
        return false;
    };
    !locals.iter().any(|local| local.name == root)
}

/// The callee and arguments a native call emits: builtin methods become `.method` with the
/// receiver first (see [`method_call`]); every other call is unchanged.
pub(super) fn native_call_parts(
    cfg: &avocet_mir::MirCfgBody,
    meta: &ProgramMeta<'_>,
    callee: &str,
    args: &[avocet_mir::MirCfgArg],
) -> (String, Vec<avocet_mir::MirCfgArg>) {
    if builtin_callee(&cfg.locals, callee) {
        return (callee.to_string(), args.to_vec());
    }
    if let Some(key) = user_method_key(cfg, callee, args, |k| meta.cfg_callees.contains_key(k)) {
        return (key, args.to_vec());
    }
    if callee != "print"
        && !meta.cfg_callees.contains_key(callee)
        && let Some((method, receiver, rest)) = method_call(cfg, meta, callee, args)
    {
        let mut all = Vec::with_capacity(rest.len() + 1);
        let mut receiver = receiver;
        if let MirOperand::Place(place) = &receiver.operand
            && let Some(ty) = cfg_binding_ty(cfg, place)
            && pool_elem(&ty).is_some()
        {
            receiver.pass_by_mut = false;
        }
        all.push(receiver);
        all.extend_from_slice(rest);
        return (format!(".{method}"), all);
    }
    (callee.to_string(), args.to_vec())
}

/// Whether a binding of type `ty` is a heap record whose fields change in place: a struct or
/// a non-empty tuple (`t.0 = v`). Stack promotion only applies to structs.
fn record_ty(meta: &ProgramMeta<'_>, ty: &Ty) -> bool {
    meta.struct_def(ty).is_some() || matches!(ty, Ty::Tuple(elems) if !elems.is_empty())
}

/// The type of the value in `place`: a binding of `cfg` or a path of fields and elements from
/// one.
pub(super) fn cfg_place_ty(
    cfg: &avocet_mir::MirCfgBody,
    meta: &ProgramMeta<'_>,
    place: &MirPlace,
) -> Option<Ty> {
    cfg_place_ty_with(cfg, place, &|name, field| {
        meta.struct_field_index(name, field)
            .map(|(_, ty)| ty.clone())
    })
}

pub(super) fn cfg_place_ty_with(
    cfg: &avocet_mir::MirCfgBody,
    place: &MirPlace,
    struct_field: &impl Fn(&str, &str) -> Option<Ty>,
) -> Option<Ty> {
    match place {
        MirPlace::Field { base, field } => match cfg_place_ty_with(cfg, base, struct_field)? {
            Ty::Tuple(elems) => elems.get(field.parse::<usize>().ok()?).cloned(),
            ty => struct_field(&target_type_name(&ty), field),
        },
        MirPlace::Index { base, .. } => match cfg_place_ty_with(cfg, base, struct_field)? {
            Ty::List(elem) => Some(*elem),
            _ => None,
        },
        MirPlace::ReturnSlot => Some(cfg.return_type.clone()),
        _ => cfg_binding_ty(cfg, place),
    }
}

/// The type of a binding of `cfg`.
fn cfg_binding_ty(cfg: &avocet_mir::MirCfgBody, place: &MirPlace) -> Option<Ty> {
    match place {
        MirPlace::Local { id, .. } => cfg
            .locals
            .iter()
            .find(|l| l.id == *id)
            .map(|l| l.ty.clone()),
        MirPlace::Temp(id) => cfg.temps.get(id.0).map(|t| t.ty.clone()),
        _ => None,
    }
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
    /// A `std.collections` runtime function returning a new list that holds the receiver's
    /// element words; heap elements then take a reference for the new list.
    CoreShared(&'static str),
    /// A `Duration` / `Instant` method (see [`SysOp`]).
    Sys(SysOp),
    /// A `std.arena.Pool` method on a pool that owns its values.
    Arena(ArenaOp),
}

/// `std.arena.Pool<T>` methods on the native path. The pool owns one reference to each value:
/// `insert` and `set` take a reference for it, `set` releases the value it replaces, `get`
/// returns a fresh reference in its `Some` box and `remove` moves the pool's reference out.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum ArenaOp {
    Insert,
    Get,
    Set,
    Remove,
    Contains,
    Len,
    IsEmpty,
    Clear,
}

impl ArenaOp {
    pub(super) fn symbol(self) -> &'static str {
        match self {
            ArenaOp::Insert => "avocet_arena_insert",
            ArenaOp::Get => "avocet_arena_get",
            ArenaOp::Set => "avocet_arena_replace",
            ArenaOp::Remove => "avocet_arena_remove",
            ArenaOp::Contains => "avocet_arena_contains",
            ArenaOp::Len | ArenaOp::IsEmpty => "avocet_arena_len",
            ArenaOp::Clear => "avocet_arena_clear",
        }
    }
}

/// `std.arena.Id<T>`: a packed `(generation << 32) | index` word.
pub(super) fn arena_id(ty: &Ty) -> bool {
    matches!(ty, Ty::Named { name, .. } if name == super::jit_core::ARENA_ID)
}

/// Machine words Perceus does not count: `std.time` values, arena handles and optional arena
/// handles, whose `none` is 0 (see `jit_ffi::is_niche_optional`).
pub(super) fn plain_word(ty: &Ty) -> bool {
    time_value(ty)
        || arena_id(ty)
        || matches!(ty, Ty::Optional(inner) if arena_id(inner))
        || matches!(ty.named_type_name(), Some("TaskScope" | "TaskHandle"))
}

/// The value type of a `std.arena.Pool<T>`.
pub(super) fn pool_elem(ty: &Ty) -> Option<Ty> {
    match ty {
        Ty::Named { name, args } if name == super::jit_core::ARENA_POOL => args.first().cloned(),
        _ => None,
    }
}

/// `Pool.new` (`false`) or `Pool.with_capacity` (`true`).
pub(super) fn pool_ctor(callee: &str) -> Option<bool> {
    match callee {
        "std.arena.Pool.new" => Some(false),
        "std.arena.Pool.with_capacity" => Some(true),
        _ => None,
    }
}

/// A record field the native path stores as a word or a list it releases with the record:
/// plain words and lists of numbers, strings or plain words.
pub(super) fn word_or_list_field(ty: &Ty) -> bool {
    plain_word(ty) || list_field(ty).is_some()
}

/// For a list field: whether its elements are strings.
pub(super) fn list_field(ty: &Ty) -> Option<bool> {
    match ty {
        Ty::List(elem) => match elem.as_ref() {
            Ty::Str => Some(true),
            Ty::I64 | Ty::F64 | Ty::F32 | Ty::Bool => Some(false),
            other if plain_word(other) => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// The binding a field or element path starts from: `o` in `o.inner.items[0]`.
fn cow_root(place: &MirPlace) -> &MirPlace {
    match place {
        MirPlace::Field { base, .. } | MirPlace::Index { base, .. } => cow_root(base),
        other => other,
    }
}

fn place_root_local(place: &MirPlace) -> bool {
    match place {
        MirPlace::Local { .. } => true,
        MirPlace::Field { base, .. } => place_root_local(base),
        _ => false,
    }
}

impl NativeMethod {
    /// The runtime function the method calls, which the native body imports.
    pub(super) fn symbol(self) -> Option<&'static str> {
        match self {
            NativeMethod::Core(symbol) | NativeMethod::CoreShared(symbol) => Some(symbol),
            NativeMethod::Sys(op) => op.symbol(),
            NativeMethod::Arena(op) => Some(op.symbol()),
            _ => None,
        }
    }
}

const DURATION: &str = "std.time.Duration";
const INSTANT: &str = "std.time.Instant";

fn time_ty(name: &str) -> Ty {
    Ty::Named {
        name: name.to_string(),
        args: Vec::new(),
    }
}

/// `std.time.Duration` and `Instant`: signed nanosecond counts in one machine word, which
/// Perceus does not count (see `avocet_mir::needs_rc`).
pub(super) fn time_value(ty: &Ty) -> bool {
    matches!(ty, Ty::Named { name, args } if args.is_empty() && (name == DURATION || name == INSTANT))
}

/// A `std.fs`, `std.path` or `std.time` operation, as `jit_sys` lowers it for the tree path.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum SysOp {
    /// A runtime function on 64-bit words; strings and boxes it returns are fresh.
    Core(&'static str),
    /// A runtime function whose C ABI returns void.
    CoreUnit(&'static str),
    /// `time.sleep(d)`: the runtime call, then `()`.
    Sleep,
    /// `time.sec(n)`, `ms`, `us`, `ns`: `n` times the unit in nanoseconds.
    Scale(i64),
    /// `time.secs_f64(x)`: saturating `x * 1e9`.
    SecsF64,
    /// `d.as_nanos()`, `as_micros`, `as_millis`, `as_secs`: `d` divided by the unit.
    Div(i64),
    /// `d.as_secs_f64()`.
    AsSecsF64,
    /// `d.mul(n)`.
    Mul,
    /// `d.div(n)` by a constant other than 0 and -1 (see `cfg_body_supported`).
    DivBy,
    /// `d.abs()`.
    Abs,
    /// `t.elapsed()`: the clock minus `t`.
    Elapsed,
    /// `t.since(u)`.
    Since,
    /// `t.plus(d)`.
    Plus,
}

impl SysOp {
    pub(super) fn symbol(self) -> Option<&'static str> {
        match self {
            SysOp::Core(symbol) | SysOp::CoreUnit(symbol) => Some(symbol),
            SysOp::Sleep => Some("avocet_time_sleep_ns"),
            SysOp::Elapsed => Some("avocet_time_now_ns"),
            _ => None,
        }
    }
}

const NANOS_PER_SEC: i64 = 1_000_000_000;

/// The operation a `std.fs.*`, `std.path.*` or `std.time.*` call lowers to.
pub(super) fn native_sys_call(callee: &str) -> Option<SysOp> {
    let runtime = |prefix: &str, name: &str| {
        avocet_rt::core_fn_index(&format!("{prefix}{name}")).map(|idx| {
            let runtime = &avocet_rt::CORE_FNS[idx];
            if runtime.ret.is_some() {
                SysOp::Core(runtime.name)
            } else {
                SysOp::CoreUnit(runtime.name)
            }
        })
    };
    if let Some(name) = callee.strip_prefix("std.fs.") {
        return runtime("avocet_fs_", name);
    }
    for (module, prefix) in [
        ("std.path.", "avocet_path_"),
        ("std.env.", "avocet_env_"),
        ("std.io.", "avocet_io_"),
        ("std.process.", "avocet_process_"),
        ("std.net.", "avocet_net_"),
        ("std.http.", "avocet_http_"),
        ("std.db.", "avocet_db_"),
        ("std.tensor.", "avocet_tensor_"),
    ] {
        if let Some(name) = callee.strip_prefix(module) {
            return runtime(prefix, name);
        }
    }
    Some(match callee.strip_prefix("std.time.")? {
        "now" => SysOp::Core("avocet_time_now_ns"),
        "unix_ms" => SysOp::Core("avocet_time_unix_ms"),
        "sleep" => SysOp::Sleep,
        "secs_f64" => SysOp::SecsF64,
        "sec" => SysOp::Scale(NANOS_PER_SEC),
        "ms" => SysOp::Scale(1_000_000),
        "us" => SysOp::Scale(1_000),
        "ns" => SysOp::Scale(1),
        _ => return None,
    })
}

/// Receiver types whose runtime methods a native body may call; `compile_native_cfg_body`
/// imports the runtime symbol of each.
pub(super) static CORE_RECEIVERS: std::sync::LazyLock<Vec<Ty>> = std::sync::LazyLock::new(|| {
    vec![
        Ty::Str,
        Ty::I64,
        Ty::F64,
        Ty::List(Box::new(Ty::I64)),
        Ty::List(Box::new(Ty::F64)),
        Ty::List(Box::new(Ty::Str)),
        time_ty(DURATION),
        time_ty(INSTANT),
        Ty::Named {
            name: super::jit_core::ARENA_POOL.to_string(),
            args: vec![Ty::I64],
        },
    ]
});

/// Argument kinds of a builtin method after its receiver.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum MethodArg {
    Str,
    Int,
    Element,
    /// A `std.time.Duration`.
    Duration,
    /// An `Id<T>` of the receiver pool.
    Id,
    /// A value of the receiver's own type (`a.concat(b)`).
    Same,
}

/// Builtin methods the native CFG path lowers, with their extra arguments and result type.
/// Every runtime function borrows its arguments; the ones returning `str` allocate a fresh
/// string, so the result is owned exactly like a user function's return value. Only scalar
/// lists are supported, matching the element types the native path stores.
pub(super) fn native_method(
    recv: &Ty,
    method: &str,
) -> Option<(NativeMethod, &'static [MethodArg], Ty)> {
    use MethodArg::{Duration, Element, Id, Int, Same, Str};
    if let Some(elem) = pool_elem(recv) {
        let id = Ty::Named {
            name: super::jit_core::ARENA_ID.to_string(),
            args: vec![elem.clone()],
        };
        let optional = Ty::Optional(Box::new(elem));
        return Some(match method {
            "insert" => (NativeMethod::Arena(ArenaOp::Insert), &[Element], id),
            "get" => (NativeMethod::Arena(ArenaOp::Get), &[Id], optional),
            "set" => (NativeMethod::Arena(ArenaOp::Set), &[Id, Element], Ty::Bool),
            "remove" => (NativeMethod::Arena(ArenaOp::Remove), &[Id], optional),
            "contains" => (NativeMethod::Arena(ArenaOp::Contains), &[Id], Ty::Bool),
            "len" => (NativeMethod::Arena(ArenaOp::Len), &[], Ty::I64),
            "is_empty" => (NativeMethod::Arena(ArenaOp::IsEmpty), &[], Ty::Bool),
            "clear" => (NativeMethod::Arena(ArenaOp::Clear), &[], Ty::Unit),
            _ => return None,
        });
    }
    use NativeMethod::{
        Core, CoreShared, ListLen, ListPush, StrContains, StrLen, StrStartsWith, Sys,
    };
    if time_value(recv) {
        let duration = || time_ty(DURATION);
        let is_duration = matches!(recv, Ty::Named { name, .. } if name == DURATION);
        return Some(match (is_duration, method) {
            (true, "as_nanos") => (Sys(SysOp::Div(1)), &[], Ty::I64),
            (true, "as_micros") => (Sys(SysOp::Div(1_000)), &[], Ty::I64),
            (true, "as_millis") => (Sys(SysOp::Div(1_000_000)), &[], Ty::I64),
            (true, "as_secs") => (Sys(SysOp::Div(NANOS_PER_SEC)), &[], Ty::I64),
            (true, "as_secs_f64") => (Sys(SysOp::AsSecsF64), &[], Ty::F64),
            (true, "mul") => (Sys(SysOp::Mul), &[Int], duration()),
            (true, "div") => (Sys(SysOp::DivBy), &[Int], duration()),
            (true, "abs") => (Sys(SysOp::Abs), &[], duration()),
            (true, "to_str") => (Core("avocet_duration_fmt"), &[], Ty::Str),
            (false, "elapsed") => (Sys(SysOp::Elapsed), &[], duration()),
            (false, "since") => (Sys(SysOp::Since), &[Same], duration()),
            (false, "plus") => (Sys(SysOp::Plus), &[Duration], recv.clone()),
            _ => return None,
        });
    }
    let str_list = || Ty::List(Box::new(Ty::Str));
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
        (Ty::Str, "chars") => (Core("avocet_str_chars"), &[], str_list()),
        (Ty::Str, "split") => (Core("avocet_str_split"), &[Str], str_list()),
        (Ty::Str, "lines") => (Core("avocet_str_lines"), &[], str_list()),
        (Ty::Str, "__find") => (Core("avocet_str_find"), &[Str], Ty::I64),
        (Ty::Str, "__is_int") => (Core("avocet_str_is_int"), &[], Ty::Bool),
        (Ty::Str, "__to_int") => (Core("avocet_str_to_int"), &[], Ty::I64),
        (Ty::Str, "__is_float") => (Core("avocet_str_is_float"), &[], Ty::Bool),
        (Ty::Str, "__to_float") => (Core("avocet_str_to_float"), &[], Ty::F64),
        (Ty::Str, "__fmt") => (Core("avocet_fmt_str"), &[Str], Ty::Str),
        (Ty::I64, "__fmt") => (Core("avocet_fmt_i64"), &[Str], Ty::Str),
        (Ty::F64, "__fmt") => (Core("avocet_fmt_f64"), &[Str], Ty::Str),
        (Ty::F64, "__to_fixed") => (Core("avocet_f64_to_fixed"), &[Int], Ty::Str),
        (Ty::List(elem), "__join") if **elem == Ty::Str => {
            (Core("avocet_str_join"), &[Str], Ty::Str)
        }
        (Ty::List(_), "__reversed") => (CoreShared("avocet_list_reversed"), &[], recv.clone()),
        (Ty::List(_), "__slice") => (CoreShared("avocet_list_slice"), &[Int, Int], recv.clone()),
        (Ty::List(_), "__concat") => (CoreShared("avocet_list_concat"), &[Same], recv.clone()),
        (Ty::List(elem), "__sorted_i64") if **elem == Ty::I64 => {
            (Core("avocet_list_sorted_i64"), &[], recv.clone())
        }
        (Ty::List(elem), "__sorted_f64") if **elem == Ty::F64 => {
            (Core("avocet_list_sorted_f64"), &[], recv.clone())
        }
        (Ty::List(elem), "__sorted_str") if **elem == Ty::Str => {
            (CoreShared("avocet_list_sorted_str"), &[], recv.clone())
        }
        // The receiver's element type is one `cfg_body_supported` accepts.
        (Ty::List(_), "len") => (ListLen, &[], Ty::I64),
        // `f64` elements travel through the list runtime as their bit pattern; a heap element
        // is duplicated, so the list holds its own reference.
        (Ty::List(_), "push") => (ListPush, &[Element], Ty::Unit),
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
        MirInst::Drop { place, .. }
        | MirInst::Dup { place, .. }
        | MirInst::MakeUnique { place, .. } => place_roots(place, &mut out),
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
        MirRvalue::ListInit(items)
        | MirRvalue::StackListInit(items)
        | MirRvalue::TupleInit(items) => {
            items.iter().for_each(|op| operand_roots(op, out));
        }
        MirRvalue::StringInterp { parts, .. } => parts.iter().for_each(|op| operand_roots(op, out)),
        MirRvalue::UnwrapTry(op)
        | MirRvalue::PropagateTry(op)
        | MirRvalue::VariantTag(op)
        | MirRvalue::VariantField { operand: op, .. } => operand_roots(op, out),
        _ => {}
    }
}

/// Whether every stack-allocated value, and each local it is moved into, is created, used and
/// dead inside one basic block. Then no binding can observe the slot from an earlier iteration
/// after a loop overwrites it, so the same frame slot can be reused.
fn stack_values_stay_in_block(cfg: &avocet_mir::MirCfgBody) -> bool {
    cfg.blocks.iter().enumerate().all(|(bb_idx, bb)| {
        // A block outside every cycle runs at most once, so its slots are never reused.
        if !on_cycle(cfg, bb_idx) {
            return true;
        }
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

/// Whether block `start` can reach itself again.
fn on_cycle(cfg: &avocet_mir::MirCfgBody, start: usize) -> bool {
    let mut seen = vec![false; cfg.blocks.len()];
    let mut stack: Vec<usize> = cfg.blocks[start]
        .terminator
        .successors()
        .iter()
        .map(|b| b.0)
        .collect();
    while let Some(bb) = stack.pop() {
        if bb == start {
            return true;
        }
        if bb >= seen.len() || std::mem::replace(&mut seen[bb], true) {
            continue;
        }
        stack.extend(cfg.blocks[bb].terminator.successors().iter().map(|b| b.0));
    }
    false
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

/// A non-empty tuple the native path builds and releases: one word per element, each a
/// value or a `str`.
pub(super) fn native_tuple(ty: &Ty) -> bool {
    matches!(ty, Ty::Tuple(elems) if !elems.is_empty()
    && elems.iter().all(|e| {
        matches!(e, Ty::I64 | Ty::F64 | Ty::F32 | Ty::Bool | Ty::Str) || list_field(e).is_some()
    }))
}

/// Whether a native tuple holds a heap element its box scanner releases.
pub(super) fn tuple_needs_scanner(elems: &[Ty]) -> bool {
    elems.iter().any(avocet_mir::needs_rc)
}

/// Compiles the child scanner that releases the `str` elements of a tuple when the tuple box
/// itself is freed.
pub(super) fn compile_tuple_scanner<M: Module>(
    module: &mut M,
    rt: &RtFuncs,
    elems: &[Ty],
    ptr_ty: Type,
) -> Result<FuncId, String> {
    let mut sig = module.make_signature();
    sig.params.push(AbiParam::new(ptr_ty));
    let id = module
        .declare_anonymous_function(&sig)
        .map_err(|e| e.to_string())?;
    let mut ctx = module.make_context();
    ctx.func.signature = sig;
    let drop_str = module.declare_func_in_func(rt.str_drop, &mut ctx.func);
    let drop_list = module.declare_func_in_func(rt.list_drop, &mut ctx.func);
    let drop_str_list = module.declare_func_in_func(rt.list_drop_str, &mut ctx.func);
    let mut builder_ctx = FunctionBuilderContext::new();
    let mut builder = FunctionBuilder::new(&mut ctx.func, &mut builder_ctx);
    let entry = builder.create_block();
    builder.append_block_params_for_function_params(entry);
    builder.switch_to_block(entry);
    let payload = builder.block_params(entry)[0];
    for (index, elem) in elems.iter().enumerate() {
        let drop = match elem {
            Ty::Str => drop_str,
            Ty::List(e) if **e == Ty::Str => drop_str_list,
            Ty::List(_) => drop_list,
            _ => continue,
        };
        let child = builder
            .ins()
            .load(ptr_ty, MemFlags::new(), payload, (index * 8) as i32);
        builder.ins().call(drop, &[child]);
    }
    builder.ins().return_(&[]);
    builder.seal_all_blocks();
    builder.finalize();
    module
        .define_function(id, &mut ctx)
        .map_err(|e| e.to_string())?;
    Ok(id)
}

/// A record field that holds another record by value-less reference: a non-generic struct
/// other than the record itself.
fn nested_record<'a>(meta: &ProgramMeta<'a>, ty: &Ty, owner: &str) -> Option<&'a HirStruct> {
    match ty {
        Ty::Named { name, args } if args.is_empty() && name != owner => meta.struct_def(ty),
        _ => None,
    }
}

/// A record the native path builds, reads and releases: no type parameters, and every field a
/// value, a `str`, an optional reference to the record itself, or another such record.
/// `depth` bounds the nesting so mutually nested records are rejected.
pub(super) fn native_record(meta: &ProgramMeta<'_>, def: &HirStruct, depth: usize) -> bool {
    depth < 8
        && def.generic_params.is_empty()
        && def.fields.iter().all(|f| {
            matches!(
                f.ty,
                Ty::I64 | Ty::F64 | Ty::F32 | Ty::Bool | Ty::Unit | Ty::Str
            ) || word_or_list_field(&f.ty)
                || is_recursive_field(&f.ty, &def.name)
                || nested_record(meta, &f.ty, &def.name)
                    .is_some_and(|child| native_record(meta, child, depth + 1))
        })
}

pub(super) fn compile_record_scanners<M: Module>(
    module: &mut M,
    rt: &RtFuncs,
    meta: &ProgramMeta<'_>,
    def: &HirStruct,
    ptr_ty: Type,
) -> Result<(FuncId, FuncId), String> {
    // Nested records release their own children: their scanners are compiled first.
    let mut nested: HashMap<String, (i64, Option<FuncId>)> = HashMap::new();
    for field in &def.fields {
        if let Some(child) = nested_record(meta, &field.ty, &def.name)
            && !nested.contains_key(&child.name)
        {
            let scan = if child.fields.iter().any(|f| avocet_mir::needs_rc(&f.ty)) {
                Some(compile_record_scanners(module, rt, meta, child, ptr_ty)?.0)
            } else {
                None
            };
            let size = (child.fields.len().max(1) * 8) as i64;
            nested.insert(child.name.clone(), (size, scan));
        }
    }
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
        let drop_list = module.declare_func_in_func(rt.list_drop, &mut ctx.func);
        let drop_str_list = module.declare_func_in_func(rt.list_drop_str, &mut ctx.func);
        let enqueue = module.declare_func_in_func(rt.enqueue_deferred_child, &mut ctx.func);
        let child_scan =
            module.declare_func_in_func(if is_optional { record } else { optional }, &mut ctx.func);
        let nested_refs: HashMap<String, (i64, Option<cranelift_codegen::ir::FuncRef>)> = nested
            .iter()
            .map(|(name, &(size, scan))| {
                let scan = scan.map(|id| module.declare_func_in_func(id, &mut ctx.func));
                (name.clone(), (size, scan))
            })
            .collect();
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
                } else if let Some(strings) = list_field(&field.ty) {
                    let child = builder.ins().load(ptr_ty, MemFlags::new(), payload, offset);
                    let drop = if strings { drop_str_list } else { drop_list };
                    builder.ins().call(drop, &[child]);
                } else if is_recursive_field(&field.ty, &def.name) {
                    queue_child(&mut builder, offset, 16);
                } else if let Some(child_def) = nested_record(meta, &field.ty, &def.name) {
                    let (size, scan) = nested_refs[&child_def.name];
                    let child = builder.ins().load(ptr_ty, MemFlags::new(), payload, offset);
                    let size = builder.ins().iconst(types::I64, size);
                    let align = builder.ins().iconst(types::I64, 8);
                    let scan = match scan {
                        Some(func) => builder.ins().func_addr(ptr_ty, func),
                        None => builder.ins().iconst(ptr_ty, 0),
                    };
                    builder.ins().call(enqueue, &[child, size, align, scan]);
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

/// What a tagged box stores in one payload slot, as far as releasing it is concerned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Payload {
    Scalar,
    Managed(&'static str),
    Str,
    /// A native record (see [`native_record`]), by struct name.
    Record(String),
    /// A leaf enum (see [`leaf_enum`]), by enum name.
    Enum(String),
    /// A list of values (`false`) or of strings (`true`).
    List(bool),
    /// A tuple using the native word layout.
    Tuple(Vec<Ty>),
}

/// A payload a native enum box holds in one slot and its scanner releases: a scalar, a `str`,
/// a list of values or strings, or a native record (`Shape.Circle(In)`).
pub(super) fn boxed_payload(meta: &ProgramMeta<'_>, ty: &Ty) -> bool {
    leaf_payload(ty)
        || list_field(ty).is_some()
        || native_tuple(ty)
        || matches!(ty, Ty::Named { args, .. } if args.is_empty())
            && meta
                .struct_def(ty)
                .is_some_and(|s| native_record(meta, s, 0))
}

/// A payload a native enum box holds in one slot: a scalar or a `str`.
pub(super) fn leaf_payload(ty: &Ty) -> bool {
    matches!(
        ty,
        Ty::I64 | Ty::F64 | Ty::F32 | Ty::Bool | Ty::Unit | Ty::Str
    )
}

/// Whether `ty` is one of the type parameters of `def` (`T` in `Maybe<T>`).
pub(super) fn enum_type_param(def: &avocet_hir::HirEnum, ty: &Ty) -> bool {
    matches!(ty, Ty::Named { name, args } if args.is_empty() && def.generic_params.contains(name))
}

/// An enum whose variants are unit or tuple variants of scalars, `str` and its own type
/// parameters. A generic one is native only in instances that bind each parameter to a
/// scalar or `str` (see [`leaf_enum_instance`]).
pub(super) fn leaf_enum<'a>(meta: &ProgramMeta<'a>, name: &str) -> Option<&'a avocet_hir::HirEnum> {
    let def = meta.enums.get(*meta.enum_by_name.get(name)?)?;
    let leaf = def.variants.iter().all(|v| match &v.kind {
        avocet_hir::HirEnumVariantKind::Unit => true,
        avocet_hir::HirEnumVariantKind::Tuple(tys) => tys
            .iter()
            .all(|t| boxed_payload(meta, t) || enum_type_param(def, t)),
        avocet_hir::HirEnumVariantKind::Struct(_) => false,
    });
    leaf.then_some(def)
}

/// The payload types of each variant of the enum type `ty` (`Maybe<str>`: `[str]` and `[]`),
/// with its type arguments substituted, if every payload is a scalar or a `str`.
pub(super) fn leaf_enum_instance(meta: &ProgramMeta<'_>, ty: &Ty) -> Option<Vec<Vec<Ty>>> {
    let Ty::Named { name, args } = ty else {
        return None;
    };
    let def = leaf_enum(meta, name)?;
    if args.len() != def.generic_params.len() {
        return None;
    }
    let subst: HashMap<String, Ty> = def
        .generic_params
        .iter()
        .cloned()
        .zip(args.iter().cloned())
        .collect();
    def.variants
        .iter()
        .map(|v| match &v.kind {
            avocet_hir::HirEnumVariantKind::Tuple(tys) => {
                let tys: Vec<Ty> = tys.iter().map(|t| t.substitute(&subst)).collect();
                tys.iter().all(|t| boxed_payload(meta, t)).then_some(tys)
            }
            _ => Some(Vec::new()),
        })
        .collect()
}

pub(super) fn payload_kind(meta: &ProgramMeta<'_>, ty: &Ty) -> Option<Payload> {
    if let Some(symbol) = super::jit_values::drop_symbol(ty) {
        return Some(Payload::Managed(symbol));
    }
    match ty {
        Ty::I64 | Ty::F64 | Ty::F32 | Ty::Bool | Ty::Unit => Some(Payload::Scalar),
        Ty::Str => Some(Payload::Str),
        Ty::Optional(inner) if **inner == Ty::Str => {
            Some(Payload::Managed("avocet_optional_str_drop"))
        }
        Ty::Tuple(elems) if native_tuple(ty) => Some(Payload::Tuple(elems.clone())),
        Ty::List(elem) => match elem.as_ref() {
            Ty::I64 | Ty::F64 | Ty::F32 | Ty::Bool => Some(Payload::List(false)),
            Ty::Str => Some(Payload::List(true)),
            _ => None,
        },
        Ty::Named { name, args } if args.is_empty() => {
            if meta
                .struct_def(ty)
                .is_some_and(|s| native_record(meta, s, 0))
            {
                Some(Payload::Record(name.clone()))
            } else {
                leaf_enum_instance(meta, ty).map(|_| Payload::Enum(name.clone()))
            }
        }
        _ => None,
    }
}

/// Tags and payloads of a tagged box type the native path supports: `T?` (`none` is null,
/// `Some` is tag 1), `Result<T, E>` (`Ok` tag 0, `Err` tag 1) and leaf enums (tag = variant
/// index). An optional record keeps its own iterative release path, so it is not listed here.
pub(super) fn tagged_variants(meta: &ProgramMeta<'_>, ty: &Ty) -> Option<Vec<(i64, Vec<Payload>)>> {
    match ty {
        Ty::Optional(inner) => match payload_kind(meta, inner)? {
            Payload::Record(_) => None,
            kind => Some(vec![(1, vec![kind])]),
        },
        Ty::Result { ok, err } => Some(vec![
            (0, vec![payload_kind(meta, ok)?]),
            (1, vec![payload_kind(meta, err)?]),
        ]),
        Ty::Named { .. } if meta.struct_def(ty).is_none() => {
            let variants = leaf_enum_instance(meta, ty)?
                .into_iter()
                .enumerate()
                .map(|(tag, tys)| {
                    let payloads = tys
                        .iter()
                        .map(|t| payload_kind(meta, t))
                        .collect::<Option<Vec<_>>>()?;
                    Some((tag as i64, payloads))
                })
                .collect::<Option<Vec<_>>>()?;
            Some(variants)
        }
        _ => None,
    }
}

/// Byte size of the tagged box `value`, as allocated: `Some`/`Ok`/`Err` use a one-slot box
/// (`avocet_tagged_new1`), an enum variant one slot per payload (`avocet_tagged_alloc`).
/// `value` must be non-null when `is_enum` holds and the variants differ in size.
pub(super) fn emit_tagged_size(
    builder: &mut FunctionBuilder<'_>,
    variants: &[(i64, Vec<Payload>)],
    is_enum: bool,
    value: Value,
) -> Value {
    let size_of = |payloads: &[Payload]| ((1 + payloads.len()) * 8) as i64;
    if !is_enum {
        return builder.ins().iconst(types::I64, 16);
    }
    let first = variants.first().map_or(8, |(_, p)| size_of(p));
    if variants.iter().all(|(_, p)| size_of(p) == first) {
        return builder.ins().iconst(types::I64, first);
    }
    let tag = builder.ins().load(types::I64, MemFlags::new(), value, 0);
    let mut size = builder.ins().iconst(types::I64, first);
    for (variant_tag, payloads) in &variants[1..] {
        let is_variant = builder.ins().icmp_imm(IntCC::Equal, tag, *variant_tag);
        let variant_size = builder.ins().iconst(types::I64, size_of(payloads));
        size = builder.ins().select(is_variant, variant_size, size);
    }
    size
}

/// Compiles the child scanner that releases the heap payloads of a tagged box of type `ty`
/// when the box itself is freed, or returns `None` if no variant stores a heap payload.
pub(super) fn compile_tagged_scanner<M: Module>(
    module: &mut M,
    rt: &RtFuncs,
    meta: &ProgramMeta<'_>,
    ty: &Ty,
    ptr_ty: Type,
) -> Result<Option<FuncId>, String> {
    let variants =
        tagged_variants(meta, ty).ok_or_else(|| format!("unsupported tagged type {ty}"))?;
    if variants
        .iter()
        .all(|(_, payloads)| payloads.iter().all(|p| *p == Payload::Scalar))
    {
        return Ok(None);
    }
    // Scanners for record and enum payloads are compiled first, so this one can refer to them.
    let mut child_scanners: HashMap<String, Option<FuncId>> = HashMap::new();
    let mut tuple_scanners: HashMap<Vec<Ty>, Option<FuncId>> = HashMap::new();
    for payload in variants.iter().flat_map(|(_, p)| p) {
        match payload {
            Payload::Record(name) if !child_scanners.contains_key(name) => {
                let def = &meta.structs[meta.struct_by_name[name]];
                let scanner = if def.fields.iter().any(|f| avocet_mir::needs_rc(&f.ty)) {
                    Some(compile_record_scanners(module, rt, meta, def, ptr_ty)?.0)
                } else {
                    None
                };
                child_scanners.insert(name.clone(), scanner);
            }
            Payload::Enum(name) if !child_scanners.contains_key(name) => {
                let enum_ty = Ty::Named {
                    name: name.clone(),
                    args: Vec::new(),
                };
                let scanner = compile_tagged_scanner(module, rt, meta, &enum_ty, ptr_ty)?;
                child_scanners.insert(name.clone(), scanner);
            }
            Payload::Tuple(elems) if !tuple_scanners.contains_key(elems) => {
                let scanner = if tuple_needs_scanner(elems) {
                    Some(compile_tuple_scanner(module, rt, elems, ptr_ty)?)
                } else {
                    None
                };
                tuple_scanners.insert(elems.clone(), scanner);
            }
            _ => {}
        }
    }

    let mut sig = module.make_signature();
    sig.params.push(AbiParam::new(ptr_ty));
    let id = module
        .declare_anonymous_function(&sig)
        .map_err(|e| e.to_string())?;
    let mut ctx = module.make_context();
    ctx.func.signature = sig;
    let drop_str = module.declare_func_in_func(rt.str_drop, &mut ctx.func);
    let drop_list = module.declare_func_in_func(rt.list_drop, &mut ctx.func);
    let drop_str_list = module.declare_func_in_func(rt.list_drop_str, &mut ctx.func);
    let enqueue = module.declare_func_in_func(rt.enqueue_deferred_child, &mut ctx.func);
    let mut scanner_refs = HashMap::new();
    let mut managed_refs = HashMap::new();
    for (_, payloads) in &variants {
        for payload in payloads {
            if let Payload::Managed(symbol) = payload {
                let index = avocet_rt::core_fn_index(symbol).expect("managed value drop ABI");
                managed_refs.insert(
                    *symbol,
                    module.declare_func_in_func(rt.core[index], &mut ctx.func),
                );
            }
        }
    }
    for (name, scanner) in &child_scanners {
        let scanner = scanner.map(|id| module.declare_func_in_func(id, &mut ctx.func));
        scanner_refs.insert(name.clone(), scanner);
    }
    let tuple_refs: HashMap<_, _> = tuple_scanners
        .into_iter()
        .map(|(elems, scanner)| {
            (
                elems,
                scanner.map(|id| module.declare_func_in_func(id, &mut ctx.func)),
            )
        })
        .collect();
    let mut builder_ctx = FunctionBuilderContext::new();
    let mut builder = FunctionBuilder::new(&mut ctx.func, &mut builder_ctx);
    let entry = builder.create_block();
    builder.append_block_params_for_function_params(entry);
    builder.switch_to_block(entry);
    let payload = builder.block_params(entry)[0];
    let tag = builder.ins().load(types::I64, MemFlags::new(), payload, 0);
    let done = builder.create_block();
    for (variant_tag, payloads) in &variants {
        if payloads.iter().all(|p| *p == Payload::Scalar) {
            continue;
        }
        let body = builder.create_block();
        let next = builder.create_block();
        let is_variant = builder.ins().icmp_imm(IntCC::Equal, tag, *variant_tag);
        builder.ins().brif(is_variant, body, &[], next, &[]);
        builder.switch_to_block(body);
        for (slot, kind) in payloads.iter().enumerate() {
            let offset = ((1 + slot) * 8) as i32;
            let (name, size) = match kind {
                Payload::Scalar => continue,
                Payload::Managed(symbol) => {
                    let child = builder.ins().load(ptr_ty, MemFlags::new(), payload, offset);
                    builder.ins().call(managed_refs[symbol], &[child]);
                    continue;
                }
                Payload::Str => {
                    let child = builder.ins().load(ptr_ty, MemFlags::new(), payload, offset);
                    builder.ins().call(drop_str, &[child]);
                    continue;
                }
                Payload::List(strings) => {
                    let child = builder.ins().load(ptr_ty, MemFlags::new(), payload, offset);
                    let drop = if *strings { drop_str_list } else { drop_list };
                    builder.ins().call(drop, &[child]);
                    continue;
                }
                Payload::Tuple(elems) => {
                    let child = builder.ins().load(ptr_ty, MemFlags::new(), payload, offset);
                    let size = builder.ins().iconst(types::I64, (elems.len() * 8) as i64);
                    let align = builder.ins().iconst(types::I64, 8);
                    let scan = match tuple_refs[elems] {
                        Some(scanner) => builder.ins().func_addr(ptr_ty, scanner),
                        None => builder.ins().iconst(ptr_ty, 0),
                    };
                    builder.ins().call(enqueue, &[child, size, align, scan]);
                    continue;
                }
                Payload::Record(name) => (name, None),
                Payload::Enum(name) => {
                    let enum_ty = Ty::Named {
                        name: name.clone(),
                        args: Vec::new(),
                    };
                    let child_variants = tagged_variants(meta, &enum_ty)
                        .ok_or_else(|| format!("unsupported enum payload {name}"))?;
                    (name, Some(child_variants))
                }
            };
            let child = builder.ins().load(ptr_ty, MemFlags::new(), payload, offset);
            let size = match size {
                Some(child_variants) => {
                    emit_tagged_size(&mut builder, &child_variants, true, child)
                }
                None => builder
                    .ins()
                    .iconst(types::I64, meta.struct_payload_size(name) as i64),
            };
            let align = builder.ins().iconst(types::I64, 8);
            let scan = match scanner_refs[name] {
                Some(scanner) => builder.ins().func_addr(ptr_ty, scanner),
                None => builder.ins().iconst(ptr_ty, 0),
            };
            builder.ins().call(enqueue, &[child, size, align, scan]);
        }
        builder.ins().jump(done, &[]);
        builder.switch_to_block(next);
    }
    builder.ins().jump(done, &[]);
    builder.switch_to_block(done);
    builder.ins().return_(&[]);
    builder.seal_all_blocks();
    builder.finalize();
    module
        .define_function(id, &mut ctx)
        .map_err(|e| e.to_string())?;
    Ok(Some(id))
}
