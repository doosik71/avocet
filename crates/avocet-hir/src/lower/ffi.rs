//! RFC-0004 FFI type checking: `use c` / `use py` imports, the built-in `ffi.*` namespace
//! (`ffi.Ptr<T>`, `ffi.View<T>`, `ffi.PinGuard<T>`, `ffi.CStr`, `ffi.addr_of`, `ffi.c_str_view`,
//! `ffi.pin`, `ffi.is_null`), foreign C call projection, and diverging `return` expressions.
//!
//! Safety rules are deliberately *not* reported here: E6010 (view escape), E6022 (unchecked
//! null pointer) and W6030 (missing `defer` release) are emitted by the MIR FFI safety pass,
//! so this module defers the corresponding plain `E4001` type mismatches to it.

use std::path::Path;

use avocet_diag::{ByteSpan, ErrorCode};
use avocet_ffi::{
    C_MODULE_PREFIX, CHeader, CType, FFI_BUILTIN_MODULE, FFI_CSTR, FFI_PIN_GUARD, FFI_PTR,
    FFI_VIEW, PY_ERROR, PY_MODULE_PREFIX, PY_OBJECT,
};
use avocet_parser as ast;

use super::{BodyChecker, Lowerer};
use crate::hir::{HirBlock, HirCallee, HirExpr, HirExprKind, HirForeignImport, HirUse};
use crate::ty::Ty;

/// Builds a built-in `ffi.*` named type.
pub(crate) fn ffi_ty(name: &str, args: Vec<Ty>) -> Ty {
    Ty::Named {
        name: name.to_string(),
        args,
    }
}

fn is_named(ty: &Ty, name: &str) -> bool {
    matches!(ty, Ty::Named { name: n, .. } if n == name)
}

/// `ffi.Ptr<T>` (non-null raw pointer).
pub(crate) fn is_ffi_ptr(ty: &Ty) -> bool {
    is_named(ty, FFI_PTR)
}

/// `ffi.Ptr<T>?` (nullable raw pointer that must be checked with `?` / `??`).
pub(crate) fn is_nullable_ffi_ptr(ty: &Ty) -> bool {
    matches!(ty, Ty::Optional(inner) if is_ffi_ptr(inner))
}

/// Replaces every `ffi.View<T>` inside `ty` by `T` (used to defer escape mismatches to E6010).
pub(crate) fn strip_ffi_views(ty: &Ty) -> Ty {
    match ty {
        Ty::Named { name, args } if name == FFI_VIEW && args.len() == 1 => {
            strip_ffi_views(&args[0])
        }
        Ty::Named { name, args } => Ty::Named {
            name: name.clone(),
            args: args.iter().map(strip_ffi_views).collect(),
        },
        Ty::Optional(inner) => Ty::Optional(Box::new(strip_ffi_views(inner))),
        Ty::List(inner) => Ty::List(Box::new(strip_ffi_views(inner))),
        Ty::Result { ok, err } => Ty::Result {
            ok: Box::new(strip_ffi_views(ok)),
            err: Box::new(strip_ffi_views(err)),
        },
        Ty::Tuple(elems) => Ty::Tuple(elems.iter().map(strip_ffi_views).collect()),
        other => other.clone(),
    }
}

/// Returns `true` if a value of type `ty` can be handed to a C pointer parameter without
/// copying: raw pointers (nullable allowed — C decides about `NULL`), `ffi.CStr`, views, and
/// contiguous Avocet lists (auto-pinned for the call by the MIR pinning pass).
fn is_c_pointer_compatible(ty: &Ty) -> bool {
    match ty {
        Ty::Error | Ty::List(_) => true,
        // `none` passes C `NULL` (optional out-params such as `sqlite3_prepare_v2`'s `pzTail`).
        Ty::Optional(inner) => is_ffi_ptr(inner) || inner.is_error(),
        Ty::Named { name, .. } => {
            name == FFI_PTR || name == FFI_CSTR || name == FFI_VIEW || name == FFI_PIN_GUARD
        }
        _ => false,
    }
}

