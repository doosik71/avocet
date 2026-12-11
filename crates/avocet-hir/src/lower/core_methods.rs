//! `std.core` / `std.collections` built-in methods on `str`, `[T]`, numbers and `bool` (Week 49).
//!
//! Every method is type-checked here; an unknown method is `E4008` with the list of available
//! methods and, when the name is a near miss or a common alias (`to_uppercase`, `length`,
//! `sort`), a safe rename patch.
//!
//! Lowering keeps the backends small:
//! - **Runtime methods** (`s.trim()`, `xs.sorted()`, ...) stay a call on the receiver, which the
//!   code generators map to an `avocet-rt` entry point.
//! - **Expanded methods** (`map`, `filter`, `any`, `fold`, `sort_by`, `sum`, `first`, ...) are
//!   rewritten into plain loops over the list, with the closure body inlined. They cost nothing
//!   beyond a hand-written loop and run unchanged on every backend (Cranelift, MLIR, WASM).
//!
//! Closures passed to expanded methods must be closure literals or function names. Because the
//! body is inlined into the caller, `return` and `?` inside it are rejected (`E4015`): they would
//! leave the enclosing function instead of the closure.

use ast::{AssignOp, BinaryOp, UnaryOp};
use avocet_diag::{ByteSpan, Diagnostic, ErrorCode, Patch, SpanRole};
use avocet_parser as ast;

use super::BodyChecker;
use crate::hir::{
    BindingOrigin, HirBlock, HirCallee, HirExpr, HirExprKind, HirMatchArm, HirPattern,
    HirPatternKind, HirStmt, LocalId,
};
use crate::ty::Ty;

/// Methods on `str`, with their parameter types and result.
const STR_METHODS: &[&str] = &[
    "len",
    "is_empty",
    "contains",
    "starts_with",
    "ends_with",
    "find",
    "trim",
    "trim_start",
    "trim_end",
    "to_upper",
    "to_lower",
    "replace",
    "repeat",
    "split",
    "lines",
    "chars",
    "slice",
    "compare",
    "parse_int",
    "parse_float",
    "pad_left",
    "pad_right",
    "clone",
];

const LIST_METHODS: &[&str] = &[
    "len", "is_empty", "push", "get", "first", "last", "contains", "index_of", "reversed", "slice",
    "concat", "sorted", "sort_by", "sum", "min", "max", "join", "map", "filter", "any", "all",
    "count", "find", "fold", "clone",
];

const NUMBER_METHODS: &[&str] = &["to_str", "abs", "min", "max", "clamp", "to_fixed"];

/// Common names from other languages mapped to the Avocet method.
const ALIASES: &[(&str, &str)] = &[
    ("length", "len"),
    ("size", "len"),
    ("count", "len"),
    ("to_uppercase", "to_upper"),
    ("upper", "to_upper"),
    ("toUpperCase", "to_upper"),
    ("to_lowercase", "to_lower"),
    ("lower", "to_lower"),
    ("toLowerCase", "to_lower"),
    ("strip", "trim"),
    ("lstrip", "trim_start"),
    ("rstrip", "trim_end"),
    ("trim_left", "trim_start"),
    ("trim_right", "trim_end"),
    ("startswith", "starts_with"),
    ("endswith", "ends_with"),
    ("index", "find"),
    ("indexOf", "index_of"),
    ("substring", "slice"),
    ("substr", "slice"),
    ("sort", "sorted"),
    ("reverse", "reversed"),
    ("append", "push"),
    ("push_back", "push"),
    ("add", "push"),
    ("forEach", "map"),
    ("reduce", "fold"),
    ("some", "any"),
    ("every", "all"),
    ("includes", "contains"),
    ("parse", "parse_int"),
    ("to_string", "to_str"),
    ("toString", "to_str"),
];

/// A runtime-backed or expanded method with its checked signature.
struct Sig {
    params: Vec<Ty>,
    ret: Ty,
}

fn sig(params: Vec<Ty>, ret: Ty) -> Sig {
    Sig { params, ret }
}

fn opt(t: Ty) -> Ty {
    Ty::Optional(Box::new(t))
}

fn list(t: Ty) -> Ty {
    Ty::List(Box::new(t))
}

pub(super) fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1];
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur.push((prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1));
        }
        prev = cur;
    }
    prev[b.len()]
}

/// Best replacement for an unknown method `name` among `available`.
fn suggest(name: &str, available: &[&str]) -> Option<&'static str> {
    if let Some((_, to)) = ALIASES
        .iter()
        .find(|(from, to)| *from == name && available.contains(to))
    {
        return Some(to);
    }
    let lower = name.to_ascii_lowercase();
    ALIASES
        .iter()
        .map(|(_, to)| *to)
        .chain(
            STR_METHODS
                .iter()
                .chain(LIST_METHODS)
                .chain(NUMBER_METHODS)
                .copied(),
        )
        .filter(|m| available.contains(m))
        .map(|m| (edit_distance(&lower, m), m))
        .filter(|(d, m)| *d <= 2 && *d < m.len())
        .min_by_key(|(d, _)| *d)
        .map(|(_, m)| m)
}

/// Does `ty` support `==` in generated code?
fn is_equatable(ty: &Ty) -> bool {
    ty.is_numeric()
        || matches!(ty, Ty::Bool | Ty::Str | Ty::Error)
        || matches!(ty, Ty::Named { name, .. } if name == "std.arena.Id")
}

/// Does `ty` support `<` (directly, or through `compare` for strings)?
fn is_ordered(ty: &Ty) -> bool {
    ty.is_numeric() || matches!(ty, Ty::Str | Ty::Error)
}

/// Runtime sort routine for `xs.sorted()`.
fn sorted_kind(elem: &Ty) -> Option<&'static str> {
    match elem {
        Ty::U64 => Some("__sorted_u64"),
        t if t.is_int() => Some("__sorted_i64"),
        Ty::Bool => Some("__sorted_i64"),
        Ty::F64 => Some("__sorted_f64"),
        Ty::F32 => Some("__sorted_f32"),
        Ty::Str => Some("__sorted_str"),
        _ => None,
    }
}

/// Small HIR builder bound to one call's span.
#[derive(Copy, Clone)]
pub(super) struct B {
    pub(super) span: ByteSpan,
}

