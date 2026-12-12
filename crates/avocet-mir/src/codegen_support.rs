//! `E4017` (`not_yet_compiled`): constructs that type-check but that no code generator
//! implements yet.
//!
//! The rule this pass enforces is that a program `avocet check` accepts can also be run by
//! `avocet test`, `avocet run` and `avocet build`. Instead of failing later inside code
//! generation with an internal message, `check` reports the construct at its source span.
//!
//! Lambdas that remain after outlining are allowed only in inline kernels. A general native
//! closure captures immutable values, and never captures a scoped task capability.

use std::collections::HashSet;

use avocet_diag::{ByteSpan, Diagnostic, ErrorCode, Patch, SourceFile, SpanRole};
use avocet_hir::Ty;
use avocet_parser::UnaryOp;

use crate::kernel_safety::kernel_arg_index;
use crate::mir::{
    MirBlock, MirCallee, MirExpr, MirExprKind, MirFn, MirProgram, MirStmt, MirStringPart,
};

/// Reports every construct in `program` that code generation does not support yet.
pub fn run_codegen_support_pass(
    source: &SourceFile,
    program: &MirProgram,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let mut v = Visitor {
        source,
        out: diagnostics,
        reported: HashSet::new(),
        async_frame: false,
        in_defer: false,
    };
    let fns = program
        .functions
        .iter()
        .chain(program.impls.iter().flat_map(|i| i.methods.iter()));
    for f in fns {
        v.visit_fn(f);
    }
    for t in &program.tests {
        v.async_frame = false;
        v.block(&t.body);
    }
}

struct Visitor<'a, 'd> {
    source: &'a SourceFile,
    out: &'d mut Vec<Diagnostic>,
    /// Hot inlining can copy a body into its callers; report each source span once.
    reported: HashSet<ByteSpan>,
    async_frame: bool,
    in_defer: bool,
}

/// Frame slots use machine words. The backend checks the layouts of heap values.
pub fn native_async_frame_supported(f: &MirFn) -> bool {
    let word = |ty: &Ty| {
        !matches!(
            ty,
            Ty::F32 | Ty::F64 | Ty::U64 | Ty::Map { .. } | Ty::Fn { .. } | Ty::Error
        )
    };
    f.sig.is_async
        && word(&f.cfg.return_type)
        && f.cfg.params.iter().all(|p| !p.is_mut && word(&p.ty))
        && f.cfg.locals.iter().all(|l| word(&l.ty))
        && f.cfg.temps.iter().all(|t| word(&t.ty))
}

impl Visitor<'_, '_> {
    fn visit_fn(&mut self, f: &MirFn) {
        self.async_frame = native_async_frame_supported(f);
        if f.sig.is_async && !self.async_frame && self.reported.insert(f.sig.span) {
            let mut diagnostic = Diagnostic::builder(
                ErrorCode::E4017,
                "Native async frames require supported word-sized values and immutable parameters.",
            )
            .with_span(self.source.diagnostic_span(
                f.sig.span,
                SpanRole::Primary,
                None,
                true,
            ));
            if f.cfg.params.iter().any(|param| param.is_mut) {
                diagnostic = diagnostic.with_patch(Patch::review_unsupported_operation(
                    "Review how the async function returns updates",
                    "Consider passing an owned value and returning its updated state to the caller. Review mutation visibility and cancellation semantics before changing the signature.",
                ));
            }
            self.out.push(diagnostic.build());
        }
        self.block(&f.body);
    }

    fn report(&mut self, expr: &MirExpr, what: &str, label: &str) {
        if !self.reported.insert(expr.span) {
            return;
        }
        self.out.push(
            Diagnostic::builder(
                ErrorCode::E4017,
                format!("Native code generation does not support {what} yet."),
            )
            .with_span(self.source.diagnostic_span(
                expr.span,
                SpanRole::Primary,
                Some(label.to_string()),
                true,
            ))
            .build(),
        );
    }

    fn block(&mut self, b: &MirBlock) {
        for s in &b.stmts {
            self.stmt(s);
        }
        if let Some(t) = &b.tail_expr {
            self.expr(t);
        }
    }

    fn stmt(&mut self, s: &MirStmt) {
        match s {
            MirStmt::Let { value, .. } => self.expr(value),
            MirStmt::Const(_) => {}
            MirStmt::Assign { target, value, .. } => {
                self.expr(target);
                self.expr(value);
            }
            MirStmt::Return { value, .. } => {
                if let Some(v) = value {
                    self.expr(v);
                }
            }
            MirStmt::Assert {
                condition, message, ..
            } => {
                self.expr(condition);
                if let Some(m) = message {
                    self.expr(m);
                }
            }
            MirStmt::While {
                condition, body, ..
            } => {
                self.expr(condition);
                self.block(body);
            }
            MirStmt::For {
                iterable,
                body,
                span,
                ..
            } => {
                if matches!(iterable.ty, Ty::Map { .. }) && self.reported.insert(*span) {
                    self.out.push(
                        Diagnostic::builder(
                            ErrorCode::E4017,
                            "Map iteration is unavailable in native code.",
                        )
                        .with_span(self.source.diagnostic_span(*span, SpanRole::Primary, None, true))
                        .with_patch(Patch::review_unsupported_operation(
                            "Review iteration over explicit keys",
                            "If the caller can supply a list of keys in the required order, iterate over that list and use map lookups inside the loop. Preserve the intended key set and order.",
                        ))
                        .build(),
                    );
                }
                self.expr(iterable);
                self.block(body);
            }
            MirStmt::Defer { body, .. } => {
                let previous = std::mem::replace(&mut self.in_defer, true);
                self.expr(body);
                self.in_defer = previous;
            }
            MirStmt::Expr(e) => self.expr(e),
        }
    }

