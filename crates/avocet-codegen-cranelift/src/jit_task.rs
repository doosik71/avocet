//! Native callback adapters and capture promotion for structured task scopes.

use super::{
    AbiParam, FuncId, FunctionBuilder, FunctionBuilderContext, InstBuilder, MemFlags, Module,
    ProgramMeta, RtFuncs, StringSource, TrapTable, Ty, Type, Value, types,
};
use avocet_mir::{
    BasicBlock, BlockId, MirCfgBody, MirCfgLocal, MirCfgParam, MirInst, MirPlace, MirTerminator,
    ParamOwnership,
};

pub(super) fn closure_call(callee: &str) -> Option<(&str, &str)> {
    let (kind, target) = callee.strip_prefix("task.__")?.split_once('$')?;
    matches!(kind, "scope" | "spawn" | "timeout").then_some((kind, target))
}

pub(super) fn uses_task_closures(cfg: &MirCfgBody) -> bool {
    cfg.blocks.iter().flat_map(|block| &block.insts).any(|inst| {
        matches!(inst, MirInst::Assign { rvalue: avocet_mir::MirRvalue::Call { callee, .. }, .. }
            | MirInst::Eval { rvalue: avocet_mir::MirRvalue::Call { callee, .. }, .. }
            if closure_call(callee).is_some())
    })
}

/// The timeout error representation: plain text, or the tag of a `Timeout(str)` variant.
pub(super) fn timeout_variant(meta: &ProgramMeta<'_>, result: &Ty) -> Option<Option<i64>> {
    let Ty::Result { err, .. } = result else {
        return Some(None);
    };
    if **err == Ty::Str {
        return Some(None);
    }
    let name = err.named_type_name()?;
    let def = meta.enums.get(*meta.enum_by_name.get(name)?)?;
    def.variants.iter().enumerate().find_map(|(tag, variant)| {
        (variant.name == "Timeout"
            && matches!(&variant.kind,
            avocet_hir::HirEnumVariantKind::Tuple(tys) if tys == &[Ty::Str]))
        .then_some(Some(tag as i64))
    })
}

pub(super) fn promotable(meta: &ProgramMeta<'_>, ty: &Ty, depth: usize) -> bool {
    if !avocet_mir::needs_rc(ty)
        || *ty == Ty::Str
        || ty.named_type_name().is_some_and(|name| {
            avocet_hir::ty::is_network_handle(name)
                || avocet_hir::ty::is_db_handle(name)
                || name == avocet_hir::ty::TENSOR
        })
    {
        return true;
    }
    if let Ty::List(elem) = ty {
        return **elem == Ty::Str || !avocet_mir::needs_rc(elem);
    }
    depth < 8
        && meta.struct_def(ty).is_some_and(|s| {
            s.generic_params.is_empty()
                && s.fields.iter().all(|f| promotable(meta, &f.ty, depth + 1))
        })
}

pub(super) fn promote_capture(
    meta: &ProgramMeta<'_>,
    builder: &mut FunctionBuilder<'_>,
    value: Value,
    ty: &Ty,
    atomic: super::FuncRef,
    strings: super::FuncRef,
    ptr_ty: Type,
) {
    if matches!(ty, Ty::List(elem) if **elem == Ty::Str) {
        let null = builder.ins().iconst(ptr_ty, 0);
        builder.ins().call(strings, &[value, null]);
    } else {
        builder.ins().call(atomic, &[value]);
        if let Some(def) = meta.struct_def(ty) {
            for (i, field) in def
                .fields
                .iter()
                .enumerate()
                .filter(|(_, f)| avocet_mir::needs_rc(&f.ty))
            {
                let child = builder
                    .ins()
                    .load(ptr_ty, MemFlags::new(), value, (i * 8) as i32);
                promote_capture(meta, builder, child, &field.ty, atomic, strings, ptr_ty);
            }
        }
    }
}

