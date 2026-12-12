//! `std.fs`, `std.path`, `std.time`, `std.env`, `std.io` and `std.process` built-in modules.
//!
//! The functions are called as `std.fs.read_text(p)` or through a `use std.fs` alias
//! (`fs.read_text(p)`) and lower to `HirCallee::ImportedFunction { module: "std.fs", .. }`,
//! which the code generators map to `avocet_rt::sys` entry points.
//!
//! - Fallible file operations return `Result<T, str>`. The error text starts with a stable
//!   kind (`NotFound: `, `PermissionDenied: `, `AlreadyExists: `, ...) followed by the path and
//!   the operating-system message.
//! - Paths use `/` on every platform. `std.path` is lexical: it never touches the disk.
//! - `std.time.Duration` (signed nanoseconds) and `std.time.Instant` (monotonic nanoseconds)
//!   are 64-bit scalars like `std.arena.Id`: no allocation and no reference counting. Durations
//!   support `+`, `-`, `==` and ordering; instants support `==` and ordering.

use avocet_diag::{ByteSpan, ErrorCode};
use avocet_parser as ast;

use super::BodyChecker;
use super::core_methods::{B, edit_distance};
use crate::hir::{HirCallee, HirExpr, HirExprKind, HirStruct, HirStructField, StructId};
use crate::ty::Ty;

pub(crate) const DURATION: &str = "std.time.Duration";
pub(crate) const INSTANT: &str = "std.time.Instant";
pub(super) const IO_ERROR: &str = "std.io.IoError";

pub(super) fn io_error_struct() -> HirStruct {
    HirStruct {
        id: StructId(0),
        is_pub: true,
        name: IO_ERROR.into(),
        generic_params: Vec::new(),
        fields: vec![HirStructField {
            name: "message".into(),
            ty: Ty::Str,
            is_pub: true,
            default: None,
            span: ByteSpan::default(),
        }],
        invariants: Vec::new(),
        span: ByteSpan::default(),
    }
}

pub(super) fn io_error_ty() -> Ty {
    Ty::Named {
        name: IO_ERROR.into(),
        args: Vec::new(),
    }
}

/// Built-in modules handled here.
const MODULES: &[&str] = &[
    "std.fs",
    "std.json",
    "std.net",
    "std.http",
    "std.db",
    "std.tensor",
    "std.path",
    "std.time",
    "std.env",
    "std.io",
    "std.process",
];

pub(crate) fn duration_ty() -> Ty {
    Ty::Named {
        name: DURATION.into(),
        args: Vec::new(),
    }
}

pub(crate) fn instant_ty() -> Ty {
    Ty::Named {
        name: INSTANT.into(),
        args: Vec::new(),
    }
}

/// `std.time.Duration` or `std.time.Instant`.
pub(crate) fn is_time_scalar(ty: &Ty) -> bool {
    matches!(ty, Ty::Named { name, .. } if name == DURATION || name == INSTANT)
}

fn io(ok: Ty) -> Ty {
    Ty::Result {
        ok: Box::new(ok),
        err: Box::new(Ty::Str),
    }
}

fn opt(t: Ty) -> Ty {
    Ty::Optional(Box::new(t))
}

fn strs() -> Ty {
    Ty::List(Box::new(Ty::Str))
}

/// Function names per module, in documentation order.
fn functions(module: &str) -> &'static [&'static str] {
    match module {
        "std.net" => &[
            "connect",
            "connect_tls",
            "listen",
            "listen_tls",
            "accept",
            "address",
            "read",
            "write",
        ],
        "std.http" => &[
            "get_text",
            "get_json",
            "request",
            "request_with_options",
            "listen",
            "listen_tls",
            "accept",
            "address",
            "method",
            "target",
            "body",
            "protocol",
            "respond",
        ],
        "std.db" => &["sqlite", "postgres"],
        "std.fs" => &[
            "read_text",
            "read_text_async",
            "read_lines",
            "write_text",
            "write_text_async",
            "write_new",
            "append_text",
            "exists",
            "is_file",
            "is_dir",
            "create_dir",
            "list_dir",
            "file_size",
            "modified_ms",
            "copy",
            "rename",
            "rename_new",
            "remove_file",
            "remove_dir",
            "remove_dir_all",
            "temp_dir",
            "current_dir",
        ],
        "std.path" => &[
            "join",
            "parent",
            "file_name",
            "stem",
            "extension",
            "with_extension",
            "is_absolute",
            "normalize",
            "components",
            "to_native",
            "separator",
        ],
        "std.time" => &[
            "now", "unix_ms", "sleep", "sec", "ms", "us", "ns", "secs_f64",
        ],
        "std.env" => &["args", "var"],
        "std.io" => &["eprint", "eprintln", "read_line"],
        "std.process" => &["exit"],
        _ => &[],
    }
}

