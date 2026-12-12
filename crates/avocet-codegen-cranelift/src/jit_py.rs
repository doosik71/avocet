//! RFC-0004 §3 Python FFI code generation (Week 43), shared by the JIT and AOT backends.
//!
//! Python calls compile to calls into `avocet-rt`'s CPython glue, which loads `libpython` at
//! run time: native binaries never link against Python, and the JIT needs no symbol loading.
//!
//! - `np.mean(arr)` → each argument is converted with `avocet_py_arg(value, kind)` (kind from
//!   its static Avocet type), the object pointers are spilled to a stack array, and
//!   `avocet_py_call(module, path, args, nargs, ret_kind)` resolves the callable, calls it
//!   with the GIL held, and returns the `Result<T, PyError>` box directly.
//! - `math.pi` (attribute read) is the same call with `nargs = -1`.
//! - `py.as_buffer(xs)` → `avocet_py_as_buffer(list, elem_kind)` (PEP 3118 exporter).
//! - `py.eval(src)` → `builtins.eval(src)`.
//! - `py.Object` / `PyError` methods map to `avocet_py_getattr` / `avocet_py_convert` /
//!   `avocet_py_len` / `avocet_py_err_message` / `avocet_py_err_type`.

use avocet_ffi::{PY_BUILTIN_MODULE, PY_ERROR, PY_MODULE_PREFIX, PY_OBJECT};
use avocet_hir::{HirStruct, Ty};
use avocet_mir::{MirCallArg, MirCfgArg, MirCfgBody, MirExpr, MirInst, MirOperand, MirRvalue};
use avocet_rt::{
    PY_KIND_BOOL, PY_KIND_F32, PY_KIND_F64, PY_KIND_I8, PY_KIND_I16, PY_KIND_I32, PY_KIND_I64,
    PY_KIND_LIST, PY_KIND_OBJECT, PY_KIND_STR, PY_KIND_STRINGIFY, PY_KIND_U8, PY_KIND_U16,
    PY_KIND_U32, PY_KIND_U64, PY_KIND_UNIT,
};
use cranelift_codegen::ir::{InstBuilder, StackSlotData, StackSlotKind, Value, types};

use super::FnTranslator;

/// Adds the runtime element kind before the native CFG widens its narrow integers to words.
pub(super) fn preserve_buffer_element_kinds(
    cfg: &mut MirCfgBody,
    structs: &[HirStruct],
    imported_structs: &[HirStruct],
) {
    let struct_field = |name: &str, field: &str| {
        structs
            .iter()
            .chain(imported_structs)
            .find(|s| s.name == name)?
            .fields
            .iter()
            .find(|f| f.name == field)
            .map(|f| f.ty.clone())
    };
    let mut blocks = std::mem::take(&mut cfg.blocks);
    for inst in blocks.iter_mut().flat_map(|block| &mut block.insts) {
        let (MirInst::Assign { rvalue, .. } | MirInst::Eval { rvalue, .. }) = inst else {
            continue;
        };
        if let MirRvalue::Call { callee, args } = rvalue
            && matches!(callee.as_str(), "py.as_buffer" | "py.as_writable_buffer")
            && let [
                MirCfgArg {
                    operand: MirOperand::Place(place),
                    ..
                },
            ] = args.as_slice()
            && let Some(Ty::List(element)) =
                super::jit_ownership::cfg_place_ty_with(cfg, place, &struct_field)
        {
            args.push(MirCfgArg {
                operand: MirOperand::ConstInt(py_kind(&element).to_string()),
                pass_by_mut: false,
            });
        }
    }
    cfg.blocks = blocks;
}

fn named_is(ty: &Ty, name: &str) -> bool {
    matches!(ty, Ty::Named { name: n, .. } if n == name)
}

/// Runtime conversion kind (`avocet_rt::PY_KIND_*`) of an Avocet type.
pub(super) fn py_kind(ty: &Ty) -> i64 {
    match ty {
        Ty::I64 => PY_KIND_I64,
        Ty::F64 => PY_KIND_F64,
        Ty::F32 => PY_KIND_F32,
        Ty::Bool => PY_KIND_BOOL,
        Ty::Str => PY_KIND_STR,
        Ty::Unit => PY_KIND_UNIT,
        Ty::I32 => PY_KIND_I32,
        Ty::I16 => PY_KIND_I16,
        Ty::I8 => PY_KIND_I8,
        Ty::U8 => PY_KIND_U8,
        Ty::U16 => PY_KIND_U16,
        Ty::U32 => PY_KIND_U32,
        Ty::U64 => PY_KIND_U64,
        Ty::List(inner) => PY_KIND_LIST | (py_kind(inner) & 0xFF),
        _ => PY_KIND_OBJECT,
    }
}