impl B {
    fn e(self, kind: HirExprKind, ty: Ty) -> HirExpr {
        HirExpr {
            kind,
            ty,
            span: self.span,
        }
    }
    fn local(self, id: LocalId, ty: &Ty) -> HirExpr {
        self.e(HirExprKind::Local(id), ty.clone())
    }
    fn int(self, n: i64) -> HirExpr {
        self.e(HirExprKind::IntLit(n.to_string()), Ty::I64)
    }
    fn zero_of(self, ty: &Ty) -> HirExpr {
        if ty.is_float() {
            self.e(HirExprKind::FloatLit("0.0".into()), ty.clone())
        } else {
            self.e(HirExprKind::IntLit("0".into()), ty.clone())
        }
    }
    fn bin(self, op: BinaryOp, l: HirExpr, r: HirExpr, ty: Ty) -> HirExpr {
        self.e(
            HirExprKind::Binary {
                op,
                left: Box::new(l),
                right: Box::new(r),
            },
            ty,
        )
    }
    fn not(self, v: HirExpr) -> HirExpr {
        self.e(
            HirExprKind::Unary {
                op: UnaryOp::Not,
                operand: Box::new(v),
            },
            Ty::Bool,
        )
    }
    fn len(self, list: HirExpr) -> HirExpr {
        self.e(
            HirExprKind::Field {
                base: Box::new(list),
                field: "len".into(),
                field_span: self.span,
            },
            Ty::I64,
        )
    }
    fn index(self, list: HirExpr, idx: HirExpr, elem: &Ty) -> HirExpr {
        self.e(
            HirExprKind::Index {
                base: Box::new(list),
                index: Box::new(idx),
            },
            elem.clone(),
        )
    }
    /// A built-in method call on `recv`, in the `Dynamic(Field)` shape the backends dispatch on.
    pub(super) fn method(self, recv: HirExpr, name: &str, args: Vec<HirExpr>, ret: Ty) -> HirExpr {
        let callee = self.e(
            HirExprKind::Field {
                base: Box::new(recv),
                field: name.into(),
                field_span: self.span,
            },
            Ty::Error,
        );
        self.e(
            HirExprKind::Call {
                callee: HirCallee::Dynamic(Box::new(callee)),
                args,
            },
            ret,
        )
    }
    fn some(self, v: HirExpr) -> HirExpr {
        let ty = opt(v.ty.clone());
        self.e(
            HirExprKind::Call {
                callee: HirCallee::BuiltinSome,
                args: vec![v],
            },
            ty,
        )
    }
    fn none(self, ty: Ty) -> HirExpr {
        self.e(HirExprKind::NoneLit, ty)
    }
    fn let_(self, id: LocalId, value: HirExpr) -> HirStmt {
        HirStmt::Let {
            local_id: id,
            value,
            span: self.span,
        }
    }
    fn set(self, id: LocalId, ty: &Ty, op: AssignOp, value: HirExpr) -> HirStmt {
        HirStmt::Assign {
            target: self.local(id, ty),
            op,
            value,
            span: self.span,
        }
    }
    fn set_index(self, list: HirExpr, idx: HirExpr, elem: &Ty, value: HirExpr) -> HirStmt {
        HirStmt::Assign {
            target: self.index(list, idx, elem),
            op: AssignOp::Assign,
            value,
            span: self.span,
        }
    }
    fn incr(self, id: LocalId) -> HirStmt {
        self.set(id, &Ty::I64, AssignOp::AddAssign, self.int(1))
    }
    fn expr(self, e: HirExpr) -> HirStmt {
        HirStmt::Expr(e)
    }
    fn block(self, stmts: Vec<HirStmt>, tail: Option<HirExpr>) -> HirBlock {
        let ty = tail.as_ref().map_or(Ty::Unit, |t| t.ty.clone());
        HirBlock {
            stmts,
            tail_expr: tail.map(Box::new),
            ty,
            span: self.span,
        }
    }
    fn block_expr(self, stmts: Vec<HirStmt>, tail: HirExpr) -> HirExpr {
        let ty = tail.ty.clone();
        self.e(HirExprKind::Block(self.block(stmts, Some(tail))), ty)
    }
    fn while_(self, cond: HirExpr, body: Vec<HirStmt>) -> HirStmt {
        HirStmt::While {
            condition: cond,
            body: self.block(body, None),
            span: self.span,
        }
    }
    fn for_(self, binding: LocalId, elem: &Ty, iterable: HirExpr, body: Vec<HirStmt>) -> HirStmt {
        HirStmt::For {
            pattern: HirPattern {
                kind: HirPatternKind::Binding(binding),
                ty: elem.clone(),
                span: self.span,
            },
            iterable,
            body: self.block(body, None),
            span: self.span,
        }
    }
    fn if_stmt(self, cond: HirExpr, then: Vec<HirStmt>, els: Option<Vec<HirStmt>>) -> HirStmt {
        let else_branch = els
            .map(|stmts| Box::new(self.e(HirExprKind::Block(self.block(stmts, None)), Ty::Unit)));
        HirStmt::Expr(self.e(
            HirExprKind::If {
                condition: Box::new(cond),
                then_branch: self.block(then, None),
                else_branch,
            },
            Ty::Unit,
        ))
    }
    fn if_expr(self, cond: HirExpr, then: HirExpr, els: HirExpr) -> HirExpr {
        let ty = then.ty.clone();
        let else_ty = els.ty.clone();
        self.e(
            HirExprKind::If {
                condition: Box::new(cond),
                then_branch: self.block(Vec::new(), Some(then)),
                else_branch: Some(Box::new(self.e(
                    HirExprKind::Block(self.block(Vec::new(), Some(els))),
                    else_ty,
                ))),
            },
            ty,
        )
    }
}

/// `true` if `e` contains `return` or `?` outside nested closures.
fn escapes_closure(e: &HirExpr) -> bool {
    fn block(b: &HirBlock) -> bool {
        b.stmts.iter().any(stmt) || b.tail_expr.as_deref().is_some_and(escapes_closure)
    }
    fn stmt(s: &HirStmt) -> bool {
        match s {
            HirStmt::Return { .. } => true,
            HirStmt::Let { value, .. } => escapes_closure(value),
            HirStmt::Const(_) => false,
            HirStmt::Assert {
                condition, message, ..
            } => escapes_closure(condition) || message.as_ref().is_some_and(escapes_closure),
            HirStmt::While {
                condition, body, ..
            } => escapes_closure(condition) || block(body),
            HirStmt::For { iterable, body, .. } => escapes_closure(iterable) || block(body),
            HirStmt::Defer { body, .. } => escapes_closure(body),
            HirStmt::Assign { target, value, .. } => {
                escapes_closure(target) || escapes_closure(value)
            }
            HirStmt::Expr(e) => escapes_closure(e),
        }
    }
    match &e.kind {
        HirExprKind::Try(_) => true,
        HirExprKind::Lambda { .. } => false,
        HirExprKind::Block(b) | HirExprKind::AsyncBlock(b) => block(b),
        HirExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            escapes_closure(condition)
                || block(then_branch)
                || else_branch.as_deref().is_some_and(escapes_closure)
        }
        HirExprKind::Match { scrutinee, arms } => {
            escapes_closure(scrutinee)
                || arms.iter().any(|a| {
                    escapes_closure(&a.body) || a.guard.as_ref().is_some_and(escapes_closure)
                })
        }
        HirExprKind::Unary { operand, .. } => escapes_closure(operand),
        HirExprKind::Binary { left, right, .. } => escapes_closure(left) || escapes_closure(right),
        HirExprKind::Call { callee, args } => {
            let callee_escapes = match callee {
                HirCallee::Method { receiver, .. } => escapes_closure(receiver),
                HirCallee::Dynamic(inner) => escapes_closure(inner),
                _ => false,
            };
            callee_escapes || args.iter().any(escapes_closure)
        }
        HirExprKind::Field { base, .. } | HirExprKind::Old { inner: base, .. } => {
            escapes_closure(base)
        }
        HirExprKind::Index { base, index } => escapes_closure(base) || escapes_closure(index),
        HirExprKind::ListLit(items) | HirExprKind::TupleLit(items) => {
            items.iter().any(escapes_closure)
        }
        HirExprKind::MapLit(entries) => entries
            .iter()
            .any(|en| escapes_closure(&en.key) || escapes_closure(&en.value)),
        HirExprKind::StructLit { fields, .. } => fields.iter().any(|f| escapes_closure(&f.value)),
        HirExprKind::StringInterp(parts) => parts.iter().any(|p| match p {
            crate::hir::HirStringPart::Expr { expr, .. } => escapes_closure(expr),
            crate::hir::HirStringPart::Literal(_) => false,
        }),
        _ => false,
    }
}