/// Projects a scanned C type into its Avocet surface type.
///
/// `T*` returns become `ffi.Ptr<T>?` (C may return `NULL`); `void*` points at opaque bytes
/// (`u8`); C struct/typedef handles live under the import module (`c:sqlite3.h.sqlite3`).
fn project_c_type(module: &str, ct: &CType, is_return: bool) -> Ty {
    match ct {
        CType::Ptr { pointee, .. } => {
            let inner = match pointee.as_ref() {
                CType::Void => Ty::U8,
                other => project_c_type(module, other, false),
            };
            let ptr = ffi_ty(FFI_PTR, vec![inner]);
            if is_return {
                Ty::Optional(Box::new(ptr))
            } else {
                ptr
            }
        }
        CType::Void => Ty::Unit,
        CType::Bool => Ty::Bool,
        CType::Char {
            signed: Some(false),
        } => Ty::U8,
        CType::Char { .. } => Ty::I8,
        CType::Int { bits, signed } => match (bits, signed) {
            (8, true) => Ty::I8,
            (8, false) => Ty::U8,
            (16, true) => Ty::I16,
            (16, false) => Ty::U16,
            (32, true) => Ty::I32,
            (32, false) => Ty::U32,
            (_, true) => Ty::I64,
            (_, false) => Ty::U64,
        },
        CType::Float => Ty::F32,
        CType::Double => Ty::F64,
        CType::Named(n) => Ty::Named {
            name: format!("{module}.{n}"),
            args: Vec::new(),
        },
        CType::Array { .. } | CType::Unknown(_) => Ty::Error,
    }
}

