//! Runtime layout selection and callable adapters for native values.

use avocet_hir::Ty;
use avocet_rt::ValueKind;
use cranelift_codegen::ir::{AbiParam, InstBuilder, Signature, types};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::Module;

use super::{FuncId, RtFuncs, clif_val_ty};

pub(super) fn value_kind(ty: &Ty) -> Option<ValueKind> {
    match ty {
        Ty::Str => Some(ValueKind::String),
        Ty::List(elem) if **elem == Ty::Str => Some(ValueKind::StringList),
        Ty::List(elem) if !avocet_mir::needs_rc(elem) => Some(ValueKind::List),
        Ty::Map { key, value } if map_key(key) && value_kind(value).is_some() => {
            Some(ValueKind::Map)
        }
        Ty::Fn { params, ret }
            if params.iter().all(|ty| value_kind(ty).is_some()) && value_kind(ret).is_some() =>
        {
            Some(ValueKind::Closure)
        }
        Ty::I64 | Ty::Bool | Ty::F64 | Ty::F32 | Ty::Unit => Some(ValueKind::Scalar),
        Ty::Named { name, .. } if name == avocet_ffi::PY_OBJECT => Some(ValueKind::PythonObject),
        Ty::Named { name, .. } if name == avocet_ffi::PY_ERROR => Some(ValueKind::PythonError),
        _ => None,
    }
}

pub(super) fn map_key(ty: &Ty) -> bool {
    matches!(ty, Ty::I64 | Ty::Bool | Ty::Str)
}

pub(super) fn drop_symbol(ty: &Ty) -> Option<&'static str> {
    if ty.named_type_name() == Some(avocet_hir::ty::TENSOR) {
        return Some("avocet_tensor_drop");
    }
    if matches!(ty, Ty::List(row)
        if matches!(row.as_ref(), Ty::List(cell)
            if matches!(cell.as_ref(), Ty::Optional(text) if **text == Ty::Str)))
    {
        return Some("avocet_list_drop_optional_str_lists");
    }
    if ty
        .named_type_name()
        .is_some_and(avocet_hir::ty::is_db_handle)
    {
        return Some("avocet_db_drop");
    }
    if ty
        .named_type_name()
        .is_some_and(avocet_hir::ty::is_network_handle)
    {
        return Some("avocet_net_drop");
    }
    match value_kind(ty)? {
        ValueKind::Map => Some("avocet_map_drop"),
        ValueKind::Closure => Some("avocet_closure_drop"),
        ValueKind::PythonObject => Some("avocet_py_object_drop"),
        ValueKind::PythonError => Some("avocet_py_error_drop"),
        _ => None,
    }
}

pub(super) fn requires_native(cfg: &avocet_mir::MirCfgBody) -> bool {
    use avocet_mir::{MirInst, MirOperand, MirPlace, MirRvalue, TempId};
    // `std.par.map(xs, |x| ...)` keeps its kernel lambda in a temp; every emitter inlines it,
    // so it is not a callable value.
    let mut kernel_lambdas = std::collections::HashSet::new();
    for inst in cfg.blocks.iter().flat_map(|bb| &bb.insts) {
        let (MirInst::Assign { rvalue, .. } | MirInst::Eval { rvalue, .. }) = inst else {
            continue;
        };
        let MirRvalue::Call { callee, args } = rvalue else {
            continue;
        };
        if super::jit_json::runtime_symbol(callee).is_some() || is_native_handle_call(callee) {
            return true;
        }
        if let Some((module, name)) = callee.rsplit_once('.')
            && let Some(index) = avocet_mir::kernel_safety::kernel_arg_index(module, name)
            && let Some(MirOperand::Place(MirPlace::Temp(TempId(id)))) =
                args.get(index).map(|arg| &arg.operand)
        {
            kernel_lambdas.insert(*id);
        }
    }
    fn contains_native_handle(ty: &Ty) -> bool {
        match ty {
            Ty::Named { name, .. } => {
                avocet_hir::ty::is_network_handle(name)
                    || avocet_hir::ty::is_db_handle(name)
                    || name == avocet_hir::ty::TENSOR
            }
            Ty::Result { ok, err } => contains_native_handle(ok) || contains_native_handle(err),
            Ty::List(elem) | Ty::Optional(elem) => contains_native_handle(elem),
            Ty::Tuple(elems) => elems.iter().any(contains_native_handle),
            _ => false,
        }
    }
    let managed =
        |ty: &Ty| matches!(ty, Ty::Map { .. } | Ty::Fn { .. }) || contains_native_handle(ty);
    managed(&cfg.return_type)
        || cfg.locals.iter().any(|local| managed(&local.ty))
        || cfg
            .temps
            .iter()
            .enumerate()
            .any(|(id, temp)| managed(&temp.ty) && !kernel_lambdas.contains(&id))
}