impl BodyChecker<'_, '_> {
    /// Type-checks and lowers `recv.method(args)` when `recv` is a `str`, a list, a number, or a
    /// `bool`. Other receivers come back unchanged as `Err(recv)` for the general method path.
    // `Err` hands the receiver back unchanged; it is not an error value.
    #[allow(clippy::result_large_err)]
    pub(super) fn check_core_method(
        &mut self,
        recv: HirExpr,
        method: &ast::Ident,
        args: &[ast::Expr],
        span: ByteSpan,
    ) -> Result<HirExpr, HirExpr> {
        let b = B { span };
        let name = method.name.as_str();
        let recv_ty = recv.ty.clone();
        match &recv_ty {
            Ty::Str => self.str_method(b, recv, method, args),
            Ty::List(elem) => {
                let elem = elem.as_ref().clone();
                self.list_method(b, recv, &elem, method, args)
            }
            t if t.is_numeric() || *t == Ty::Bool => {
                let available: &[&str] = if *t == Ty::Bool {
                    &["to_str"]
                } else if t.is_float() {
                    NUMBER_METHODS
                } else {
                    &NUMBER_METHODS[..5]
                };
                if !available.contains(&name) {
                    return Ok(self.unknown_method(recv, method, args, available));
                }
                Ok(self.number_method(b, recv, method, args))
            }
            t if super::std_sys::is_time_scalar(t) => {
                Ok(self.check_time_method(recv, method, args, span))
            }
            t if t.named_type_name().is_some_and(crate::ty::is_db_handle) => {
                Ok(self.check_db_method(recv, method, args, span))
            }
            t if t.named_type_name() == Some(crate::ty::TENSOR) => {
                Ok(self.check_tensor_method(recv, method, args, span))
            }
            _ => Err(recv),
        }
    }

    /// `E4008` for an unknown built-in method, with a rename patch when one is likely.
    fn unknown_method(
        &mut self,
        recv: HirExpr,
        method: &ast::Ident,
        args: &[ast::Expr],
        available: &[&str],
    ) -> HirExpr {
        let lowered: Vec<HirExpr> = args.iter().map(|a| self.check_expr(a, None)).collect();
        if !recv.ty.is_error() {
            let ty = &recv.ty;
            let kind = match ty {
                Ty::List(_) => "list",
                Ty::Str => "string",
                _ => "value",
            };
            let mut builder = Diagnostic::builder(
                ErrorCode::E4008,
                format!("Unknown method '{}' on {kind} type '{ty}'.", method.name),
            )
            .with_span(self.lowerer.source.diagnostic_span(
                method.span,
                SpanRole::Primary,
                Some(format!("'{ty}' has no method '{}'", method.name)),
                true,
            ));
            let listing = available.join(", ");
            builder = match suggest(&method.name, available) {
                Some(to) => builder.with_patch(Patch {
                    patch_id: "p1".into(),
                    title: format!("Rename '{}' to '{to}'", method.name),
                    strategy: "rename_builtin_method".into(),
                    confidence: 0.9,
                    safe_auto_apply: true,
                    hint: Some(format!("available methods: {listing}")),
                    edits: vec![self.lowerer.source.text_edit(method.span, to)],
                }),
                None => builder.with_patch(Patch {
                    patch_id: "p1".into(),
                    title: format!("Use a built-in '{ty}' method"),
                    strategy: "choose_builtin_method".into(),
                    confidence: 0.5,
                    safe_auto_apply: false,
                    hint: Some(format!("available methods: {listing}")),
                    edits: Vec::new(),
                }),
            };
            self.lowerer.diagnostics.push(builder.build());
        }
        let b = B { span: recv.span };
        b.method(recv, &method.name, lowered, Ty::Error)
    }

    /// Checks `args` against `params`, reporting arity (`E4003`) and type (`E4001`) errors.
    pub(super) fn check_args(
        &mut self,
        method: &ast::Ident,
        args: &[ast::Expr],
        params: &[Ty],
    ) -> Vec<HirExpr> {
        if args.len() != params.len() {
            self.lowerer.emit_error(
                ErrorCode::E4003,
                format!(
                    "Method '{}' expects {} argument(s), found {}.",
                    method.name,
                    params.len(),
                    args.len()
                ),
                method.span,
                format!("expected {} argument(s)", params.len()),
            );
        }
        args.iter()
            .enumerate()
            .map(|(i, a)| {
                let hint = params.get(i);
                let checked = self.check_expr(a, hint);
                if let Some(exp) = hint {
                    self.expect_assignable(exp, &checked.ty, checked.span, "method argument");
                }
                checked
            })
            .collect()
    }

    fn tmp(&mut self, name: &str, ty: &Ty, is_mut: bool, span: ByteSpan) -> LocalId {
        // `$` cannot start an Avocet identifier, so these never shadow user names. The local's
        // index makes each name unique in its body: a method call names its receiver by name
        // (`$out.push`), and Perceus and the JIT find the receiver binding by that name.
        let unique = format!("${name}{}", self.locals.len());
        self.add_local(
            unique,
            is_mut,
            ty.clone(),
            span,
            BindingOrigin::Let {
                insert_mut_at: span.start,
            },
        )
    }

    // -----------------------------------------------------------------------------------------
    // str
    // -----------------------------------------------------------------------------------------

