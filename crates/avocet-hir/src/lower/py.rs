//! RFC-0004 §3 Python FFI type checking (Week 43): `use py "module"` calls projected through
//! `.pyi` stubs, the built-in `py.*` namespace (`py.as_buffer`, `py.eval`, …), `py.Object` /
//! `PyError` methods, and the contextual return typing behind
//! `let mean: f32 = np.mean(arr)?`.
//!
//! Every Python call is fallible: it returns `Result<T, PyError>`, where `T` is the type the
//! runtime converts the Python result into. `T` comes from the stub's return annotation; when the
//! stub is silent (overloads that disagree, `NDArray[...]`, no stub at all) the surrounding
//! context picks it (`let x: f32 = np.mean(a)?`), and otherwise it is a dynamic `py.Object`.

use avocet_diag::{ByteSpan, ErrorCode};
use avocet_ffi::{PY_BUILTIN_MODULE, PY_ERROR, PY_MODULE_PREFIX, PY_OBJECT, PySymbol, PyType};
use avocet_parser as ast;

use super::BodyChecker;
use super::ffi::ffi_ty;
use crate::hir::{HirCallee, HirExpr, HirExprKind};
use crate::ty::Ty;

/// `py.Object`.
pub(crate) fn py_object_ty() -> Ty {
    ffi_ty(PY_OBJECT, Vec::new())
}

/// `PyError`.
pub(crate) fn py_error_ty() -> Ty {
    ffi_ty(PY_ERROR, Vec::new())
}

fn py_result(ok: Ty) -> Ty {
    Ty::Result {
        ok: Box::new(ok),
        err: Box::new(py_error_ty()),
    }
}

fn is_py_object(ty: &Ty) -> bool {
    matches!(ty, Ty::Named { name, .. } if name == PY_OBJECT)
}

fn is_py_error(ty: &Ty) -> bool {
    matches!(ty, Ty::Named { name, .. } if name == PY_ERROR)
}

/// Avocet type of a projected stub annotation.
fn project_py_type(t: &PyType) -> Ty {
    match t {
        PyType::Float => Ty::F64,
        PyType::Int => Ty::I64,
        PyType::Bool => Ty::Bool,
        PyType::Str => Ty::Str,
        PyType::NoneType => Ty::Unit,
        PyType::List(e) => Ty::List(Box::new(project_py_type(e))),
        PyType::Object(_) => py_object_ty(),
    }
}

fn is_py_scalar(ty: &Ty) -> bool {
    ty.is_numeric() || matches!(ty, Ty::Bool | Ty::Str)
}

/// Types the runtime converts to and from Python objects.
pub(crate) fn is_py_convertible(ty: &Ty) -> bool {
    match ty {
        Ty::Error | Ty::Unit => true,
        Ty::List(inner) => is_py_scalar(inner),
        other => is_py_scalar(other) || is_py_object(other),
    }
}

/// Element types `py.as_buffer` exports zero-copy (PEP 3118 formats `d`, `f`, `q`, `?`, …).
fn is_buffer_elem(ty: &Ty) -> bool {
    ty.is_numeric() || *ty == Ty::Bool
}

fn is_dlpack_list(ty: &Ty) -> bool {
    matches!(ty, Ty::List(inner) if matches!(inner.as_ref(), Ty::F32 | Ty::F64 | Ty::I32 | Ty::I64))
}

/// Whether a stub parameter annotation accepts an Avocet argument of type `ty`.
fn py_param_accepts(param: &PyType, ty: &Ty) -> bool {
    if ty.is_error() || is_py_object(ty) {
        return true;
    }
    match param {
        PyType::Float => ty.is_numeric(),
        PyType::Int => ty.is_int(),
        PyType::Bool => *ty == Ty::Bool,
        PyType::Str => *ty == Ty::Str,
        PyType::NoneType => *ty == Ty::Unit,
        PyType::List(e) => match ty {
            Ty::List(inner) => py_param_accepts(e, inner),
            _ => false,
        },
        PyType::Object(_) => true,
    }
}

/// `T` wanted by the context (`Result<T, PyError>` expected), when it is convertible.
fn wanted_ok(expect: Option<&Ty>) -> Option<Ty> {
    match expect {
        Some(Ty::Result { ok, err }) if is_py_error(err) || err.is_error() => {
            let ok = ok.as_ref().clone();
            (is_py_convertible(&ok) && !ok.is_error()).then_some(ok)
        }
        _ => None,
    }
}