/// Parameter and result types of a built-in module function.
pub(crate) fn signature(module: &str, name: &str) -> Option<(Vec<Ty>, Ty)> {
    let s = || Ty::Str;
    let named = |name: &str| Ty::Named {
        name: name.into(),
        args: vec![],
    };
    let stream = || named("std.net.Stream");
    let listener = || named("std.net.Listener");
    let server = || named("std.http.Server");
    let request = || named("std.http.Request");
    let bytes = || Ty::List(Box::new(Ty::I64));
    Some(match (module, name) {
        ("std.db", "sqlite" | "postgres") => (vec![s(), Ty::I64], io(named("std.db.Pool"))),
        ("std.net", "connect") => (vec![s()], io(stream())),
        ("std.net", "connect_tls") => (vec![s(), s(), s()], io(stream())),
        ("std.net", "listen") => (vec![s()], io(listener())),
        ("std.net", "listen_tls") => (vec![s(), s(), s()], io(listener())),
        ("std.net", "accept") => (vec![listener()], io(stream())),
        ("std.net", "address") => (vec![listener()], io(s())),
        ("std.net", "read") => (vec![stream(), Ty::I64], io(bytes())),
        ("std.net", "write") => (vec![stream(), bytes()], io(Ty::Unit)),
        ("std.http", "get_text") => (vec![s()], io(s())),
        ("std.http", "request") => (vec![s(), s(), s()], io(Ty::Tuple(vec![Ty::I64, s()]))),
        ("std.http", "request_with_options") => (
            vec![s(), s(), s(), s(), Ty::Bool],
            io(Ty::Tuple(vec![Ty::I64, s()])),
        ),
        ("std.http", "listen") => (vec![s()], io(server())),
        ("std.http", "listen_tls") => (vec![s(), s(), s()], io(server())),
        ("std.http", "accept") => (vec![server()], io(request())),
        ("std.http", "address") => (vec![server()], io(s())),
        ("std.http", "method" | "target" | "body" | "protocol") => (vec![request()], s()),
        ("std.http", "respond") => (vec![request(), Ty::I64, s()], io(Ty::Unit)),
        ("std.fs", "read_text" | "read_text_async") => (vec![s()], io(s())),
        ("std.fs", "read_lines") | ("std.fs", "list_dir") => (vec![s()], io(strs())),
        ("std.fs", "write_text")
        | ("std.fs", "write_text_async")
        | ("std.fs", "write_new")
        | ("std.fs", "append_text")
        | ("std.fs", "rename")
        | ("std.fs", "rename_new") => (vec![s(), s()], io(Ty::Unit)),
        ("std.fs", "exists") | ("std.fs", "is_file") | ("std.fs", "is_dir") => {
            (vec![s()], Ty::Bool)
        }
        ("std.fs", "create_dir")
        | ("std.fs", "remove_file")
        | ("std.fs", "remove_dir")
        | ("std.fs", "remove_dir_all") => (vec![s()], io(Ty::Unit)),
        ("std.fs", "file_size") | ("std.fs", "modified_ms") => (vec![s()], io(Ty::I64)),
        ("std.fs", "copy") => (vec![s(), s()], io(Ty::I64)),
        ("std.fs", "temp_dir") => (vec![], s()),
        ("std.fs", "current_dir") => (vec![], io(s())),
        ("std.path", "join") | ("std.path", "with_extension") => (vec![s(), s()], s()),
        ("std.path", "parent")
        | ("std.path", "file_name")
        | ("std.path", "stem")
        | ("std.path", "extension") => (vec![s()], opt(s())),
        ("std.path", "is_absolute") => (vec![s()], Ty::Bool),
        ("std.path", "normalize") | ("std.path", "to_native") => (vec![s()], s()),
        ("std.path", "components") => (vec![s()], strs()),
        ("std.path", "separator") => (vec![], s()),
        ("std.time", "now") => (vec![], instant_ty()),
        ("std.time", "unix_ms") => (vec![], Ty::I64),
        ("std.time", "sleep") => (vec![duration_ty()], Ty::Unit),
        ("std.time", "sec") | ("std.time", "ms") | ("std.time", "us") | ("std.time", "ns") => {
            (vec![Ty::I64], duration_ty())
        }
        ("std.time", "secs_f64") => (vec![Ty::F64], duration_ty()),
        ("std.env", "args") => (vec![], strs()),
        ("std.env", "var") => (vec![s()], opt(s())),
        ("std.io", "eprint") | ("std.io", "eprintln") => (vec![s()], Ty::Unit),
        ("std.io", "read_line") => (
            vec![],
            Ty::Result {
                ok: Box::new(opt(s())),
                err: Box::new(io_error_ty()),
            },
        ),
        ("std.process", "exit") => (vec![Ty::I64], Ty::Unit),
        _ => return None,
    })
}