impl Lowerer<'_> {
    pub(crate) fn set_c_include_dirs(&mut self, dirs: Vec<std::path::PathBuf>) {
        self.c_include_dirs = dirs;
    }

    /// Registers a `use c "header.h"` / `use py "module"` import: binds the alias to the
    /// foreign module path and, for C, scans the header next to the importing file (or on
    /// `AVOCET_C_INCLUDE_PATH`) so calls can be type-checked against real prototypes.
    pub(super) fn lower_foreign_use(&mut self, u: &ast::UseDecl, foreign: &ast::ForeignSource) {
        let module = match foreign.lang {
            ast::ForeignLang::C => format!("{C_MODULE_PREFIX}{}", foreign.source),
            ast::ForeignLang::Py => format!("{PY_MODULE_PREFIX}{}", foreign.source),
        };
        let alias_ident = u
            .alias
            .clone()
            .or_else(|| u.path.segments.get(1).cloned())
            .unwrap_or_else(|| ast::Ident {
                name: ast::foreign_default_alias(foreign.lang, &foreign.source),
                span: foreign.source_span,
            });
        let alias = alias_ident.name.clone();
        if let Some((_, prev_span)) = self.import_aliases.get(&alias) {
            self.emit_duplicate(&alias, alias_ident.span, *prev_span);
        } else {
            self.import_aliases
                .insert(alias.clone(), (module.clone(), alias_ident.span));
        }

        let mut resolved_path = None;
        let mut projected_fns = 0;
        if foreign.lang == ast::ForeignLang::C {
            let from_dir = Path::new(self.source.name()).parent();
            if let Some(path) =
                avocet_ffi::resolve_header(&foreign.source, from_dir, &self.c_include_dirs)
                && let Ok(text) = std::fs::read_to_string(&path)
            {
                let header = avocet_ffi::parse_c_header(&text);
                projected_fns = header.functions.len();
                resolved_path = Some(path.to_string_lossy().replace('\\', "/"));
                self.foreign_headers.insert(module.clone(), header);
            }
        } else {
            let mut dirs: Vec<std::path::PathBuf> = Path::new(self.source.name())
                .parent()
                .map(Path::to_path_buf)
                .into_iter()
                .collect();
            dirs.extend(self.c_include_dirs.iter().cloned());
            let stubs = self
                .py_stubs
                .get_or_insert_with(|| avocet_ffi::PyStubSet::new(dirs));
            if let Some(file) = stubs.file(&foreign.source) {
                projected_fns = file.functions.len();
                resolved_path = Some(file.path.to_string_lossy().replace('\\', "/"));
            }
        }

        self.imports.push(HirUse {
            path: vec![foreign.lang.keyword().to_string(), foreign.source.clone()],
            alias,
            span: u.span,
            foreign: Some(HirForeignImport {
                lang: foreign.lang,
                source: foreign.source.clone(),
                module,
                resolved_path,
                projected_fns,
                link: (foreign.lang == ast::ForeignLang::C)
                    .then(|| avocet_ffi::default_link_library(&foreign.source))
                    .flatten(),
                functions: Vec::new(),
            }),
        });
    }

    /// Copies the C prototypes referenced by calls into their `use c` imports so code
    /// generators declare exactly the symbols the program uses.
    pub(super) fn attach_foreign_functions(&mut self) {
        for import in &mut self.imports {
            if let Some(foreign) = &mut import.foreign
                && let Some(used) = self.foreign_used.get(&foreign.module)
            {
                foreign.functions = used.values().cloned().collect();
            }
        }
    }

    /// Resolves the built-in `ffi.*` type namespace (`ffi.Ptr<T>`, `ffi.View<T>`,
    /// `ffi.PinGuard<T>`, `ffi.CStr`). Returns `None` for non-`ffi` paths.
    pub(super) fn resolve_ffi_type(
        &mut self,
        full_name: &str,
        args: &[Ty],
        span: ByteSpan,
    ) -> Option<Ty> {
        if (full_name == PY_ERROR && !self.struct_map.contains_key(PY_ERROR))
            || full_name == PY_OBJECT
        {
            if !args.is_empty() {
                self.emit_error(
                    ErrorCode::E4003,
                    format!("'{full_name}' takes no type arguments."),
                    span,
                    format!("write '{full_name}'"),
                );
            }
            return Some(ffi_ty(full_name, Vec::new()));
        }
        let name = full_name.strip_prefix("ffi.")?;
        let resolved = match name {
            "Ptr" | "View" | "PinGuard" => {
                if args.len() == 1 {
                    ffi_ty(full_name, args.to_vec())
                } else {
                    self.emit_error(
                        ErrorCode::E4003,
                        format!(
                            "'{full_name}' expects exactly 1 type argument, found {}.",
                            args.len()
                        ),
                        span,
                        format!("write '{full_name}<T>'"),
                    );
                    Ty::Error
                }
            }
            "CStr" if args.is_empty() => ffi_ty(FFI_CSTR, Vec::new()),
            _ => {
                self.emit_error(
                    ErrorCode::E4002,
                    format!("Undefined type '{full_name}' in the built-in 'ffi' namespace."),
                    span,
                    "available: ffi.Ptr<T>, ffi.View<T>, ffi.PinGuard<T>, ffi.CStr",
                );
                Ty::Error
            }
        };
        Some(resolved)
    }
}

impl BodyChecker<'_, '_> {
    /// Returns `true` when an `E4001` mismatch is really an FFI safety violation that the MIR
    /// pass reports with a more precise code and patch:
    /// - `ffi.Ptr<T>?` used where `ffi.Ptr<T>` is required → `E6022`
    /// - `ffi.View<T>` returned / stored where an owned `T` is expected → `E6010`
    pub(super) fn ffi_mismatch_deferred(&self, expected: &Ty, actual: &Ty, context: &str) -> bool {
        if is_ffi_ptr(expected) && is_nullable_ffi_ptr(actual) {
            return true;
        }
        let escape_ctx = context.starts_with("return")
            || context.starts_with("field '")
            || matches!(
                context,
                "argument to 'Ok'" | "argument to 'Err'" | "argument to 'Some'"
            );
        escape_ctx
            && strip_ffi_views(actual) != *actual
            && expected.is_assignable_from(&strip_ffi_views(actual))
    }