/// Both adapters receive the owned heap frame from the task runtime. The callback borrows
/// captures while running on a worker, and the cleanup releases them after the scope joins.
#[allow(clippy::too_many_arguments)]
pub(super) fn compile_adapters<M: Module>(
    module: &mut M,
    target: FuncId,
    result_ty: &Ty,
    captures: &[Ty],
    meta: &ProgramMeta<'_>,
    rt: &RtFuncs,
    traps: &mut TrapTable,
    strings: StringSource<'_>,
    ptr_ty: Type,
) -> Result<(FuncId, FuncId), String> {
    let mut drop_sig = module.make_signature();
    drop_sig
        .params
        .extend((0..captures.len() + 1).map(|_| AbiParam::new(types::I64)));
    drop_sig.returns.push(AbiParam::new(types::I64));
    let drop_captures = module
        .declare_anonymous_function(&drop_sig)
        .map_err(|e| e.to_string())?;
    let params: Vec<_> = std::iter::once(result_ty)
        .chain(captures)
        .enumerate()
        .map(|(i, ty)| MirCfgParam {
            local: avocet_hir::LocalId(i),
            name: format!("capture_{i}"),
            ty: ty.clone(),
            is_mut: false,
            ownership: ParamOwnership::Owned,
        })
        .collect();
    let locals = params
        .iter()
        .map(|param| MirCfgLocal {
            id: param.local,
            name: param.name.clone(),
            ty: param.ty.clone(),
            is_mut: false,
            is_param: true,
            stack_promoted: false,
        })
        .collect();
    let insts = params
        .iter()
        .filter(|p| avocet_mir::needs_rc(&p.ty))
        .map(|p| MirInst::Drop {
            place: MirPlace::Local {
                id: p.local,
                name: p.name.clone(),
            },
            ty: p.ty.clone(),
        })
        .collect();
    let cleanup = MirCfgBody {
        name: "task capture cleanup".into(),
        params,
        locals,
        return_type: Ty::Unit,
        temps: Vec::new(),
        blocks: vec![BasicBlock {
            id: BlockId(0),
            label: "entry".into(),
            insts,
            terminator: MirTerminator::Return { value: None },
        }],
        elided_rc_pairs: 0,
    };
    let mut ctx = module.make_context();
    let mut builder_ctx = FunctionBuilderContext::new();
    super::compile_native_cfg_body(
        module,
        &mut ctx,
        &mut builder_ctx,
        drop_captures,
        &cleanup,
        meta,
        rt,
        traps,
        strings,
        ptr_ty,
        false,
    )?;

    let mut results = Vec::new();
    for (callee, polling) in [(target, true), (drop_captures, false)] {
        ctx.clear();
        ctx.func.signature = module.make_signature();
        ctx.func.signature.params.push(AbiParam::new(ptr_ty));
        if polling {
            ctx.func.signature.returns.push(AbiParam::new(types::I64));
        }
        let adapter = module
            .declare_anonymous_function(&ctx.func.signature)
            .map_err(|e| e.to_string())?;
        let callee = module.declare_func_in_func(callee, &mut ctx.func);
        let take = avocet_rt::core_fn_index("avocet_task_take_trap").unwrap();
        let take = module.declare_func_in_func(rt.core[take], &mut ctx.func);
        let cancel = avocet_rt::core_fn_index("avocet_task_cancel_siblings").unwrap();
        let cancel = module.declare_func_in_func(rt.core[cancel], &mut ctx.func);
        let completed = avocet_rt::core_fn_index("avocet_task_last_run_completed").unwrap();
        let completed = module.declare_func_in_func(rt.core[completed], &mut ctx.func);
        let mut builder = FunctionBuilder::new(&mut ctx.func, &mut builder_ctx);
        let entry = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.switch_to_block(entry);
        let frame = builder.block_params(entry)[0];
        let mut args: Vec<_> = (0..captures.len())
            .map(|index| {
                builder.ins().load(
                    types::I64,
                    MemFlags::new(),
                    frame,
                    super::frame_var_offset(index as u32),
                )
            })
            .collect();
        if !polling {
            let result = builder.ins().load(types::I64, MemFlags::new(), frame, 0);
            args.insert(0, result);
        }
        let call = builder.ins().call(callee, &args);
        if polling {
            let result = builder.inst_results(call)[0];
            let completed = builder.ins().call(completed, &[]);
            let completed = builder.inst_results(completed)[0];
            let trap = builder.ins().call(take, &[]);
            let trap = builder.inst_results(trap)[0];
            builder.ins().store(MemFlags::new(), result, frame, 0);
            builder.ins().store(MemFlags::new(), trap, frame, 8);
            let trapped = builder.ins().icmp_imm(super::IntCC::NotEqual, trap, 0);
            let failed = builder.create_block();
            let done = builder.create_block();
            if matches!(result_ty, Ty::Result { .. }) {
                let inspect = builder.create_block();
                let nonnull = builder.ins().icmp_imm(super::IntCC::NotEqual, result, 0);
                let check = builder.create_block();
                builder.ins().brif(trapped, failed, &[], check, &[]);
                builder.switch_to_block(check);
                builder.ins().brif(nonnull, inspect, &[], done, &[]);
                builder.switch_to_block(inspect);
                let tag = builder.ins().load(types::I64, MemFlags::new(), result, 0);
                let error = builder.ins().icmp_imm(super::IntCC::Equal, tag, 1);
                builder.ins().brif(error, failed, &[], done, &[]);
            } else {
                builder.ins().brif(trapped, failed, &[], done, &[]);
            }
            builder.switch_to_block(failed);
            builder.ins().call(cancel, &[]);
            builder.ins().jump(done, &[]);
            builder.switch_to_block(done);
            let status = builder.ins().iadd_imm(completed, -1);
            builder.ins().return_(&[status]);
        } else {
            builder.ins().return_(&[]);
        }
        builder.seal_all_blocks();
        builder.finalize();
        module
            .define_function(adapter, &mut ctx)
            .map_err(|e| e.to_string())?;
        results.push(adapter);
    }
    Ok((results[0], results[1]))
}