    #[allow(clippy::result_large_err)]
    fn str_method(
        &mut self,
        b: B,
        recv: HirExpr,
        method: &ast::Ident,
        args: &[ast::Expr],
    ) -> Result<HirExpr, HirExpr> {
        let s = Ty::Str;
        let sig = match method.name.as_str() {
            "len" => sig(vec![], Ty::I64),
            "is_empty" => sig(vec![], Ty::Bool),
            "contains" | "starts_with" | "ends_with" => sig(vec![s.clone()], Ty::Bool),
            "find" => sig(vec![s.clone()], opt(Ty::I64)),
            "trim" | "trim_start" | "trim_end" | "to_upper" | "to_lower" | "clone" => {
                sig(vec![], s.clone())
            }
            "replace" => sig(vec![s.clone(), s.clone()], s.clone()),
            "repeat" => sig(vec![Ty::I64], s.clone()),
            "split" => sig(vec![s.clone()], list(s.clone())),
            "lines" | "chars" => sig(vec![], list(s.clone())),
            "slice" => sig(vec![Ty::I64, Ty::I64], s.clone()),
            "compare" => sig(vec![s.clone()], Ty::I64),
            "parse_int" => sig(vec![], opt(Ty::I64)),
            "parse_float" => sig(vec![], opt(Ty::F64)),
            "pad_left" | "pad_right" => sig(vec![Ty::I64, s.clone()], s.clone()),
            // `as_c_str` and friends are FFI methods; let the caller handle anything else.
            _ => return Ok(self.unknown_method(recv, method, args, STR_METHODS)),
        };
        let mut lowered = self.check_args(method, args, &sig.params);
        let out = match method.name.as_str() {
            "is_empty" => b.bin(BinaryOp::Eq, b.len(recv), b.int(0), Ty::Bool),
            "find" => {
                let (stmts, src) = self.bind(b, "s", recv);
                let raw = b.method(src, "__find", lowered, Ty::I64);
                let (mut stmts2, idx) = self.bind(b, "i", raw);
                let mut all = stmts;
                all.append(&mut stmts2);
                let cond = b.bin(BinaryOp::Lt, idx.clone(), b.int(0), Ty::Bool);
                b.block_expr(all, b.if_expr(cond, b.none(opt(Ty::I64)), b.some(idx)))
            }
            "parse_int" | "parse_float" => {
                let (is, to, t) = if method.name == "parse_int" {
                    ("__is_int", "__to_int", Ty::I64)
                } else {
                    ("__is_float", "__to_float", Ty::F64)
                };
                let (stmts, src) = self.bind(b, "s", recv);
                let cond = b.method(src.clone(), is, vec![], Ty::Bool);
                let value = b.method(src, to, vec![], t.clone());
                b.block_expr(stmts, b.if_expr(cond, b.some(value), b.none(opt(t))))
            }
            name => {
                lowered.truncate(sig.params.len());
                b.method(recv, name, lowered, sig.ret)
            }
        };
        Ok(out)
    }

    /// `let $name = value`, returning the statements and a reference to the temporary. Values
    /// that are already locals are used directly.
    fn bind(&mut self, b: B, name: &str, value: HirExpr) -> (Vec<HirStmt>, HirExpr) {
        if let HirExprKind::Local(_) = value.kind {
            return (Vec::new(), value);
        }
        let ty = value.ty.clone();
        let id = self.tmp(name, &ty, false, b.span);
        (vec![b.let_(id, value)], b.local(id, &ty))
    }

    // -----------------------------------------------------------------------------------------
    // numbers and bool
    // -----------------------------------------------------------------------------------------

    fn number_method(
        &mut self,
        b: B,
        recv: HirExpr,
        method: &ast::Ident,
        args: &[ast::Expr],
    ) -> HirExpr {
        let t = recv.ty.clone();
        match method.name.as_str() {
            "to_str" => {
                self.check_args(method, args, &[]);
                b.e(
                    HirExprKind::StringInterp(vec![crate::hir::HirStringPart::Expr {
                        expr: Box::new(recv),
                        format_spec: None,
                        span: b.span,
                    }]),
                    Ty::Str,
                )
            }
            "to_fixed" => {
                let lowered = self.check_args(method, args, &[Ty::I64]);
                let as_f64 = if t == Ty::F64 {
                    recv
                } else {
                    b.e(
                        HirExprKind::Call {
                            callee: HirCallee::BuiltinCast(Ty::F64),
                            args: vec![recv],
                        },
                        Ty::F64,
                    )
                };
                b.method(as_f64, "__to_fixed", lowered, Ty::Str)
            }
            "abs" => {
                self.check_args(method, args, &[]);
                let (stmts, x) = self.bind(b, "x", recv);
                let neg = b.e(
                    HirExprKind::Unary {
                        op: UnaryOp::Neg,
                        operand: Box::new(x.clone()),
                    },
                    t.clone(),
                );
                let cond = b.bin(BinaryOp::Lt, x.clone(), b.zero_of(&t), Ty::Bool);
                b.block_expr(stmts, b.if_expr(cond, neg, x))
            }
            "min" | "max" => {
                let lowered = self.check_args(method, args, std::slice::from_ref(&t));
                let other = lowered.into_iter().next().unwrap_or_else(|| b.zero_of(&t));
                let (mut stmts, x) = self.bind(b, "x", recv);
                let (mut s2, y) = self.bind(b, "y", other);
                stmts.append(&mut s2);
                let op = if method.name == "min" {
                    BinaryOp::Le
                } else {
                    BinaryOp::Ge
                };
                let cond = b.bin(op, x.clone(), y.clone(), Ty::Bool);
                b.block_expr(stmts, b.if_expr(cond, x, y))
            }
            "clamp" => {
                let lowered = self.check_args(method, args, &[t.clone(), t.clone()]);
                let mut it = lowered.into_iter();
                let lo = it.next().unwrap_or_else(|| b.zero_of(&t));
                let hi = it.next().unwrap_or_else(|| b.zero_of(&t));
                let (mut stmts, x) = self.bind(b, "x", recv);
                let (mut s2, lo) = self.bind(b, "lo", lo);
                let (mut s3, hi) = self.bind(b, "hi", hi);
                stmts.append(&mut s2);
                stmts.append(&mut s3);
                let below = b.bin(BinaryOp::Lt, x.clone(), lo.clone(), Ty::Bool);
                let above = b.bin(BinaryOp::Gt, x.clone(), hi.clone(), Ty::Bool);
                b.block_expr(stmts, b.if_expr(below, lo, b.if_expr(above, hi, x)))
            }
            _ => unreachable!("filtered by check_core_method"),
        }
    }

    // -----------------------------------------------------------------------------------------
    // [T]
    // -----------------------------------------------------------------------------------------

    /// Checks a closure argument against `fn(params) -> ret_hint`. Returns the lowered closure
    /// (or function reference) and its result type.
    fn closure_arg(&mut self, arg: &ast::Expr, params: Vec<Ty>, ret_hint: Ty) -> (HirExpr, Ty) {
        let arity = params.len();
        let hint = Ty::Fn {
            params,
            ret: Box::new(ret_hint),
        };
        let f = self.check_expr(arg, Some(&hint));
        let ret = match &f.ty {
            Ty::Fn { params, ret } if params.len() == arity => ret.as_ref().clone(),
            Ty::Fn { params, .. } => {
                self.lowerer.emit_error(
                    ErrorCode::E4003,
                    format!(
                        "Closure takes {} parameter(s), but this method passes {arity}.",
                        params.len()
                    ),
                    f.span,
                    format!("expected {arity} parameter(s)"),
                );
                Ty::Error
            }
            Ty::Error => Ty::Error,
            other => {
                self.lowerer.emit_error(
                    ErrorCode::E4001,
                    format!("Expected a closure, found '{other}'."),
                    f.span,
                    "expected '|x| ...' or a function name",
                );
                Ty::Error
            }
        };
        match &f.kind {
            HirExprKind::Lambda { body, .. } if escapes_closure(body) => {
                self.lowerer.emit_error(
                    ErrorCode::E4015,
                    "'return' and '?' cannot be used inside a closure passed to a collection method; the closure body is inlined into the enclosing function.",
                    f.span,
                    "compute the value without leaving the closure, or use a 'for' loop",
                );
            }
            HirExprKind::Lambda { .. } | HirExprKind::FnRef(_) | HirExprKind::Error => {}
            _ if f.ty.is_error() => {}
            _ => {
                self.lowerer.emit_error(
                    ErrorCode::E4001,
                    "Collection methods take a closure literal ('|x| ...') or a function name, not a closure stored in a variable.",
                    f.span,
                    "pass the closure literal directly",
                );
            }
        }
        (f, ret)
    }