    /// Type-checks a diverging `return [expr]` in expression position. The resulting block
    /// takes the contextually expected type so `opt ?? return Err(e)` unifies with `T`.
    pub(super) fn check_return_expr(
        &mut self,
        value: Option<&ast::Expr>,
        span: ByteSpan,
        expect_ty: Option<&Ty>,
    ) -> HirExpr {
        let stmt = ast::Stmt::Return(ast::ReturnStmt {
            value: value.cloned(),
            span,
        });
        let hir_stmt = self.check_stmt(&stmt);
        let ty = expect_ty.cloned().unwrap_or(Ty::Error);
        HirExpr {
            kind: HirExprKind::Block(HirBlock {
                stmts: vec![hir_stmt],
                tail_expr: None,
                ty: ty.clone(),
                span,
            }),
            ty,
            span,
        }
    }

    /// Checks calls on the built-in `ffi` namespace and on `use c` / `use py` aliases.
    /// Returns `None` when `base.field(...)` is neither.
    pub(super) fn try_check_ffi_call(
        &mut self,
        base: &ast::Expr,
        field: &ast::Ident,
        args: &[ast::Expr],
        expect_ty: Option<&Ty>,
        span: ByteSpan,
    ) -> Option<HirExpr> {
        let (head, mut segments) = super::py::flatten_field_path(base)?;
        if self.lookup_local(&head.name).is_some() {
            return None;
        }
        if segments.is_empty() && head.name == "ffi" {
            return Some(self.check_ffi_builtin_call(field, args, span));
        }
        if segments.is_empty() && self.is_py_builtin_head(head) {
            return Some(self.check_py_builtin_call(field, args, expect_ty, span));
        }
        let (module, _) = self.lowerer.import_aliases.get(&head.name).cloned()?;
        if module.starts_with(PY_MODULE_PREFIX) {
            segments.push(field.name.clone());
            let path = segments.join(".");
            return Some(self.check_py_call(&module, &path, field.span, args, expect_ty, span));
        }
        if !segments.is_empty() || !avocet_ffi::is_foreign_module(&module) {
            return None;
        }
        Some(self.check_foreign_call(&module, field, args, span))
    }

    fn check_ffi_builtin_call(
        &mut self,
        field: &ast::Ident,
        args: &[ast::Expr],
        span: ByteSpan,
    ) -> HirExpr {
        let lowered: Vec<HirExpr> = args.iter().map(|a| self.check_expr(a, None)).collect();
        let expect_arity = |this: &mut Self, n: usize| {
            if lowered.len() != n {
                this.lowerer.emit_error(
                    ErrorCode::E4003,
                    format!(
                        "'ffi.{}' expects {n} argument(s), found {}.",
                        field.name,
                        lowered.len()
                    ),
                    span,
                    format!("expected {n} argument(s)"),
                );
            }
        };
        let arg_ty = lowered.first().map_or(Ty::Error, |a| a.ty.clone());
        let (ret, param_muts) = match field.name.as_str() {
            // `ffi.addr_of(db)`: C out-parameter (`T**`) aliasing a `mut` local.
            "addr_of" => {
                expect_arity(self, 1);
                (ffi_ty(FFI_PTR, vec![arg_ty]), vec![true])
            }
            // `ffi.c_str_view(p)`: zero-copy `ffi.View<str>` over a NUL-terminated C string.
            "c_str_view" => {
                expect_arity(self, 1);
                if let Some(a) = lowered.first()
                    && !(is_ffi_ptr(&a.ty) || is_nullable_ffi_ptr(&a.ty) || a.ty.is_error())
                {
                    self.expect_assignable(
                        &ffi_ty(FFI_PTR, vec![Ty::I8]),
                        &a.ty,
                        a.span,
                        "argument to 'ffi.c_str_view'",
                    );
                }
                (ffi_ty(FFI_VIEW, vec![Ty::Str]), vec![false])
            }
            // `ffi.pin(buf)`: RFC-0004 rule 4 long-lived pin guard.
            "pin" => {
                expect_arity(self, 1);
                (ffi_ty(FFI_PIN_GUARD, vec![arg_ty]), vec![false])
            }
            // `ffi.is_null(p)`: explicit null test for `ffi.Ptr<T>?`.
            "is_null" => {
                expect_arity(self, 1);
                (Ty::Bool, vec![false])
            }
            other => {
                self.lowerer.emit_error(
                    ErrorCode::E4008,
                    format!("Unknown function 'ffi.{other}' in the built-in 'ffi' namespace."),
                    field.span,
                    "available: ffi.addr_of, ffi.c_str_view, ffi.pin, ffi.is_null",
                );
                (Ty::Error, vec![false; lowered.len()])
            }
        };
        HirExpr {
            kind: HirExprKind::Call {
                callee: HirCallee::ImportedFunction {
                    module: FFI_BUILTIN_MODULE.to_string(),
                    name: field.name.clone(),
                    param_muts,
                },
                args: lowered,
            },
            ty: ret,
            span,
        }
    }