/// Methods on `Duration` / `Instant` and their signatures.
fn time_method(recv: &str, name: &str) -> Option<(Vec<Ty>, Ty)> {
    Some(match (recv, name) {
        (DURATION, "as_nanos" | "as_micros" | "as_millis" | "as_secs") => (vec![], Ty::I64),
        (DURATION, "as_secs_f64") => (vec![], Ty::F64),
        (DURATION, "mul" | "div") => (vec![Ty::I64], duration_ty()),
        (DURATION, "abs") => (vec![], duration_ty()),
        (DURATION, "to_str") => (vec![], Ty::Str),
        (INSTANT, "elapsed") => (vec![], duration_ty()),
        (INSTANT, "since") => (vec![instant_ty()], duration_ty()),
        (INSTANT, "plus") => (vec![duration_ty()], instant_ty()),
        _ => return None,
    })
}

const DURATION_METHODS: &[&str] = &[
    "as_nanos",
    "as_micros",
    "as_millis",
    "as_secs",
    "as_secs_f64",
    "mul",
    "div",
    "abs",
    "to_str",
];
const INSTANT_METHODS: &[&str] = &["elapsed", "since", "plus"];

fn nearest(name: &str, available: &[&str]) -> Option<String> {
    available
        .iter()
        .map(|m| (edit_distance(name, m), *m))
        .filter(|(d, m)| *d <= 2 && *d < m.len())
        .min_by_key(|(d, _)| *d)
        .map(|(_, m)| m.to_string())
}