    /// `f(args)` with the closure body inlined (or a direct call for a function name).
    fn apply(b: B, f: &HirExpr, args: Vec<HirExpr>, ret: &Ty) -> HirExpr {
        match &f.kind {
            HirExprKind::Lambda { params, body } => {
                let stmts = params
                    .iter()
                    .zip(args)
                    .map(|(p, a)| b.let_(p.local_id, a))
                    .collect();
                b.block_expr(stmts, body.as_ref().clone())
            }
            HirExprKind::FnRef(id) => b.e(
                HirExprKind::Call {
                    callee: HirCallee::Function(*id),
                    args,
                },
                ret.clone(),
            ),
            _ => b.e(HirExprKind::Error, ret.clone()),
        }
    }

    /// `r.map(f)`, `r.map_err(f)` on a `Result` and `o.map(f)` on an optional, expanded to a
    /// `match` that applies `f` to the payload. A closure literal is inlined; a function name
    /// or a callable value is called. `out` is the type of the whole expression.
    pub(super) fn expand_payload_map(
        &mut self,
        span: ByteSpan,
        recv: HirExpr,
        method: &str,
        f: HirExpr,
        out: Ty,
    ) -> HirExpr {
        let b = B { span };
        if let HirExprKind::Lambda { body, .. } = &f.kind
            && escapes_closure(body)
        {
            self.lowerer.emit_error(
                ErrorCode::E4015,
                format!(
                    "'return' and '?' cannot be used inside a closure passed to '{method}'; the closure body is inlined into the enclosing function."
                ),
                f.span,
                "compute the value without leaving the closure, or use 'match'",
            );
        }
        let call = |x: HirExpr, ret: &Ty| match &f.kind {
            HirExprKind::Lambda { .. } | HirExprKind::FnRef(_) => Self::apply(b, &f, vec![x], ret),
            _ => b.e(
                HirExprKind::Call {
                    callee: HirCallee::Dynamic(Box::new(f.clone())),
                    args: vec![x],
                },
                ret.clone(),
            ),
        };
        let wrap = |callee: HirCallee, v: HirExpr, ty: &Ty| {
            b.e(
                HirExprKind::Call {
                    callee,
                    args: vec![v],
                },
                ty.clone(),
            )
        };
        let pat = |kind: HirPatternKind, ty: &Ty| HirPattern {
            kind,
            ty: ty.clone(),
            span,
        };
        let arm = |pattern: HirPattern, body: HirExpr| HirMatchArm {
            pattern,
            guard: None,
            body,
            span,
        };
        let recv_ty = recv.ty.clone();
        let arms = match (&recv_ty, &out) {
            (
                Ty::Result { ok, err },
                Ty::Result {
                    ok: new_ok,
                    err: new_err,
                },
            ) => {
                let v = self.tmp("v", ok, false, span);
                let e = self.tmp("e", err, false, span);
                let (ok_body, err_body) = if method == "map_err" {
                    (b.local(v, ok), call(b.local(e, err), new_err))
                } else {
                    (call(b.local(v, ok), new_ok), b.local(e, err))
                };
                vec![
                    arm(
                        pat(
                            HirPatternKind::Ok(Box::new(pat(HirPatternKind::Binding(v), ok))),
                            &recv_ty,
                        ),
                        wrap(HirCallee::BuiltinOk, ok_body, &out),
                    ),
                    arm(
                        pat(
                            HirPatternKind::Err(Box::new(pat(HirPatternKind::Binding(e), err))),
                            &recv_ty,
                        ),
                        wrap(HirCallee::BuiltinErr, err_body, &out),
                    ),
                ]
            }
            (Ty::Optional(inner), Ty::Optional(new_inner)) => {
                let v = self.tmp("v", inner, false, span);
                vec![
                    arm(
                        pat(
                            HirPatternKind::Some(Box::new(pat(HirPatternKind::Binding(v), inner))),
                            &recv_ty,
                        ),
                        wrap(
                            HirCallee::BuiltinSome,
                            call(b.local(v, inner), new_inner),
                            &out,
                        ),
                    ),
                    arm(pat(HirPatternKind::NoneLit, &recv_ty), b.none(out.clone())),
                ]
            }
            _ => return b.e(HirExprKind::Error, out),
        };
        b.e(
            HirExprKind::Match {
                scrutinee: Box::new(recv),
                arms,
            },
            out,
        )
    }