/// `T` of a `Result<T, PyError>` call type.
pub(super) fn result_ok(ty: &Ty) -> &Ty {
    match ty {
        Ty::Result { ok, .. } => ok,
        other => other,
    }
}

pub(super) fn module_call(callee: &str) -> Option<(&str, &str)> {
    if callee == "py.eval" {
        Some(("builtins", "eval"))
    } else {
        callee.strip_prefix("py.__call$")?.split_once('$')
    }
}

pub(super) fn argument_supported(ty: &Ty) -> bool {
    match ty {
        Ty::List(elem) => !matches!(elem.as_ref(), Ty::List(_)) && argument_supported(elem),
        Ty::Named { name, .. } => name == PY_OBJECT,
        _ => matches!(
            ty,
            Ty::I64 | Ty::F64 | Ty::F32 | Ty::Str | Ty::Bool | Ty::Unit
        ),
    }
}

pub(super) fn method(receiver: &Ty, name: &str) -> Option<(&'static str, Option<i64>)> {
    if named_is(receiver, PY_ERROR) {
        return match name {
            ".type_name" => Some(("avocet_py_err_type", None)),
            ".message" => Some(("avocet_py_err_message", None)),
            _ => None,
        };
    }
    if !named_is(receiver, PY_OBJECT) {
        return None;
    }
    let kind = match name {
        ".attr" => return Some(("avocet_py_getattr", None)),
        ".len" => return Some(("avocet_py_len", None)),
        ".to_f64" => PY_KIND_F64,
        ".to_f32" => PY_KIND_F32,
        ".to_i64" => PY_KIND_I64,
        ".to_bool" => PY_KIND_BOOL,
        ".to_str" => PY_KIND_STRINGIFY,
        ".to_f64_list" => PY_KIND_LIST | PY_KIND_F64,
        ".to_i64_list" => PY_KIND_LIST | PY_KIND_I64,
        _ => return None,
    };
    Some(("avocet_py_convert", Some(kind)))
}