/// Picks the converted result type from the stub projection and the context.
fn py_ret_ty(declared: Option<Ty>, wanted: Option<Ty>) -> Ty {
    match (declared, wanted) {
        (None, Some(w)) => w,
        (None, None) => py_object_ty(),
        (Some(d), Some(w))
            if is_py_object(&d)
                || (d.is_numeric() && w.is_numeric())
                || matches!((&d, &w), (Ty::List(a), Ty::List(b)) if a.is_numeric() && b.is_numeric()) =>
        {
            w
        }
        (Some(d), _) => d,
    }
}

/// Flattens `a.b.c` into `(a, ["b", "c"])`.
pub(super) fn flatten_field_path(expr: &ast::Expr) -> Option<(&ast::Ident, Vec<String>)> {
    match &expr.kind {
        ast::ExprKind::Ident(id) => Some((id, Vec::new())),
        ast::ExprKind::Field { base, field } => {
            let (head, mut rest) = flatten_field_path(base)?;
            rest.push(field.name.clone());
            Some((head, rest))
        }
        _ => None,
    }
}

impl BodyChecker<'_, '_> {
    /// Foreign module path when `head` names a `use py` alias (not shadowed by a local).
    fn py_alias_module(&self, head: &ast::Ident) -> Option<String> {
        if self.lookup_local(&head.name).is_some() {
            return None;
        }
        let (module, _) = self.lowerer.import_aliases.get(&head.name)?;
        module.starts_with(PY_MODULE_PREFIX).then(|| module.clone())
    }

    /// `true` when `head` is the built-in `py` namespace (no local or alias shadows it).
    pub(super) fn is_py_builtin_head(&self, head: &ast::Ident) -> bool {
        head.name == PY_BUILTIN_MODULE
            && self.lookup_local(&head.name).is_none()
            && !self.lowerer.import_aliases.contains_key(PY_BUILTIN_MODULE)
    }

    /// `true` if `expr` is a Python call or attribute read whose result type the context of a
    /// `?` may pick (`let m: f32 = np.mean(a)?`).
    pub(super) fn is_contextual_py_expr(&self, expr: &ast::Expr) -> bool {
        let target = match &expr.kind {
            ast::ExprKind::Call { callee, .. } => callee.as_ref(),
            ast::ExprKind::Field { .. } => expr,
            _ => return false,
        };
        let ast::ExprKind::Field { base, field } = &target.kind else {
            return false;
        };
        let Some((head, rest)) = flatten_field_path(base) else {
            return false;
        };
        if rest.is_empty() && self.is_py_builtin_head(head) {
            return field.name == "eval";
        }
        self.py_alias_module(head).is_some()
    }

    /// `alias.attr` on a `use py` import: a module attribute read (`math.pi`), typed
    /// `Result<T, PyError>` like a call. Returns `None` for other modules.
    pub(super) fn try_check_py_member(
        &mut self,
        module: &str,
        field: &ast::Ident,
        expect_ty: Option<&Ty>,
        span: ByteSpan,
    ) -> Option<HirExpr> {
        if !module.starts_with(PY_MODULE_PREFIX) {
            return None;
        }
        let mod_name = module.trim_start_matches(PY_MODULE_PREFIX).to_string();
        let (has_stub, symbol) = self.py_lookup(&mod_name, &field.name);
        let declared = match &symbol {
            Some(PySymbol::Constant { ty, .. }) => Some(project_py_type(ty)),
            Some(_) => Some(py_object_ty()),
            None => {
                if has_stub {
                    self.emit_py_undefined(&mod_name, &field.name, field.span, "attribute");
                    return Some(HirExpr {
                        kind: HirExprKind::Error,
                        ty: Ty::Error,
                        span,
                    });
                }
                None
            }
        };
        let ok = py_ret_ty(declared, wanted_ok(expect_ty));
        Some(HirExpr {
            kind: HirExprKind::Call {
                callee: HirCallee::ImportedFunction {
                    module: module.to_string(),
                    // Leading `.`: attribute read, not a call (codegen passes `nargs = -1`).
                    name: format!(".{}", field.name),
                    param_muts: Vec::new(),
                },
                args: Vec::new(),
            },
            ty: py_result(ok),
            span,
        })
    }

    /// Looks `path` up in the stubs of `module`: `(stub file exists, symbol)`.
    fn py_lookup(&mut self, module: &str, path: &str) -> (bool, Option<PySymbol>) {
        let Some(stubs) = self.lowerer.py_stubs.as_mut() else {
            return (false, None);
        };
        let has_stub = stubs.file(module).is_some();
        let sym = if has_stub {
            stubs.lookup(module, path)
        } else {
            None
        };
        (has_stub, sym)
    }

    fn emit_py_undefined(&mut self, module: &str, name: &str, span: ByteSpan, what: &str) {
        self.lowerer.emit_error(
            ErrorCode::E4002,
            format!("Undefined Python {what} '{name}' in module '{module}'."),
            span,
            format!("the '{module}' .pyi stub declares no '{name}'"),
        );
    }

