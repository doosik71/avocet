use super::{
    AbiParam, AssignOp, BinaryOp, FuncId, FunctionBuilder, FunctionBuilderContext, HirStruct,
    InstBuilder, MemFlags, MirFn, MirInst, MirOperand, MirPlace, MirRvalue, MirTerminator, Module,
    ProgramMeta, RtFuncs, StackSlotData, StackSlotKind, Ty, Type, Value, target_type_name, types,
};
use std::collections::HashSet;

/// Restricts general CFG emission to operations with complete native and ownership semantics.
/// The analysed CFG still contains placeholders for calls, pattern bindings and contracts.
pub(super) fn use_owned_cfg_path(f: &MirFn, meta: &ProgramMeta<'_>) -> bool {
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
            MirPlace::Index { base, index } => {
                simple_place(base) && matches!(**index, MirOperand::ConstInt(_))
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
    if !f.contracts.is_empty()
        || f.sig.is_async
        || !scalar(&cfg.return_type)
        || f.sig.params.iter().any(|p| p.is_mut || !scalar(&p.ty))
        || cfg.locals.iter().any(|l| !supported_ty(&l.ty))
        || cfg.temps.iter().any(|t| !supported_ty(&t.ty))
        || !cfg.temps.iter().any(|t| !scalar(&t.ty))
    {
        return false;
    }

    // Stack slots are reused on each loop iteration. Until the escape pass proves that
    // different iterations cannot retain aliases, emit these sites in single-block bodies only.
    let allow_stack = cfg.blocks.len() == 1;
    let mut owned_definitions = HashSet::new();
    let struct_supported = |name: &str, fields: &[(String, MirOperand)]| {
        meta.struct_by_name.get(name).is_some_and(|&id| {
            fields.len() == meta.structs[id].fields.len()
                && fields.iter().all(|(_, op)| op_supported(op))
        })
    };
    cfg.blocks.iter().all(|bb| {
        bb.insts.iter().all(|inst| match inst {
            MirInst::StorageLive { .. } | MirInst::StorageDead { .. } => true,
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
                        scalar(&ty)
                            || owned_definitions.insert(place.to_string())
                            || matches!(ty, Ty::Optional(_))
                                && matches!(place, MirPlace::Local { .. })
                                && matches!(
                                    rvalue,
                                    MirRvalue::Use(
                                        MirOperand::Place(MirPlace::Temp(_))
                                            | MirOperand::ConstNone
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
            _ => false,
        }) && match &bb.terminator {
            MirTerminator::Goto { .. } | MirTerminator::Unreachable => true,
            MirTerminator::Return { value } => value.as_ref().is_none_or(op_supported),
            MirTerminator::SwitchBool { cond, .. } => op_supported(cond),
            _ => false,
        }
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