    fn check_foreign_call(
        &mut self,
        module: &str,
        field: &ast::Ident,
        args: &[ast::Expr],
        span: ByteSpan,
    ) -> HirExpr {
        let header: Option<&CHeader> = self.lowerer.foreign_headers.get(module);
        let sig = header.and_then(|h| h.function(&field.name)).cloned();
        let header_known = header.is_some();

        let mut lowered = Vec::with_capacity(args.len());
        let ret = match sig {
            Some(sig) => {
                self.lowerer
                    .foreign_used
                    .entry(module.to_string())
                    .or_default()
                    .insert(sig.name.clone(), sig.clone());
                if sig.is_i64_callback_bridge() && args.len() == 2 {
                    let callback_type = Ty::Fn {
                        params: vec![Ty::I64],
                        ret: Box::new(Ty::I64),
                    };
                    let callback = self.check_expr(&args[0], Some(&callback_type));
                    self.expect_assignable(
                        &callback_type,
                        &callback.ty,
                        callback.span,
                        "C callback",
                    );
                    let value = self.check_expr(&args[1], Some(&Ty::I64));
                    self.expect_assignable(&Ty::I64, &value.ty, value.span, "C callback argument");
                    lowered.extend([callback, value]);
                } else {
                    let arity_ok = if sig.variadic {
                        args.len() >= sig.params.len()
                    } else {
                        args.len() == sig.params.len()
                    };
                    if !arity_ok {
                        self.lowerer.emit_error(
                            ErrorCode::E4003,
                            format!(
                                "C function '{}' expects {}{} argument(s), found {}.",
                                field.name,
                                if sig.variadic { "at least " } else { "" },
                                sig.params.len(),
                                args.len()
                            ),
                            span,
                            format!("C prototype: {}", sig.to_c_string()),
                        );
                    }
                    for (i, arg) in args.iter().enumerate() {
                        let param = sig.params.get(i);
                        let expected = param.map(|p| project_c_type(module, &p.ty, false));
                        let hint = expected.as_ref().filter(|t| !t.is_error());
                        let checked = self.check_expr(arg, hint);
                        if let (Some(p), Some(exp)) = (param, &expected) {
                            if p.ty.is_pointer() {
                                if !is_c_pointer_compatible(&checked.ty) {
                                    let label = if checked.ty == Ty::Str {
                                        "Avocet 'str' is not NUL-terminated; pass 's.as_c_str()'"
                                            .to_string()
                                    } else {
                                        format!("expected a C pointer for '{}'", p.ty.to_c_string())
                                    };
                                    self.lowerer.emit_error(
                                    ErrorCode::E4001,
                                    format!(
                                        "Argument {} to C function '{}' must be a pointer ('{}'), found '{}'.",
                                        i + 1,
                                        field.name,
                                        p.ty.to_c_string(),
                                        checked.ty
                                    ),
                                    checked.span,
                                    label,
                                );
                                }
                            } else if !exp.is_error() {
                                self.expect_assignable(
                                    exp,
                                    &checked.ty,
                                    checked.span,
                                    &format!("argument {} to C function '{}'", i + 1, field.name),
                                );
                            }
                        }
                        lowered.push(checked);
                    }
                }
                project_c_type(module, &sig.ret, true)
            }
            None => {
                if header_known {
                    let header_name = module.trim_start_matches(C_MODULE_PREFIX);
                    self.lowerer.emit_error(
                        ErrorCode::E4002,
                        format!(
                            "Undefined C function '{}' in header '{header_name}'.",
                            field.name
                        ),
                        field.span,
                        format!("'{header_name}' declares no function '{}'", field.name),
                    );
                }
                // Unresolved header or Python module: arguments are checked for internal
                // consistency only; the foreign result stays unchecked until Week 42/43
                // (libclang / `.pyi` stubs) projects real signatures.
                for arg in args {
                    lowered.push(self.check_expr(arg, None));
                }
                Ty::Error
            }
        };
        HirExpr {
            kind: HirExprKind::Call {
                callee: HirCallee::ImportedFunction {
                    module: module.to_string(),
                    name: field.name.clone(),
                    param_muts: vec![false; lowered.len()],
                },
                args: lowered,
            },
            ty: ret,
            span,
        }
    }