    #[allow(clippy::too_many_lines)]
    #[allow(clippy::result_large_err)]
    fn list_method(
        &mut self,
        b: B,
        recv: HirExpr,
        elem: &Ty,
        method: &ast::Ident,
        args: &[ast::Expr],
    ) -> Result<HirExpr, HirExpr> {
        let name = method.name.as_str();
        let list_ty = list(elem.clone());
        let need = |ok: bool, what: &str, this: &mut Self| {
            if !ok && !elem.is_error() {
                this.lowerer.emit_error(
                    ErrorCode::E4014,
                    format!("Method '{name}' requires {what} elements, found '{elem}'."),
                    method.span,
                    format!("'{elem}' elements are not {what}"),
                );
            }
        };
        let out = match name {
            "len" | "clone" | "reversed" => {
                self.check_args(method, args, &[]);
                let ret = if name == "len" {
                    Ty::I64
                } else {
                    list_ty.clone()
                };
                let backend = if name == "reversed" {
                    "__reversed"
                } else {
                    name
                };
                b.method(recv, backend, Vec::new(), ret)
            }
            "push" => {
                let lowered = self.check_args(method, args, std::slice::from_ref(elem));
                b.method(recv, "push", lowered, Ty::Unit)
            }
            "is_empty" => {
                self.check_args(method, args, &[]);
                b.bin(BinaryOp::Eq, b.len(recv), b.int(0), Ty::Bool)
            }
            "slice" => {
                let lowered = self.check_args(method, args, &[Ty::I64, Ty::I64]);
                b.method(recv, "__slice", lowered, list_ty.clone())
            }
            "concat" => {
                let lowered = self.check_args(method, args, std::slice::from_ref(&list_ty));
                b.method(recv, "__concat", lowered, list_ty.clone())
            }
            "sorted" => {
                self.check_args(method, args, &[]);
                match sorted_kind(elem) {
                    Some(kind) => b.method(recv, kind, Vec::new(), list_ty.clone()),
                    None => {
                        if !elem.is_error() {
                            // Point the agent at the comparator form.
                            self.lowerer.emit_error(
                                ErrorCode::E4014,
                                format!(
                                    "Method 'sorted' requires numeric, bool or str elements, found '{elem}'; use 'sort_by(|a, b| ...)' to sort '{elem}' values."
                                ),
                                method.span,
                                "sorted() orders numbers, bools and strings only",
                            );
                        }
                        b.method(recv, "__sorted_i64", Vec::new(), list_ty.clone())
                    }
                }
            }
            "join" => {
                need(matches!(elem, Ty::Str | Ty::Error), "str", self);
                let lowered = self.check_args(method, args, &[Ty::Str]);
                b.method(recv, "__join", lowered, Ty::Str)
            }
            "get" => {
                let lowered = self.check_args(method, args, &[Ty::I64]);
                let idx = lowered.into_iter().next().unwrap_or_else(|| b.int(0));
                let (mut stmts, src) = self.bind(b, "xs", recv);
                let (mut s2, i) = self.bind(b, "i", idx);
                stmts.append(&mut s2);
                let in_bounds = b.bin(
                    BinaryOp::And,
                    b.bin(BinaryOp::Ge, i.clone(), b.int(0), Ty::Bool),
                    b.bin(BinaryOp::Lt, i.clone(), b.len(src.clone()), Ty::Bool),
                    Ty::Bool,
                );
                let hit = b.some(b.index(src, i, elem));
                b.block_expr(stmts, b.if_expr(in_bounds, hit, b.none(opt(elem.clone()))))
            }
            "first" | "last" => {
                self.check_args(method, args, &[]);
                let (stmts, src) = self.bind(b, "xs", recv);
                let idx = if name == "first" {
                    b.int(0)
                } else {
                    b.bin(BinaryOp::Sub, b.len(src.clone()), b.int(1), Ty::I64)
                };
                let empty = b.bin(BinaryOp::Eq, b.len(src.clone()), b.int(0), Ty::Bool);
                let hit = b.some(b.index(src, idx, elem));
                b.block_expr(stmts, b.if_expr(empty, b.none(opt(elem.clone())), hit))
            }
            "contains" | "index_of" => {
                need(is_equatable(elem), "comparable ('==')", self);
                let lowered = self.check_args(method, args, std::slice::from_ref(elem));
                let needle = lowered
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| b.zero_of(elem));
                let pred = |x: HirExpr, needle: HirExpr| b.bin(BinaryOp::Eq, x, needle, Ty::Bool);
                let (mut stmts, needle) = self.bind(b, "needle", needle);
                let (found_stmts, _, at) = self.scan(b, recv, elem, |x| pred(x, needle.clone()));
                stmts.extend(found_stmts);
                let tail = if name == "contains" {
                    b.bin(BinaryOp::Ge, at, b.int(0), Ty::Bool)
                } else {
                    let (mut s, at) = self.bind(b, "at", at);
                    stmts.append(&mut s);
                    let missing = b.bin(BinaryOp::Lt, at.clone(), b.int(0), Ty::Bool);
                    b.if_expr(missing, b.none(opt(Ty::I64)), b.some(at))
                };
                b.block_expr(stmts, tail)
            }
            "sum" => {
                need(elem.is_numeric() || elem.is_error(), "numeric", self);
                self.check_args(method, args, &[]);
                let acc = self.tmp("acc", elem, true, b.span);
                let x = self.tmp("x", elem, false, b.span);
                let stmts = vec![
                    b.let_(acc, b.zero_of(elem)),
                    b.for_(
                        x,
                        elem,
                        recv,
                        vec![b.set(acc, elem, AssignOp::AddAssign, b.local(x, elem))],
                    ),
                ];
                b.block_expr(stmts, b.local(acc, elem))
            }
            "min" | "max" => {
                need(is_ordered(elem), "ordered (numeric or str)", self);
                self.check_args(method, args, &[]);
                let (stmts, src) = self.bind(b, "xs", recv);
                let best = self.tmp("best", elem, true, b.span);
                let x = self.tmp("x", elem, false, b.span);
                let (l, r) = if name == "min" {
                    (b.local(x, elem), b.local(best, elem))
                } else {
                    (b.local(best, elem), b.local(x, elem))
                };
                let better = self.less(b, l, r);
                let update = b.if_stmt(
                    better,
                    vec![b.set(best, elem, AssignOp::Assign, b.local(x, elem))],
                    None,
                );
                // `xs[0]` is only read on a non-empty list.
                let scan = b.block_expr(
                    vec![
                        b.let_(best, b.index(src.clone(), b.int(0), elem)),
                        b.for_(x, elem, src.clone(), vec![update]),
                    ],
                    b.some(b.local(best, elem)),
                );
                let empty = b.bin(BinaryOp::Eq, b.len(src), b.int(0), Ty::Bool);
                b.block_expr(stmts, b.if_expr(empty, b.none(opt(elem.clone())), scan))
            }
            "map" | "filter" | "any" | "all" | "count" | "find" => {
                let arg = args.first();
                if args.len() != 1 {
                    self.lowerer.emit_error(
                        ErrorCode::E4003,
                        format!(
                            "Method '{name}' expects 1 closure argument, found {}.",
                            args.len()
                        ),
                        method.span,
                        "expected 1 argument",
                    );
                }
                let Some(arg) = arg else {
                    return Ok(b.e(HirExprKind::Error, Ty::Error));
                };
                let ret_hint = if name == "map" { Ty::Error } else { Ty::Bool };
                let (f, ret) = self.closure_arg(arg, vec![elem.clone()], ret_hint);
                if name != "map" && !ret.is_error() && ret != Ty::Bool {
                    self.lowerer.emit_error(
                        ErrorCode::E4001,
                        format!("Closure passed to '{name}' must return 'bool', found '{ret}'."),
                        f.span,
                        "expected a predicate",
                    );
                }
                self.expand_unary(b, name, recv, elem, &f, &ret)
            }
            "fold" => {
                if args.len() != 2 {
                    self.lowerer.emit_error(
                        ErrorCode::E4003,
                        format!(
                            "Method 'fold' expects 2 arguments (initial value, closure), found {}.",
                            args.len()
                        ),
                        method.span,
                        "expected 2 arguments",
                    );
                    return Ok(b.e(HirExprKind::Error, Ty::Error));
                }
                let init = self.check_expr(&args[0], None);
                let acc_ty = init.ty.clone();
                let (f, ret) =
                    self.closure_arg(&args[1], vec![acc_ty.clone(), elem.clone()], acc_ty.clone());
                self.expect_assignable(&acc_ty, &ret, f.span, "fold closure result");
                let acc = self.tmp("acc", &acc_ty, true, b.span);
                let x = self.tmp("x", elem, false, b.span);
                let step = Self::apply(
                    b,
                    &f,
                    vec![b.local(acc, &acc_ty), b.local(x, elem)],
                    &acc_ty,
                );
                let stmts = vec![
                    b.let_(acc, init),
                    b.for_(
                        x,
                        elem,
                        recv,
                        vec![b.set(acc, &acc_ty, AssignOp::Assign, step)],
                    ),
                ];
                b.block_expr(stmts, b.local(acc, &acc_ty))
            }
            "sort_by" => {
                let Some(arg) = args.first() else {
                    self.lowerer.emit_error(
                        ErrorCode::E4003,
                        "Method 'sort_by' expects 1 comparator closure '|a, b| a < b'.",
                        method.span,
                        "expected 1 argument",
                    );
                    return Ok(b.e(HirExprKind::Error, Ty::Error));
                };
                let (f, ret) = self.closure_arg(arg, vec![elem.clone(), elem.clone()], Ty::Bool);
                if !ret.is_error() && ret != Ty::Bool {
                    self.lowerer.emit_error(
                        ErrorCode::E4001,
                        format!("Comparator passed to 'sort_by' must return 'bool' (is 'a' before 'b'?), found '{ret}'."),
                        f.span,
                        "expected '|a, b| a < b'",
                    );
                }
                self.expand_merge_sort(b, recv, elem, &f)
            }
            _ => return Ok(self.unknown_method(recv, method, args, LIST_METHODS)),
        };
        Ok(out)
    }

    /// `a <op> b` on strings, lowered to `a.compare(b) <op> 0`.
    pub(super) fn str_ordering(
        &mut self,
        op: BinaryOp,
        l: HirExpr,
        r: HirExpr,
        span: ByteSpan,
    ) -> HirExpr {
        let b = B { span };
        let cmp = b.method(l, "compare", vec![r], Ty::I64);
        b.bin(op, cmp, b.int(0), Ty::Bool)
    }

    /// `a < b` for numbers, and `a.compare(b) < 0` for strings.
    fn less(&mut self, b: B, l: HirExpr, r: HirExpr) -> HirExpr {
        if l.ty == Ty::Str {
            let cmp = b.method(l, "compare", vec![r], Ty::I64);
            b.bin(BinaryOp::Lt, cmp, b.int(0), Ty::Bool)
        } else {
            b.bin(BinaryOp::Lt, l, r, Ty::Bool)
        }
    }

    /// Finds the first index whose element satisfies `pred`, stopping at the first hit.
    /// Returns the statements, the bound list, and an `i64` expression: the index or `-1`.
    fn scan(
        &mut self,
        b: B,
        recv: HirExpr,
        elem: &Ty,
        pred: impl FnOnce(HirExpr) -> HirExpr,
    ) -> (Vec<HirStmt>, HirExpr, HirExpr) {
        let (mut stmts, src) = self.bind(b, "xs", recv);
        let at = self.tmp("at", &Ty::I64, true, b.span);
        let i = self.tmp("i", &Ty::I64, true, b.span);
        let x = self.tmp("x", elem, false, b.span);
        let neg_one = b.e(
            HirExprKind::Unary {
                op: UnaryOp::Neg,
                operand: Box::new(b.int(1)),
            },
            Ty::I64,
        );
        stmts.push(b.let_(at, neg_one));
        stmts.push(b.let_(i, b.int(0)));
        let cond = b.bin(
            BinaryOp::And,
            b.bin(
                BinaryOp::Lt,
                b.local(i, &Ty::I64),
                b.len(src.clone()),
                Ty::Bool,
            ),
            b.bin(BinaryOp::Lt, b.local(at, &Ty::I64), b.int(0), Ty::Bool),
            Ty::Bool,
        );
        let hit = pred(b.local(x, elem));
        stmts.push(b.while_(
            cond,
            vec![
                b.let_(x, b.index(src.clone(), b.local(i, &Ty::I64), elem)),
                b.if_stmt(
                    hit,
                    vec![b.set(at, &Ty::I64, AssignOp::Assign, b.local(i, &Ty::I64))],
                    None,
                ),
                b.incr(i),
            ],
        ));
        (stmts, src, b.local(at, &Ty::I64))
    }

    /// `map`, `filter`, `any`, `all`, `count`, `find` with a one-parameter closure.
    fn expand_unary(
        &mut self,
        b: B,
        name: &str,
        recv: HirExpr,
        elem: &Ty,
        f: &HirExpr,
        ret: &Ty,
    ) -> HirExpr {
        match name {
            "map" | "filter" | "count" => {
                let x = self.tmp("x", elem, false, b.span);
                let call = Self::apply(b, f, vec![b.local(x, elem)], ret);
                let (acc_ty, init, body) = match name {
                    "map" => {
                        let out_ty = list(ret.clone());
                        let acc = self.tmp("out", &out_ty, true, b.span);
                        let push = b.method(b.local(acc, &out_ty), "push", vec![call], Ty::Unit);
                        (
                            acc,
                            b.e(HirExprKind::ListLit(Vec::new()), out_ty),
                            vec![b.expr(push)],
                        )
                    }
                    "filter" => {
                        let out_ty = list(elem.clone());
                        let acc = self.tmp("out", &out_ty, true, b.span);
                        let push = b.method(
                            b.local(acc, &out_ty),
                            "push",
                            vec![b.local(x, elem)],
                            Ty::Unit,
                        );
                        (
                            acc,
                            b.e(HirExprKind::ListLit(Vec::new()), out_ty),
                            vec![b.if_stmt(call, vec![b.expr(push)], None)],
                        )
                    }
                    _ => {
                        let acc = self.tmp("count", &Ty::I64, true, b.span);
                        (
                            acc,
                            b.int(0),
                            vec![b.if_stmt(call, vec![b.incr(acc)], None)],
                        )
                    }
                };
                let init_ty = init.ty.clone();
                let stmts = vec![b.let_(acc_ty, init), b.for_(x, elem, recv, body)];
                b.block_expr(stmts, b.local(acc_ty, &init_ty))
            }
            "any" | "all" | "find" => {
                let negate = name == "all";
                let (stmts, src, at) = self.scan(b, recv, elem, |x| {
                    let hit = Self::apply(b, f, vec![x], ret);
                    if negate { b.not(hit) } else { hit }
                });
                let tail = match name {
                    "any" => b.bin(BinaryOp::Ge, at, b.int(0), Ty::Bool),
                    "all" => b.bin(BinaryOp::Lt, at, b.int(0), Ty::Bool),
                    _ => {
                        let missing = b.bin(BinaryOp::Lt, at.clone(), b.int(0), Ty::Bool);
                        let hit = b.some(b.index(src, at, elem));
                        b.if_expr(missing, b.none(opt(elem.clone())), hit)
                    }
                };
                b.block_expr(stmts, tail)
            }
            _ => unreachable!("expand_unary: {name}"),
        }
    }

    /// `xs.sort_by(less)`: a stable bottom-up merge sort with `less` inlined, O(n log n).
    fn expand_merge_sort(&mut self, b: B, recv: HirExpr, elem: &Ty, f: &HirExpr) -> HirExpr {
        let i64t = Ty::I64;
        let lt = list(elem.clone());
        let (mut stmts, src) = self.bind(b, "xs", recv);
        let n = self.tmp("n", &i64t, false, b.span);
        let a = self.tmp("a", &lt, true, b.span);
        let buf = self.tmp("b", &lt, true, b.span);
        let w = self.tmp("w", &i64t, true, b.span);
        let lo = self.tmp("lo", &i64t, true, b.span);
        let mid = self.tmp("mid", &i64t, false, b.span);
        let hi = self.tmp("hi", &i64t, false, b.span);
        let i = self.tmp("i", &i64t, true, b.span);
        let j = self.tmp("j", &i64t, true, b.span);
        let k = self.tmp("k", &i64t, true, b.span);
        let t = self.tmp("t", &lt, false, b.span);
        let v = |id| b.local(id, &i64t);
        let copy = |src: HirExpr| {
            let len = b.len(src.clone());
            b.method(src, "__slice", vec![b.int(0), len], lt.clone())
        };
        let min_n = |x: HirExpr| b.if_expr(b.bin(BinaryOp::Lt, x.clone(), v(n), Ty::Bool), x, v(n));
        let add = |x: HirExpr, y: HirExpr| b.bin(BinaryOp::Add, x, y, i64t.clone());
        let two_w = b.bin(BinaryOp::Mul, b.int(2), v(w), i64t.clone());

        // `a[j]` goes first only when it is strictly less than `a[i]`: ties keep input order.
        let right_first = Self::apply(
            b,
            f,
            vec![
                b.index(b.local(a, &lt), v(j), elem),
                b.index(b.local(a, &lt), v(i), elem),
            ],
            &Ty::Bool,
        );
        let take_left = b.bin(
            BinaryOp::And,
            b.bin(BinaryOp::Lt, v(i), v(mid), Ty::Bool),
            b.bin(
                BinaryOp::Or,
                b.bin(BinaryOp::Ge, v(j), v(hi), Ty::Bool),
                b.not(right_first),
                Ty::Bool,
            ),
            Ty::Bool,
        );
        let merge_step = b.if_stmt(
            take_left,
            vec![
                b.set_index(
                    b.local(buf, &lt),
                    v(k),
                    elem,
                    b.index(b.local(a, &lt), v(i), elem),
                ),
                b.incr(i),
            ],
            Some(vec![
                b.set_index(
                    b.local(buf, &lt),
                    v(k),
                    elem,
                    b.index(b.local(a, &lt), v(j), elem),
                ),
                b.incr(j),
            ]),
        );
        let inner = b.while_(
            b.bin(BinaryOp::Lt, v(lo), v(n), Ty::Bool),
            vec![
                b.let_(mid, min_n(add(v(lo), v(w)))),
                b.let_(hi, min_n(add(v(lo), two_w.clone()))),
                b.set(i, &i64t, AssignOp::Assign, v(lo)),
                b.set(j, &i64t, AssignOp::Assign, v(mid)),
                b.set(k, &i64t, AssignOp::Assign, v(lo)),
                b.while_(
                    b.bin(BinaryOp::Lt, v(k), v(hi), Ty::Bool),
                    vec![merge_step, b.incr(k)],
                ),
                b.set(lo, &i64t, AssignOp::Assign, add(v(lo), two_w.clone())),
            ],
        );
        let outer = b.while_(
            b.bin(BinaryOp::Lt, v(w), v(n), Ty::Bool),
            vec![
                b.set(lo, &i64t, AssignOp::Assign, b.int(0)),
                inner,
                b.let_(t, b.local(a, &lt)),
                b.set(a, &lt, AssignOp::Assign, b.local(buf, &lt)),
                b.set(buf, &lt, AssignOp::Assign, b.local(t, &lt)),
                b.set(w, &i64t, AssignOp::MulAssign, b.int(2)),
            ],
        );
        stmts.extend([
            b.let_(n, b.len(src.clone())),
            b.let_(a, copy(src.clone())),
            b.let_(buf, copy(src)),
            b.let_(w, b.int(1)),
            b.let_(lo, b.int(0)),
            b.let_(i, b.int(0)),
            b.let_(j, b.int(0)),
            b.let_(k, b.int(0)),
            outer,
        ]);
        b.block_expr(stmts, b.local(a, &lt))
    }

    /// Lowers `{value:spec}` to `value.__fmt("spec")`, validating the spec for the value's type
    /// (`E4016`).
    pub(super) fn lower_format_spec(
        &mut self,
        value: HirExpr,
        spec: &str,
        span: ByteSpan,
    ) -> HirExpr {
        let b = B { span };
        let ty = value.ty.clone();
        if ty.is_error() {
            return value;
        }
        if let Err(why) = validate_format_spec(spec, &ty) {
            self.lowerer.emit_error(
                ErrorCode::E4016,
                format!("Invalid format spec '{spec}' for '{ty}': {why}."),
                span,
                "expected '[[fill]align][+][0][width][.precision][x|X|b|o|e]'",
            );
            return value;
        }
        let value = match &ty {
            Ty::F32 => b.e(
                HirExprKind::Call {
                    callee: HirCallee::BuiltinCast(Ty::F64),
                    args: vec![value],
                },
                Ty::F64,
            ),
            Ty::Bool => b.if_expr(
                value,
                b.e(HirExprKind::StringLit("true".into()), Ty::Str),
                b.e(HirExprKind::StringLit("false".into()), Ty::Str),
            ),
            _ => value,
        };
        let spec_lit = b.e(HirExprKind::StringLit(spec.to_string()), Ty::Str);
        b.method(value, "__fmt", vec![spec_lit], Ty::Str)
    }
}