impl BodyChecker<'_, '_> {
    pub(super) fn check_db_method(
        &mut self,
        recv: HirExpr,
        method: &ast::Ident,
        args: &[ast::Expr],
        span: ByteSpan,
    ) -> HirExpr {
        let receiver = recv.ty.named_type_name().unwrap();
        if receiver == "std.db.Transaction" && method.name == "insert" {
            return self.check_db_insert(recv, method, args, span);
        }
        let handle = |name: &str| Ty::Named {
            name: name.into(),
            args: vec![],
        };
        let fields = || Ty::List(Box::new(opt(Ty::Str)));
        let query = || (vec![Ty::Str, fields()], io(Ty::List(Box::new(fields()))));
        let (symbol, params, ret) = match (receiver, method.name.as_str()) {
            ("std.db.Pool", "acquire") => ("acquire", vec![], io(handle("std.db.Connection"))),
            ("std.db.Connection", "release") => ("release", vec![], Ty::Unit),
            ("std.db.Connection", "begin") => ("begin", vec![], io(handle("std.db.Transaction"))),
            ("std.db.Connection", "query") => {
                let (params, ret) = query();
                ("conn_query", params, ret)
            }
            ("std.db.Transaction", "query") => {
                let (params, ret) = query();
                ("tx_query", params, ret)
            }
            ("std.db.Transaction", "commit") => ("commit", vec![], io(Ty::Unit)),
            ("std.db.Transaction", "rollback") => ("rollback", vec![], io(Ty::Unit)),
            _ => {
                self.lowerer.emit_error(
                    ErrorCode::E4008,
                    format!("Unknown method '{}' on '{receiver}'.", method.name),
                    method.span,
                    "check the methods supported by this database handle",
                );
                for arg in args {
                    self.check_expr(arg, None);
                }
                return HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                };
            }
        };
        let mut lowered = vec![recv];
        lowered.extend(self.check_args(method, args, &params));
        self.db_runtime_call(symbol, lowered, ret, span)
    }

    fn db_runtime_call(
        &self,
        symbol: &str,
        lowered: Vec<HirExpr>,
        ret: Ty,
        span: ByteSpan,
    ) -> HirExpr {
        HirExpr {
            kind: HirExprKind::Call {
                callee: HirCallee::ImportedFunction {
                    module: "std.db".into(),
                    name: symbol.into(),
                    param_muts: vec![false; lowered.len()],
                },
                args: lowered,
            },
            ty: ret,
            span,
        }
    }

    fn check_db_insert(
        &mut self,
        recv: HirExpr,
        method: &ast::Ident,
        args: &[ast::Expr],
        span: ByteSpan,
    ) -> HirExpr {
        let [table, row] = args else {
            self.check_args(method, args, &[Ty::Str, Ty::Error]);
            return HirExpr {
                kind: HirExprKind::Error,
                ty: Ty::Error,
                span,
            };
        };
        let table = self.check_expr(table, Some(&Ty::Str));
        self.expect_assignable(&Ty::Str, &table.ty, table.span, "table name");
        let ast::ExprKind::MapLit(entries) = &row.kind else {
            self.lowerer.emit_error(
                ErrorCode::E4003,
                "Database insert expects a row literal with string column names.",
                row.span,
                "write a row like {\"email\": email, \"age\": age}",
            );
            return HirExpr {
                kind: HirExprKind::Error,
                ty: Ty::Error,
                span,
            };
        };
        let nullable = opt(Ty::Str);
        let mut columns = Vec::with_capacity(entries.len());
        let mut values = Vec::with_capacity(entries.len());
        for entry in entries {
            if !matches!(entry.key.kind, ast::ExprKind::StringLit(_)) {
                self.lowerer.emit_error(
                    ErrorCode::E4003,
                    "Database insert column names must be string literals.",
                    entry.key.span,
                    "write a quoted column name",
                );
            }
            columns.push(self.check_expr(&entry.key, Some(&Ty::Str)));
            let mut value = self.check_expr(&entry.value, Some(&nullable));
            let value_span = value.span;
            if value.ty.is_numeric() || value.ty == Ty::Bool {
                value = HirExpr {
                    kind: HirExprKind::StringInterp(vec![crate::hir::HirStringPart::Expr {
                        expr: Box::new(value),
                        format_spec: None,
                        span: value_span,
                    }]),
                    ty: Ty::Str,
                    span: value_span,
                };
            }
            self.expect_assignable(&nullable, &value.ty, value_span, "database column value");
            if value.ty == Ty::Str {
                value = HirExpr {
                    kind: HirExprKind::Call {
                        callee: HirCallee::BuiltinSome,
                        args: vec![value],
                    },
                    ty: nullable.clone(),
                    span: value_span,
                };
            }
            values.push(value);
        }
        let list = |items, element| HirExpr {
            kind: HirExprKind::ListLit(items),
            ty: Ty::List(Box::new(element)),
            span: row.span,
        };
        self.db_runtime_call(
            "insert",
            vec![recv, table, list(columns, Ty::Str), list(values, nullable)],
            io(Ty::I64),
            span,
        )
    }

    /// The built-in module (`std.fs`, `std.path`, `std.time`) that `base` names, if any:
    /// `std.fs` itself, or a `use std.fs [as alias]` alias that no local shadows.
    fn std_sys_module(&self, base: &ast::Expr) -> Option<&'static str> {
        let path = match &base.kind {
            ast::ExprKind::Field { base: root, field } => {
                let is_std = matches!(&root.kind, ast::ExprKind::Ident(s)
                    if s.name == "std" && self.lookup_local("std").is_none());
                if !is_std {
                    return None;
                }
                format!("std.{}", field.name)
            }
            ast::ExprKind::Ident(alias) if self.lookup_local(&alias.name).is_none() => {
                self.lowerer.import_aliases.get(&alias.name)?.0.clone()
            }
            _ => return None,
        };
        MODULES.iter().copied().find(|m| *m == path)
    }

    /// Type-checks `std.fs.f(..)` / `fs.f(..)` (and `std.path`, `std.time`). `None` when `base`
    /// is not one of these modules.
    pub(super) fn try_check_std_sys_call(
        &mut self,
        base: &ast::Expr,
        field: &ast::Ident,
        type_args: &[Ty],
        args: &[ast::Expr],
        span: ByteSpan,
    ) -> Option<HirExpr> {
        let module = self.std_sys_module(base)?;
        if module == "std.tensor" {
            return Some(self.check_tensor_constructor(field, type_args, args, span));
        }
        if module == "std.json" || module == "std.http" && field.name == "get_json" {
            return Some(self.check_json_call(module, field, type_args, args, span));
        }
        let Some((params, ret)) = signature(module, &field.name) else {
            let available = functions(module);
            let hint = match nearest(&field.name, available) {
                Some(n) => format!("did you mean '{module}.{n}'?"),
                None => format!("available: {}", available.join(", ")),
            };
            self.lowerer.emit_error(
                ErrorCode::E4002,
                format!("Unknown function '{}' in module '{module}'.", field.name),
                field.span,
                hint,
            );
            for a in args {
                self.check_expr(a, None);
            }
            return Some(HirExpr {
                kind: HirExprKind::Error,
                ty: Ty::Error,
                span,
            });
        };
        if args.len() != params.len() {
            self.lowerer.emit_error(
                ErrorCode::E4003,
                format!(
                    "Function '{module}.{}' expects {} argument(s), found {}.",
                    field.name,
                    params.len(),
                    args.len()
                ),
                field.span,
                format!("expected {} argument(s)", params.len()),
            );
        }
        if module == "std.io" && field.name == "read_line" {
            self.lowerer.uses_io_error = true;
        }
        let lowered: Vec<HirExpr> = args
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let hint = params.get(i);
                let checked = self.check_expr(a, hint);
                if let Some(exp) = hint {
                    self.expect_assignable(exp, &checked.ty, checked.span, "function argument");
                }
                checked
            })
            .collect();
        Some(HirExpr {
            kind: HirExprKind::Call {
                callee: HirCallee::ImportedFunction {
                    module: module.into(),
                    name: field.name.clone(),
                    param_muts: vec![false; lowered.len()],
                },
                args: lowered,
            },
            ty: ret,
            span,
        })
    }

    /// `d.as_millis()`, `t.elapsed()`, ... on `Duration` / `Instant` receivers.
    pub(super) fn check_time_method(
        &mut self,
        recv: HirExpr,
        method: &ast::Ident,
        args: &[ast::Expr],
        span: ByteSpan,
    ) -> HirExpr {
        let recv_name = match &recv.ty {
            Ty::Named { name, .. } if name == DURATION => DURATION,
            _ => INSTANT,
        };
        let b = B { span };
        let Some((params, ret)) = time_method(recv_name, &method.name) else {
            let available = if recv_name == DURATION {
                DURATION_METHODS
            } else {
                INSTANT_METHODS
            };
            let hint = match nearest(&method.name, available) {
                Some(n) => format!("did you mean '{n}'?"),
                None => format!("available methods: {}", available.join(", ")),
            };
            self.lowerer.emit_error(
                ErrorCode::E4008,
                format!("Unknown method '{}' on '{recv_name}'.", method.name),
                method.span,
                hint,
            );
            for a in args {
                self.check_expr(a, None);
            }
            return b.method(recv, &method.name, Vec::new(), Ty::Error);
        };
        let lowered = self.check_args(method, args, &params);
        b.method(recv, &method.name, lowered, ret)
    }
}