    /// Built-in FFI methods: `str.as_c_str()`, `ffi.View<T>.to_owned()` / `.len()`,
    /// and `ffi.PinGuard<T>.release()`. Returns `(params, ret, is_mut_self)`.
    pub(super) fn ffi_method_sig(recv: &Ty, method: &str) -> Option<(Vec<Ty>, Ty, bool)> {
        if let Some(sig) = super::py::py_method_sig(recv, method) {
            return Some(sig);
        }
        match (recv, method) {
            (Ty::Str, "as_c_str") => Some((Vec::new(), ffi_ty(FFI_CSTR, Vec::new()), false)),
            (Ty::Named { name, args }, "to_owned") if name == FFI_VIEW && args.len() == 1 => {
                Some((Vec::new(), args[0].clone(), false))
            }
            (Ty::Named { name, args }, "len") if name == FFI_VIEW && args.len() == 1 => {
                Some((Vec::new(), Ty::I64, false))
            }
            (Ty::Named { name, .. }, "release") if name == FFI_PIN_GUARD => {
                Some((Vec::new(), Ty::Unit, false))
            }
            _ => None,
        }
    }

    /// Finishes a built-in FFI method call whose signature came from [`Self::ffi_method_sig`].
    pub(super) fn finish_ffi_method_call(
        &mut self,
        receiver: HirExpr,
        method: &ast::Ident,
        sig: (Vec<Ty>, Ty, bool),
        args: &[ast::Expr],
        span: ByteSpan,
    ) -> HirExpr {
        let (params, ret, is_mut_self) = sig;
        if args.len() != params.len() {
            self.lowerer.emit_error(
                ErrorCode::E4003,
                format!(
                    "Method '{}' on '{}' expects {} argument(s), found {}.",
                    method.name,
                    receiver.ty,
                    params.len(),
                    args.len()
                ),
                span,
                format!("expected {} argument(s)", params.len()),
            );
        }
        let lowered: Vec<HirExpr> = args
            .iter()
            .enumerate()
            .map(|(i, a)| self.check_expr(a, params.get(i)))
            .collect();
        HirExpr {
            kind: HirExprKind::Call {
                callee: HirCallee::Method {
                    receiver: Box::new(receiver),
                    method: method.name.clone(),
                    is_mut_self,
                    param_muts: vec![false; lowered.len()],
                },
                args: lowered,
            },
            ty: ret,
            span,
        }
    }
}

impl BodyChecker<'_, '_> {
    fn ffi_error_expr(span: ByteSpan) -> HirExpr {
        HirExpr {
            kind: HirExprKind::Error,
            ty: Ty::Error,
            span,
        }
    }

    /// `alias.CONSTANT` on a `use c` import: an object-like `#define` or enumerator from the
    /// header becomes an integer literal (`sqlite.SQLITE_ROW` → `100`). Returns `None` for
    /// non-C modules.
    pub(super) fn try_check_foreign_member(
        &mut self,
        module: &str,
        field: &ast::Ident,
        span: ByteSpan,
    ) -> Option<HirExpr> {
        if !module.starts_with(C_MODULE_PREFIX) {
            return None;
        }
        let header = self.lowerer.foreign_headers.get(module);
        let Some(value) = header.and_then(|h| h.constant(&field.name)) else {
            if header.is_some() {
                let header_name = module.trim_start_matches(C_MODULE_PREFIX);
                self.lowerer.emit_error(
                    ErrorCode::E4002,
                    format!(
                        "Undefined C constant '{}' in header '{header_name}'.",
                        field.name
                    ),
                    field.span,
                    format!(
                        "'{header_name}' has no integer '#define' or enumerator '{}'",
                        field.name
                    ),
                );
            }
            return Some(Self::ffi_error_expr(span));
        };
        let ty = if i32::try_from(value).is_ok() {
            Ty::I32
        } else {
            Ty::I64
        };
        Some(HirExpr {
            kind: HirExprKind::IntLit(value.to_string()),
            ty,
            span,
        })
    }