/// Mirrors `avocet_rt::core::FormatSpec::parse`, plus the per-type rules.
fn validate_format_spec(spec: &str, ty: &Ty) -> Result<(), String> {
    let numeric = ty.is_numeric();
    if !numeric && !matches!(ty, Ty::Str | Ty::Bool) {
        return Err("format specs apply to numbers, 'bool' and 'str'".into());
    }
    let chars: Vec<char> = spec.chars().collect();
    let is_align = |c: char| matches!(c, '<' | '>' | '^');
    let mut i = if chars.len() >= 2 && is_align(chars[1]) {
        2
    } else {
        usize::from(chars.first().copied().is_some_and(is_align))
    };
    let mut flag = |c: char, what: &str| -> Result<bool, String> {
        if chars.get(i) != Some(&c) {
            return Ok(false);
        }
        if !numeric {
            return Err(format!("'{c}' ({what}) applies to numbers only"));
        }
        i += 1;
        Ok(true)
    };
    flag('+', "sign")?;
    flag('0', "zero padding")?;
    let digits = |i: &mut usize| {
        let start = *i;
        while chars.get(*i).is_some_and(char::is_ascii_digit) {
            *i += 1;
        }
        *i - start
    };
    let width_start = i;
    if digits(&mut i) > 0 {
        let width: usize = chars[width_start..i]
            .iter()
            .collect::<String>()
            .parse()
            .unwrap_or(usize::MAX);
        if width > 4096 {
            return Err("width must be at most 4096".into());
        }
    }
    if chars.get(i) == Some(&'.') {
        i += 1;
        let start = i;
        if digits(&mut i) == 0 {
            return Err("expected digits after '.'".into());
        }
        let precision: usize = chars[start..i]
            .iter()
            .collect::<String>()
            .parse()
            .unwrap_or(usize::MAX);
        if precision > 64 {
            return Err("precision must be at most 64".into());
        }
        if ty.is_int() || *ty == Ty::Bool {
            return Err("'.precision' applies to floats and strings".into());
        }
    }
    if let Some(&c) = chars.get(i) {
        match c {
            'x' | 'X' | 'b' | 'o' if ty.is_int() => {}
            'e' if ty.is_float() => {}
            'x' | 'X' | 'b' | 'o' => return Err(format!("'{c}' applies to integers only")),
            'e' => return Err("'e' applies to floats only".into()),
            other => return Err(format!("unknown format type '{other}'")),
        }
        i += 1;
    }
    if i != chars.len() {
        return Err(format!(
            "unexpected '{}'",
            chars[i..].iter().collect::<String>()
        ));
    }
    Ok(())
}