    /// Checks one argument passed to Python: convertible types only.
    fn check_py_arg(&mut self, arg: &ast::Expr, hint: Option<&Ty>, ctx: &str) -> HirExpr {
        let checked = self.check_expr(arg, hint);
        if !is_py_convertible(&checked.ty) {
            self.lowerer.emit_error(
                ErrorCode::E4001,
                format!("Type '{}' cannot be passed to Python ({ctx}).", checked.ty),
                checked.span,
                "pass numbers, bool, str, lists of those, or a py.Object",
            );
        }
        checked
    }

    /// `alias.path(args)` on a `use py "module"` import.
    pub(super) fn check_py_call(
        &mut self,
        module: &str,
        path: &str,
        name_span: ByteSpan,
        args: &[ast::Expr],
        expect_ty: Option<&Ty>,
        span: ByteSpan,
    ) -> HirExpr {
        let mod_name = module.trim_start_matches(PY_MODULE_PREFIX).to_string();
        let (has_stub, symbol) = self.py_lookup(&mod_name, path);
        let mut lowered = Vec::with_capacity(args.len());
        let declared = match symbol {
            Some(PySymbol::Function(func)) => {
                let (min, max) = (func.min_positional(), func.max_positional());
                if args.len() < min || max.is_some_and(|m| args.len() > m) {
                    let expected = match max {
                        Some(m) if m == min => format!("{m}"),
                        Some(m) => format!("{min} to {m}"),
                        None => format!("at least {min}"),
                    };
                    self.lowerer.emit_error(
                        ErrorCode::E4003,
                        format!(
                            "Python function '{mod_name}.{path}' takes {expected} positional argument(s), found {}.",
                            args.len()
                        ),
                        span,
                        func.overloads
                            .first()
                            .map_or_else(String::new, |o| format!("stub: {}", o.to_py_string())),
                    );
                }
                for (i, arg) in args.iter().enumerate() {
                    let param = func.param_ty(i);
                    let hint = param
                        .as_ref()
                        .map(project_py_type)
                        .filter(|t| !is_py_object(t));
                    let ctx = format!("argument {} to '{mod_name}.{path}'", i + 1);
                    let checked = self.check_py_arg(arg, hint.as_ref(), &ctx);
                    if let Some(p) = &param
                        && is_py_convertible(&checked.ty)
                        && !py_param_accepts(p, &checked.ty)
                    {
                        self.lowerer.emit_error(
                            ErrorCode::E4001,
                            format!(
                                "Argument {} to Python function '{mod_name}.{path}' expects '{}', found '{}'.",
                                i + 1,
                                project_py_type(p),
                                checked.ty
                            ),
                            checked.span,
                            format!("stub parameter type: {}", p.avocet_name()),
                        );
                    }
                    lowered.push(checked);
                }
                Some(project_py_type(&func.ret()))
            }
            Some(PySymbol::Module(sub)) => {
                self.lowerer.emit_error(
                    ErrorCode::E4008,
                    format!("'{mod_name}.{path}' is a module ('{sub}'), not a callable."),
                    name_span,
                    "call a function inside it",
                );
                None
            }
            other => {
                if other.is_none() && has_stub {
                    self.emit_py_undefined(&mod_name, path, name_span, "function");
                }
                // Classes construct objects; unstubbed modules are checked dynamically.
                for (i, arg) in args.iter().enumerate() {
                    let ctx = format!("argument {} to '{mod_name}.{path}'", i + 1);
                    lowered.push(self.check_py_arg(arg, None, &ctx));
                }
                matches!(other, Some(PySymbol::Class(_))).then(py_object_ty)
            }
        };
        let ok = py_ret_ty(declared, wanted_ok(expect_ty));
        HirExpr {
            kind: HirExprKind::Call {
                callee: HirCallee::ImportedFunction {
                    module: module.to_string(),
                    name: path.to_string(),
                    param_muts: vec![false; lowered.len()],
                },
                args: lowered,
            },
            ty: py_result(ok),
            span,
        }
    }