    /// `p.field` where `p: ffi.Ptr<c:header.h.S>` and `S` has a known `c_layout`: lowers to the
    /// internal `ffi.read_field(p, offset)` load. Returns the base back (`Err`) when the
    /// receiver is not a C struct pointer.
    pub(super) fn ffi_struct_field(
        &mut self,
        base: HirExpr,
        field: &ast::Ident,
        span: ByteSpan,
    ) -> Result<HirExpr, Box<HirExpr>> {
        if is_nullable_ffi_ptr(&base.ty) {
            self.lowerer.emit_error(
                ErrorCode::E4001,
                format!(
                    "Cannot read field '{}' through nullable C pointer '{}'.",
                    field.name, base.ty
                ),
                base.span,
                "unwrap it first: 'let p = ptr ?? return ...'",
            );
            return Ok(Self::ffi_error_expr(span));
        }
        let target = match &base.ty {
            Ty::Named { name, args } if name == FFI_PTR && args.len() == 1 => match &args[0] {
                Ty::Named { name, .. } => name.clone(),
                _ => return Err(Box::new(base)),
            },
            _ => return Err(Box::new(base)),
        };
        let Some((module, sname)) = target.rsplit_once('.') else {
            return Err(Box::new(base));
        };
        if !module.starts_with(C_MODULE_PREFIX) {
            return Err(Box::new(base));
        }
        let Some(header) = self.lowerer.foreign_headers.get(module) else {
            return Err(Box::new(base));
        };
        let header_name = module.trim_start_matches(C_MODULE_PREFIX).to_string();
        let Some(layout) = header.struct_layout(sname).cloned() else {
            self.lowerer.emit_error(
                ErrorCode::E4008,
                format!(
                    "C type '{sname}' from '{header_name}' is opaque; its fields cannot be read."
                ),
                field.span,
                "only structs with a complete c_layout (no bitfields/unions) expose fields",
            );
            return Ok(Self::ffi_error_expr(span));
        };
        let Some(cfield) = layout.field(&field.name).cloned() else {
            let names: Vec<&str> = layout.fields.iter().map(|f| f.name.as_str()).collect();
            self.lowerer.emit_error(
                ErrorCode::E4008,
                format!("Unknown field '{}' on C struct '{sname}'.", field.name),
                field.span,
                format!("fields: {}", names.join(", ")),
            );
            return Ok(Self::ffi_error_expr(span));
        };
        let ty = match &cfield.ty {
            CType::Array { .. } | CType::Named(_) | CType::Unknown(_) | CType::Void => {
                self.lowerer.emit_error(
                    ErrorCode::E4001,
                    format!(
                        "Field '{}' of C struct '{sname}' has aggregate type '{}', which cannot be read by value yet.",
                        field.name,
                        cfield.ty.to_c_string()
                    ),
                    field.span,
                    "read scalar or pointer fields; embedded arrays/structs are not projected",
                );
                return Ok(Self::ffi_error_expr(span));
            }
            // Pointer fields may hold NULL: project like C returns (`ffi.Ptr<T>?`).
            other => project_c_type(module, other, true),
        };
        let offset = HirExpr {
            kind: HirExprKind::IntLit(cfield.offset.to_string()),
            ty: Ty::I64,
            span: field.span,
        };
        Ok(HirExpr {
            kind: HirExprKind::Call {
                callee: HirCallee::ImportedFunction {
                    module: FFI_BUILTIN_MODULE.to_string(),
                    name: "read_field".to_string(),
                    param_muts: vec![false, false],
                },
                args: vec![base, offset],
            },
            ty,
            span,
        })
    }
}