pub(super) fn is_native_handle_call(callee: &str) -> bool {
    ["std.net.", "std.http.", "std.db.", "std.tensor."]
        .iter()
        .any(|prefix| callee.starts_with(prefix))
}

pub(super) fn closure_target(callee: &str) -> Option<&str> {
    callee.strip_prefix("value.__closure$")
}

pub(super) fn from_word(
    b: &mut FunctionBuilder<'_>,
    word: cranelift_codegen::ir::Value,
    ty: &Ty,
) -> cranelift_codegen::ir::Value {
    use cranelift_codegen::ir::MemFlags;
    match ty {
        Ty::F64 => b.ins().bitcast(types::F64, MemFlags::new(), word),
        Ty::F32 => {
            let word = b.ins().ireduce(types::I32, word);
            b.ins().bitcast(types::F32, MemFlags::new(), word)
        }
        _ => word,
    }
}

pub(super) fn coerce_float(
    b: &mut FunctionBuilder<'_>,
    value: cranelift_codegen::ir::Value,
    ty: &Ty,
) -> cranelift_codegen::ir::Value {
    match (b.func.dfg.value_type(value), ty) {
        (types::F64, Ty::F32) => b.ins().fdemote(types::F32, value),
        (types::F32, Ty::F64) => b.ins().fpromote(types::F64, value),
        _ => value,
    }
}

pub(super) fn signature(mut sig: Signature, params: &[Ty], ret: &Ty) -> Signature {
    sig.params.push(AbiParam::new(types::I64));
    sig.params
        .extend(params.iter().map(|ty| AbiParam::new(clif_val_ty(ty))));
    sig.returns.push(AbiParam::new(clif_val_ty(ret)));
    sig
}

pub(super) fn compile_adapter<M: Module>(
    module: &mut M,
    rt: &RtFuncs,
    target: FuncId,
    ty: &Ty,
    captures: &[Ty],
    owned: &[bool],
) -> Result<FuncId, String> {
    let Ty::Fn { params, ret } = ty else {
        return Err("closure constructor must produce a function value".into());
    };
    let mut ctx = module.make_context();
    ctx.func.signature = signature(module.make_signature(), params, ret);
    let id = module
        .declare_anonymous_function(&ctx.func.signature)
        .map_err(|e| e.to_string())?;
    let target = module.declare_func_in_func(target, &mut ctx.func);
    let capture = avocet_rt::core_fn_index("avocet_closure_capture").unwrap();
    let capture = module.declare_func_in_func(rt.core[capture], &mut ctx.func);
    let dup = module.declare_func_in_func(rt.dup, &mut ctx.func);
    let mut fctx = FunctionBuilderContext::new();
    let mut b = FunctionBuilder::new(&mut ctx.func, &mut fctx);
    let block = b.create_block();
    b.append_block_params_for_function_params(block);
    b.switch_to_block(block);
    let values = b.block_params(block);
    let closure = values[0];
    let mut args = values[1..].to_vec();
    for (&arg, &owned) in args.iter().zip(owned) {
        if owned {
            b.ins().call(dup, &[arg]);
        }
    }
    for (index, ty) in captures.iter().enumerate() {
        let index = b.ins().iconst(types::I64, index as i64);
        let call = b.ins().call(capture, &[closure, index]);
        let word = b.inst_results(call)[0];
        args.push(from_word(&mut b, word, ty));
    }
    let call = b.ins().call(target, &args);
    let result = b.inst_results(call)[0];
    b.ins().return_(&[result]);
    b.seal_all_blocks();
    b.finalize();
    module
        .define_function(id, &mut ctx)
        .map_err(|e| e.to_string())?;
    Ok(id)
}