    /// Built-in `py.*` namespace.
    pub(super) fn check_py_builtin_call(
        &mut self,
        field: &ast::Ident,
        args: &[ast::Expr],
        expect_ty: Option<&Ty>,
        span: ByteSpan,
    ) -> HirExpr {
        let arity = |this: &mut Self, n: usize| {
            if args.len() != n {
                this.lowerer.emit_error(
                    ErrorCode::E4003,
                    format!(
                        "'py.{}' expects {n} argument(s), found {}.",
                        field.name,
                        args.len()
                    ),
                    span,
                    format!("expected {n} argument(s)"),
                );
            }
        };
        let mut lowered = Vec::new();
        let ret = match field.name.as_str() {
            "as_buffer" | "as_writable_buffer" => {
                arity(self, 1);
                for a in args {
                    let checked = self.check_expr(a, None);
                    let ok = match &checked.ty {
                        Ty::List(inner) => is_buffer_elem(inner),
                        Ty::Error => true,
                        _ => false,
                    };
                    if !ok {
                        self.lowerer.emit_error(
                            ErrorCode::E4001,
                            format!(
                                "'py.{}' {} numeric lists, found '{}'.",
                                field.name,
                                if field.name == "as_buffer" {
                                    "shares"
                                } else {
                                    "copies"
                                },
                                checked.ty
                            ),
                            checked.span,
                            "expected [f64], [f32], [i64], [i32], [u8], [bool], …",
                        );
                    }
                    lowered.push(checked);
                }
                py_result(py_object_ty())
            }
            "to_dlpack" | "from_dlpack" | "dlpack_to_list" => {
                arity(self, 1);
                let name = field.name.as_str();
                for arg in args {
                    let checked = self.check_expr(arg, None);
                    let valid = if name == "to_dlpack" {
                        is_dlpack_list(&checked.ty)
                    } else {
                        is_py_object(&checked.ty)
                    };
                    if !valid && !checked.ty.is_error() {
                        self.lowerer.emit_error(
                            ErrorCode::E4001,
                            format!("'py.{name}' cannot accept '{}'.", checked.ty),
                            checked.span,
                            if name == "to_dlpack" {
                                "expected [f32], [f64], [i32], or [i64]"
                            } else {
                                "expected py.Object"
                            },
                        );
                    }
                    lowered.push(checked);
                }
                if name == "dlpack_to_list" {
                    let list = wanted_ok(expect_ty).unwrap_or_else(|| Ty::List(Box::new(Ty::F32)));
                    if !is_dlpack_list(&list) {
                        self.lowerer.emit_error(
                            ErrorCode::E4001,
                            "Unsupported DLPack output type.",
                            span,
                            "expected Result with [f32], [f64], [i32], or [i64]",
                        );
                    }
                    py_result(list)
                } else {
                    py_result(py_object_ty())
                }
            }
            // `py.eval(src)`: evaluates a Python expression (result typed by context).
            "eval" => {
                arity(self, 1);
                for a in args {
                    let checked = self.check_expr(a, Some(&Ty::Str));
                    self.expect_assignable(
                        &Ty::Str,
                        &checked.ty,
                        checked.span,
                        "argument to 'py.eval'",
                    );
                    lowered.push(checked);
                }
                py_result(py_ret_ty(None, wanted_ok(expect_ty)))
            }
            "available" | "free_threaded" => {
                arity(self, 0);
                Ty::Bool
            }
            "version" => {
                arity(self, 0);
                Ty::Str
            }
            other => {
                self.lowerer.emit_error(
                    ErrorCode::E4008,
                    format!("Unknown function 'py.{other}' in the built-in 'py' namespace."),
                    field.span,
                    "available: py.as_buffer, py.as_writable_buffer, py.to_dlpack, py.from_dlpack, py.dlpack_to_list, py.eval, py.available, py.free_threaded, py.version",
                );
                for a in args {
                    lowered.push(self.check_expr(a, None));
                }
                Ty::Error
            }
        };
        HirExpr {
            kind: HirExprKind::Call {
                callee: HirCallee::ImportedFunction {
                    module: PY_BUILTIN_MODULE.to_string(),
                    name: field.name.clone(),
                    param_muts: vec![false; lowered.len()],
                },
                args: lowered,
            },
            ty: ret,
            span,
        }
    }
}

/// `py.Object` and `PyError` methods: `(params, ret, is_mut_self)`.
pub(super) fn py_method_sig(recv: &Ty, method: &str) -> Option<(Vec<Ty>, Ty, bool)> {
    if is_py_object(recv) {
        let ret = match method {
            "attr" => return Some((vec![Ty::Str], py_result(py_object_ty()), false)),
            "to_f64" => Ty::F64,
            "to_f32" => Ty::F32,
            "to_i64" => Ty::I64,
            "to_bool" => Ty::Bool,
            "to_str" => Ty::Str,
            "to_f64_list" => Ty::List(Box::new(Ty::F64)),
            "to_i64_list" => Ty::List(Box::new(Ty::I64)),
            "len" => Ty::I64,
            _ => return None,
        };
        return Some((Vec::new(), py_result(ret), false));
    }
    if is_py_error(recv) && matches!(method, "message" | "type_name") {
        return Some((Vec::new(), Ty::Str, false));
    }
    None
}