    fn expr(&mut self, e: &MirExpr) {
        match &e.kind {
            MirExprKind::MapLit(entries) => {
                for entry in entries {
                    self.expr(&entry.key);
                    self.expr(&entry.value);
                }
            }
            MirExprKind::Lambda { body, .. } => {
                self.report(
                    e,
                    "closures with mutable or scoped captures",
                    "capture immutable values",
                );
                self.expr(body);
            }
            MirExprKind::FnRef(_) => {
                self.report(
                    e,
                    "Function values (a function used as a value)",
                    "function used as a value",
                );
            }
            MirExprKind::Call { callee, args } => {
                let kernel_arg = match callee {
                    MirCallee::ImportedFunction { module, name } if module == "task" => {
                        let supported = name.starts_with("__scope$")
                            || name.starts_with("__spawn$")
                            || name.starts_with("__timeout$")
                            || self.async_frame
                                && match name.as_str() {
                                    "sleep_ms" => !self.in_defer && args.len() == 1,
                                    "is_cancelled" => args.is_empty(),
                                    _ => false,
                                };
                        if !supported {
                            self.report(e, "task calls", "task execution");
                        }
                        None
                    }
                    MirCallee::ImportedFunction { module, name } => kernel_arg_index(module, name),
                    _ => None,
                };
                match callee {
                    MirCallee::Method { receiver, .. } => self.expr(receiver),
                    MirCallee::Dynamic(inner) => match &inner.kind {
                        // `s.contains(x)`, `xs.push(v)`: built-in and user methods.
                        MirExprKind::Field { base, .. } => self.expr(base),
                        // `E.Variant(payload)`: tuple-variant constructors.
                        MirExprKind::EnumVariant { .. } => {}
                        // An expression that failed to type-check was reported already.
                        MirExprKind::Error => {}
                        _ if matches!(inner.ty, avocet_hir::Ty::Fn { .. }) => self.expr(inner),
                        _ => self.report(
                            inner,
                            "Calls through a function value",
                            "called through a function value",
                        ),
                    },
                    _ => {}
                }
                for (i, a) in args.iter().enumerate() {
                    if a.pass_by_mut
                        && matches!(
                            callee,
                            MirCallee::Function(_) | MirCallee::ImportedFunction { .. }
                        )
                        && !matches!(a.expr.kind, MirExprKind::Local(_))
                    {
                        self.report(
                            &a.expr,
                            "non-local mutable arguments",
                            "pass a mutable local variable",
                        );
                    }
                    if Some(i) == kernel_arg
                        && let MirExprKind::Lambda { body, .. } = &a.expr.kind
                    {
                        // `std.par` kernels are outlined from the inline lambda.
                        self.expr(body);
                    } else {
                        self.expr(&a.expr);
                    }
                }
            }
            MirExprKind::StringInterp(parts) => {
                for p in parts {
                    if let MirStringPart::Expr { expr, .. } = p {
                        self.expr(expr);
                    }
                }
            }
            MirExprKind::ListLit(es) | MirExprKind::TupleLit(es) => {
                for x in es {
                    self.expr(x);
                }
            }
            MirExprKind::StructLit { fields, .. } => {
                for f in fields {
                    self.expr(&f.value);
                }
            }
            MirExprKind::Match { scrutinee, arms } => {
                self.expr(scrutinee);
                for arm in arms {
                    if let Some(g) = &arm.guard {
                        self.expr(g);
                    }
                    self.expr(&arm.body);
                }
            }
            MirExprKind::Unary { op, operand } => {
                if *op == UnaryOp::Await && (!self.async_frame || self.in_defer) {
                    self.report(e, "'await' expressions", "suspension point");
                }
                self.expr(operand);
            }
            MirExprKind::Binary { left, right, .. } => {
                self.expr(left);
                self.expr(right);
            }
            MirExprKind::Field { base, .. } => self.expr(base),
            MirExprKind::Index { base, index } => {
                self.expr(base);
                self.expr(index);
            }
            MirExprKind::Try(inner) | MirExprKind::Old { inner, .. } => self.expr(inner),
            MirExprKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                self.expr(condition);
                self.block(then_branch);
                if let Some(e) = else_branch {
                    self.expr(e);
                }
            }
            MirExprKind::Block(b) => self.block(b),
            MirExprKind::AsyncBlock(b) => {
                self.report(e, "'async' blocks", "async execution");
                self.block(b);
            }
            MirExprKind::IntLit(_)
            | MirExprKind::FloatLit(_)
            | MirExprKind::StringLit(_)
            | MirExprKind::BoolLit(_)
            | MirExprKind::NoneLit
            | MirExprKind::Local(_)
            | MirExprKind::ConstRef { .. }
            | MirExprKind::ResultRef
            | MirExprKind::EnumVariant { .. }
            | MirExprKind::Error => {}
        }
    }
}