impl FnTranslator<'_, '_, '_> {
    fn call1(&mut self, f: cranelift_codegen::ir::FuncRef, args: &[Value]) -> Value {
        let c = self.builder.ins().call(f, args);
        self.builder.inst_results(c)[0]
    }

    /// Converts each argument to a Python object and spills the pointers to a stack array.
    /// Returns `(array address, count)`, or `None` if translation terminated the block.
    fn py_arg_array(&mut self, args: &[MirCallArg]) -> Result<Option<(Value, usize)>, String> {
        let mut objs = Vec::with_capacity(args.len());
        for arg in args {
            let v = self.translate_expr(&arg.expr)?;
            if self.terminated {
                return Ok(None);
            }
            let boxed = self.box_to_i64(v, &arg.expr.ty);
            let kind = self.builder.ins().iconst(types::I64, py_kind(&arg.expr.ty));
            objs.push(self.call1(self.rt.py_arg, &[boxed, kind]));
        }
        let slot = self.builder.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            (8 * objs.len().max(1)) as u32,
            3,
        ));
        for (i, o) in objs.iter().enumerate() {
            self.builder.ins().stack_store(*o, slot, (i * 8) as i32);
        }
        let addr = self.builder.ins().stack_addr(self.ptr_ty, slot, 0);
        let addr = if self.ptr_ty == types::I64 {
            addr
        } else {
            self.builder.ins().uextend(types::I64, addr)
        };
        Ok(Some((addr, objs.len())))
    }

    /// `module.path(args)` (or the attribute read `module.path` when `path` starts with `.`).
    fn translate_py_module_call(
        &mut self,
        module: &str,
        path: &str,
        args: &[MirCallArg],
        ret_ty: &Ty,
    ) -> Result<Value, String> {
        let (attr, attr_only) = match path.strip_prefix('.') {
            Some(a) => (a, true),
            None => (path, false),
        };
        let Some((addr, n)) = self.py_arg_array(args)? else {
            return Ok(Value::from_u32(0));
        };
        let m = self.emit_string_literal(module)?;
        let p = self.emit_string_literal(attr)?;
        let nargs = self
            .builder
            .ins()
            .iconst(types::I64, if attr_only { -1 } else { n as i64 });
        let kind = self
            .builder
            .ins()
            .iconst(types::I64, py_kind(result_ok(ret_ty)));
        Ok(self.call1(self.rt.py_call, &[m, p, addr, nargs, kind]))
    }

    /// Built-in `py.*` functions.
    fn translate_py_builtin(
        &mut self,
        name: &str,
        args: &[MirCallArg],
        ret_ty: &Ty,
    ) -> Result<Value, String> {
        match name {
            "as_buffer" | "as_writable_buffer" | "to_dlpack" | "from_dlpack" | "dlpack_to_list" => {
                let arg = args
                    .first()
                    .ok_or_else(|| format!("'py.{name}' expects one argument"))?;
                let list = self.translate_expr(&arg.expr)?;
                if self.terminated {
                    return Ok(Value::from_u32(0));
                }
                if name == "from_dlpack" {
                    return Ok(self.call1(self.rt.py_from_dlpack, &[list]));
                }
                let (func, ty) = match name {
                    "as_buffer" => (self.rt.py_as_buffer, &arg.expr.ty),
                    "as_writable_buffer" => (self.rt.py_as_writable_buffer, &arg.expr.ty),
                    "to_dlpack" => (self.rt.py_to_dlpack, &arg.expr.ty),
                    _ => (self.rt.py_dlpack_to_list, result_ok(ret_ty)),
                };
                let elem = match ty {
                    Ty::List(inner) => py_kind(inner),
                    _ => PY_KIND_OBJECT,
                };
                let k = self.builder.ins().iconst(types::I64, elem);
                Ok(self.call1(func, &[list, k]))
            }
            "eval" => self.translate_py_module_call("builtins", "eval", args, ret_ty),
            "available" | "free_threaded" => {
                let f = if name == "available" {
                    self.rt.py_available
                } else {
                    self.rt.py_free_threaded
                };
                let b = self.call1(f, &[]);
                Ok(self.builder.ins().uextend(types::I64, b))
            }
            "version" => Ok(self.call1(self.rt.py_version, &[])),
            other => Err(format!(
                "unknown built-in 'py.{other}' in Cranelift codegen"
            )),
        }
    }

    /// Dispatches `ImportedFunction` calls on the `py` namespace and `use py` modules.
    pub(super) fn try_translate_py_call(
        &mut self,
        module: &str,
        name: &str,
        args: &[MirCallArg],
        ret_ty: &Ty,
    ) -> Result<Option<Value>, String> {
        if module == PY_BUILTIN_MODULE {
            return self.translate_py_builtin(name, args, ret_ty).map(Some);
        }
        let Some(py_module) = module.strip_prefix(PY_MODULE_PREFIX) else {
            return Ok(None);
        };
        self.translate_py_module_call(py_module, name, args, ret_ty)
            .map(Some)
    }

    /// `py.Object` / `PyError` methods. Returns `None` for other receivers.
    pub(super) fn try_translate_py_method(
        &mut self,
        receiver: &MirExpr,
        method: &str,
        args: &[MirCallArg],
    ) -> Result<Option<Value>, String> {
        let is_obj = named_is(&receiver.ty, PY_OBJECT);
        let is_err = named_is(&receiver.ty, PY_ERROR);
        if !is_obj && !is_err {
            return Ok(None);
        }
        let recv = self.translate_expr(receiver)?;
        if self.terminated {
            return Ok(Some(Value::from_u32(0)));
        }
        if is_err {
            let f = match method {
                "message" => self.rt.py_err_message,
                "type_name" => self.rt.py_err_type,
                other => return Err(format!("unknown PyError method '{other}'")),
            };
            return Ok(Some(self.call1(f, &[recv])));
        }
        let kind = match method {
            "attr" => {
                let arg = args
                    .first()
                    .ok_or_else(|| "'attr' expects a name".to_string())?;
                let name = self.translate_expr(&arg.expr)?;
                if self.terminated {
                    return Ok(Some(Value::from_u32(0)));
                }
                return Ok(Some(self.call1(self.rt.py_getattr, &[recv, name])));
            }
            "len" => return Ok(Some(self.call1(self.rt.py_len, &[recv]))),
            "to_f64" => PY_KIND_F64,
            "to_f32" => PY_KIND_F32,
            "to_i64" => PY_KIND_I64,
            "to_bool" => PY_KIND_BOOL,
            "to_str" => PY_KIND_STRINGIFY,
            "to_f64_list" => PY_KIND_LIST | PY_KIND_F64,
            "to_i64_list" => PY_KIND_LIST | PY_KIND_I64,
            other => return Err(format!("unknown py.Object method '{other}'")),
        };
        let k = self.builder.ins().iconst(types::I64, kind);
        Ok(Some(self.call1(self.rt.py_convert, &[recv, k])))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_match_the_runtime_contract() {
        assert_eq!(py_kind(&Ty::F64), PY_KIND_F64);
        assert_eq!(
            py_kind(&Ty::List(Box::new(Ty::F32))),
            PY_KIND_LIST | PY_KIND_F32
        );
        assert_eq!(
            py_kind(&Ty::Named {
                name: PY_OBJECT.to_string(),
                args: Vec::new()
            }),
            PY_KIND_OBJECT
        );
        assert_eq!(py_kind(&Ty::Str), PY_KIND_STR);
    }
}
