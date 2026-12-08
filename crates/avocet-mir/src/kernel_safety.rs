//! RFC-0003 §4.3 GPU kernel safety pass (Week 44): `E5010` (`dynamic_rc_in_kernel`).
//!
//! Closures passed to `std.par.map` / `std.par.zip_map` / `std.par.reduce` are outlined by the
//! MLIR backend into `gpu.module` kernels (PTX / SPIR-V) or SIMD loop bodies. The device has no
//! Perceus heap, so a kernel must stay inside the *device-safe subset*:
//!
//! - kernel parameters (list elements) are numeric scalars or `bool`;
//! - captured outer values are scalars — a scalar *read* through a captured heap value
//!   (`cfg.scale`, `xs.len`) gets a `safe_auto_apply` patch hoisting it into a `let`;
//! - no string literals / interpolation, list / map / struct / tuple / closure construction,
//!   `Some` / `Ok` / `Err` boxing, `print`, C / Python calls, closure calls, or nested
//!   `std.par.*` launches;
//! - user functions called from the kernel obey the same rules (checked transitively).

use std::collections::{BTreeMap, HashMap, HashSet};

use avocet_diag::{ByteSpan, Diagnostic, KernelFix, SourceFile, build_dynamic_rc_in_kernel};
use avocet_hir::{FnId, HirLambdaParam, LocalInfo, Ty};

use crate::mir::{
    MirBlock, MirCallee, MirExpr, MirExprKind, MirFn, MirProgram, MirStmt, MirStringPart,
};

/// `std.par` entry points whose closure argument becomes a device kernel, with its position.
pub fn kernel_arg_index(module: &str, name: &str) -> Option<usize> {
    match (module, name) {
        ("std.par", "map") => Some(1),
        ("std.par", "zip_map" | "reduce") => Some(2),
        _ => None,
    }
}

/// Types that exist on the device: fixed-width integers, floats, and `bool`.
pub fn is_device_scalar(ty: &Ty) -> bool {
    matches!(
        ty,
        Ty::I8
            | Ty::I16
            | Ty::I32
            | Ty::I64
            | Ty::U8
            | Ty::U16
            | Ty::U32
            | Ty::U64
            | Ty::F32
            | Ty::F64
            | Ty::Bool
            | Ty::Unit
            | Ty::Error
    )
}

/// Runs the `E5010` kernel safety check over every function, method, and test body.
pub fn run_kernel_safety_pass(
    source: &SourceFile,
    program: &MirProgram,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let fns: HashMap<FnId, &MirFn> = program.functions.iter().map(|f| (f.sig.id, f)).collect();
    let mut outer = OuterWalker {
        source,
        fns: &fns,
        locals: &[],
        stmt_start: 0,
        diagnostics,
    };
    for f in &program.functions {
        outer.locals = &f.locals;
        outer.walk_block(&f.body);
    }
    for imp in &program.impls {
        for m in &imp.methods {
            outer.locals = &m.locals;
            outer.walk_block(&m.body);
        }
    }
    for t in &program.tests {
        outer.locals = &t.locals;
        outer.walk_block(&t.body);
    }
}

// ---------------------------------------------------------------------------------------------
// Outer walk: find `std.par.*` launches and the statement that contains each one.
// ---------------------------------------------------------------------------------------------

struct OuterWalker<'a, 'd> {
    source: &'a SourceFile,
    fns: &'a HashMap<FnId, &'a MirFn>,
    locals: &'a [LocalInfo],
    /// Start offset of the innermost statement being walked (hoisting insertion point).
    stmt_start: usize,
    diagnostics: &'d mut Vec<Diagnostic>,
}

impl OuterWalker<'_, '_> {
    fn walk_block(&mut self, block: &MirBlock) {
        for stmt in &block.stmts {
            let saved = self.stmt_start;
            match stmt {
                MirStmt::Let { value, span, .. } => {
                    self.stmt_start = span.start;
                    self.walk_expr(value);
                }
                MirStmt::Assign {
                    target,
                    value,
                    span,
                    ..
                } => {
                    self.stmt_start = span.start;
                    self.walk_expr(target);
                    self.walk_expr(value);
                }
                MirStmt::Return { value, span } => {
                    self.stmt_start = span.start;
                    if let Some(v) = value {
                        self.walk_expr(v);
                    }
                }
                MirStmt::Assert {
                    condition,
                    message,
                    span,
                } => {
                    self.stmt_start = span.start;
                    self.walk_expr(condition);
                    if let Some(m) = message {
                        self.walk_expr(m);
                    }
                }
                MirStmt::While {
                    condition,
                    body,
                    span,
                } => {
                    self.stmt_start = span.start;
                    self.walk_expr(condition);
                    self.walk_block(body);
                }
                MirStmt::For {
                    iterable,
                    body,
                    span,
                    ..
                } => {
                    self.stmt_start = span.start;
                    self.walk_expr(iterable);
                    self.walk_block(body);
                }
                MirStmt::Defer { body, span } => {
                    self.stmt_start = span.start;
                    self.walk_expr(body);
                }
                MirStmt::Expr(e) => {
                    self.stmt_start = e.span.start;
                    self.walk_expr(e);
                }
                MirStmt::Const(_) => {}
            }
            self.stmt_start = saved;
        }
        if let Some(tail) = &block.tail_expr {
            let saved = self.stmt_start;
            self.stmt_start = tail.span.start;
            self.walk_expr(tail);
            self.stmt_start = saved;
        }
    }

    fn walk_expr(&mut self, expr: &MirExpr) {
        if let MirExprKind::Call { callee, args } = &expr.kind {
            if let MirCallee::ImportedFunction { module, name } = callee
                && let Some(k) = kernel_arg_index(module, name)
            {
                for (i, a) in args.iter().enumerate() {
                    if i == k {
                        self.check_kernel_arg(&a.expr);
                    } else {
                        self.walk_expr(&a.expr);
                    }
                }
                return;
            }
        }
        for c in children(expr) {
            match c {
                Child::Expr(e) => self.walk_expr(e),
                Child::Block(b) => self.walk_block(b),
            }
        }
    }

    fn check_kernel_arg(&mut self, arg: &MirExpr) {
        let mut cx = KernelCx {
            source: self.source,
            fns: self.fns,
            locals: self.locals,
            kernel_span: arg.span,
            violations: Vec::new(),
            reported_locals: HashSet::new(),
            hoists: BTreeMap::new(),
            visiting: HashSet::new(),
        };
        match &arg.kind {
            MirExprKind::Lambda { params, body } => {
                cx.check_params(params);
                cx.visit(body);
            }
            MirExprKind::FnRef(id) => {
                if let Some((span, what)) = cx.probe_fn(*id) {
                    let name = self.fns.get(id).map_or("?", |f| f.sig.name.as_str());
                    cx.violations.push(Violation {
                        span: arg.span,
                        message: format!(
                            "Function '{name}' passed to 'std.par' is not device-safe: {what}."
                        ),
                        label: format!("'{name}' cannot run as a GPU kernel"),
                        callee_site: Some((span, what)),
                        fix: KernelFix::UnsafeCallee,
                    });
                }
            }
            _ => self.walk_expr(arg),
        }
        let KernelCx {
            violations, hoists, ..
        } = cx;
        let mut used: HashSet<String> = self.locals.iter().map(|l| l.name.clone()).collect();
        for (read, (first, base_ty)) in hoists {
            let mut binding = read.replace('.', "_").replace("()", "");
            if used.contains(&binding) {
                let mut n = 2;
                while used.contains(&format!("{binding}_{n}")) {
                    n += 1;
                }
                binding = format!("{binding}_{n}");
            }
            used.insert(binding.clone());
            let base = read.split('.').next().unwrap_or(&read).to_string();
            self.diagnostics.push(build_dynamic_rc_in_kernel(
                self.source,
                format!(
                    "Parallel kernel reads '{read}' through captured heap value '{base}' of type '{base_ty}'; kernels may capture scalars only."
                ),
                first,
                format!("'{base}' ('{base_ty}') would need reference counting on the device"),
                arg.span,
                None,
                KernelFix::HoistScalarCapture {
                    stmt_start: self.stmt_start,
                    read_span: first,
                    binding,
                },
            ));
        }
        for v in violations {
            self.diagnostics.push(build_dynamic_rc_in_kernel(
                self.source,
                v.message,
                v.span,
                v.label,
                arg.span,
                v.callee_site,
                v.fix,
            ));
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Kernel body check
// ---------------------------------------------------------------------------------------------

struct Violation {
    span: ByteSpan,
    message: String,
    label: String,
    callee_site: Option<(ByteSpan, String)>,
    fix: KernelFix,
}

struct KernelCx<'a> {
    source: &'a SourceFile,
    fns: &'a HashMap<FnId, &'a MirFn>,
    /// Locals of the function containing the kernel (to name captures).
    locals: &'a [LocalInfo],
    kernel_span: ByteSpan,
    violations: Vec<Violation>,
    reported_locals: HashSet<usize>,
    /// Scalar reads through captured heap values, keyed by source text (one patch each).
    hoists: BTreeMap<String, (ByteSpan, String)>,
    /// Callees on the current transitive-check stack (recursion guard).
    visiting: HashSet<FnId>,
}

impl<'a> KernelCx<'a> {
    fn push(&mut self, span: ByteSpan, message: String, label: impl Into<String>, fix: KernelFix) {
        self.violations.push(Violation {
            span,
            message,
            label: label.into(),
            callee_site: None,
            fix,
        });
    }

    fn check_params(&mut self, params: &[HirLambdaParam]) {
        for p in params {
            if !is_device_scalar(&p.ty) {
                self.push(
                    p.span,
                    format!(
                        "Parallel kernel parameter '{}' has non-numeric type '{}'; 'std.par' kernels operate on numeric list elements.",
                        p.name, p.ty
                    ),
                    format!("'{}' would be a heap reference on the device", p.ty),
                    KernelFix::NonNumericElements,
                );
            }
        }
    }

    /// Looks up an outer local captured by the kernel (declared outside the kernel span).
    fn captured(&self, id: usize) -> Option<&'a LocalInfo> {
        let locals: &'a [LocalInfo] = self.locals;
        let info = locals.iter().find(|l| l.id.0 == id)?;
        let k = self.kernel_span;
        let inside = info.decl_span.start >= k.start && info.decl_span.end <= k.end;
        (!inside).then_some(info)
    }

    /// If `expr` is a scalar read rooted at a captured heap local (`cfg.scale`, `xs.len`,
    /// `xs.len()`), returns that local.
    fn hoistable_root(&self, expr: &MirExpr) -> Option<&'a LocalInfo> {
        if !is_device_scalar(&expr.ty) {
            return None;
        }
        let mut cur = expr;
        loop {
            match &cur.kind {
                MirExprKind::Field { base, .. } => cur = base,
                MirExprKind::Call {
                    callee: MirCallee::Method { receiver, .. },
                    args,
                } if args.is_empty() => cur = receiver,
                MirExprKind::Local(id) => {
                    let info = self.captured(id.0)?;
                    return (!is_device_scalar(&info.ty)).then_some(info);
                }
                _ => return None,
            }
        }
    }

    fn visit_block(&mut self, block: &MirBlock) {
        for stmt in &block.stmts {
            match stmt {
                MirStmt::Let { value, .. } | MirStmt::Defer { body: value, .. } => {
                    self.visit(value);
                }
                MirStmt::Assign { target, value, .. } => {
                    self.visit(target);
                    self.visit(value);
                }
                MirStmt::Return { value, .. } => {
                    if let Some(v) = value {
                        self.visit(v);
                    }
                }
                MirStmt::Assert {
                    condition, message, ..
                } => {
                    self.visit(condition);
                    if let Some(m) = message {
                        self.visit(m);
                    }
                }
                MirStmt::While {
                    condition, body, ..
                } => {
                    self.visit(condition);
                    self.visit_block(body);
                }
                MirStmt::For { iterable, body, .. } => {
                    self.visit(iterable);
                    self.visit_block(body);
                }
                MirStmt::Expr(e) => self.visit(e),
                MirStmt::Const(_) => {}
            }
        }
        if let Some(tail) = &block.tail_expr {
            self.visit(tail);
        }
    }

    fn visit(&mut self, expr: &MirExpr) {
        let span = expr.span;
        let ty = &expr.ty;
        match &expr.kind {
            MirExprKind::StringLit(_) | MirExprKind::StringInterp(_) => {
                let what = if matches!(expr.kind, MirExprKind::StringInterp(_)) {
                    "string interpolation"
                } else {
                    "a string literal"
                };
                self.push(
                    span,
                    format!(
                        "Parallel kernel allocates a heap string ({what}); 'std.par' closures must stay allocation-free."
                    ),
                    "heap string allocated inside the kernel",
                    KernelFix::StringFormatting,
                );
            }
            MirExprKind::ListLit(_)
            | MirExprKind::MapLit(_)
            | MirExprKind::StructLit { .. }
            | MirExprKind::Lambda { .. } => {
                let what = match &expr.kind {
                    MirExprKind::ListLit(_) => "a list",
                    MirExprKind::MapLit(_) => "a map",
                    MirExprKind::Lambda { .. } => "a closure",
                    _ => "a struct",
                };
                self.push(
                    span,
                    format!(
                        "Parallel kernel allocates {what} of type '{ty}'; 'std.par' closures must stay allocation-free."
                    ),
                    format!("'{ty}' allocated on the heap inside the kernel"),
                    KernelFix::HeapAllocation,
                );
            }
            MirExprKind::TupleLit(_) | MirExprKind::EnumVariant { .. } if !is_device_scalar(ty) => {
                self.push(
                    span,
                    format!(
                        "Parallel kernel builds a value of non-scalar type '{ty}'; kernels return one scalar per element."
                    ),
                    format!("'{ty}' is not a device scalar"),
                    KernelFix::HeapAllocation,
                );
            }
            MirExprKind::Local(id) => {
                if let Some(info) = self.captured(id.0)
                    && !is_device_scalar(&info.ty)
                    && self.reported_locals.insert(id.0)
                {
                    let (name, lty) = (info.name.clone(), info.ty.clone());
                    self.push(
                        span,
                        format!(
                            "Parallel kernel captures heap value '{name}' of type '{lty}'; kernels may capture scalars only."
                        ),
                        format!("'{name}' ('{lty}') would need reference counting on the device"),
                        KernelFix::CapturedHeapValue,
                    );
                }
            }
            MirExprKind::ConstRef { name, .. } if !is_device_scalar(ty) => {
                self.push(
                    span,
                    format!(
                        "Parallel kernel reads constant '{name}' of heap type '{ty}'; kernels may use scalar constants only."
                    ),
                    format!("'{ty}' lives on the host heap"),
                    KernelFix::CapturedHeapValue,
                );
            }
            MirExprKind::FnRef(_) => {
                self.push(
                    span,
                    "Parallel kernel creates a function value; kernels cannot hold closures."
                        .to_string(),
                    "function value inside the kernel",
                    KernelFix::IndirectCall,
                );
            }
            MirExprKind::AsyncBlock(_) => {
                self.push(
                    span,
                    "Parallel kernel starts an async block; kernels cannot spawn tasks."
                        .to_string(),
                    "async task inside the kernel",
                    KernelFix::IndirectCall,
                );
            }
            MirExprKind::Field { .. } if self.hoistable_root(expr).is_some() => {
                self.record_hoist(expr);
            }
            MirExprKind::Call { callee, args } => self.visit_call(expr, callee, args),
            _ => {
                for c in children(expr) {
                    match c {
                        Child::Expr(e) => self.visit(e),
                        Child::Block(b) => self.visit_block(b),
                    }
                }
            }
        }
    }

    fn record_hoist(&mut self, expr: &MirExpr) {
        let Some(root) = self.hoistable_root(expr) else {
            return;
        };
        let (root_id, root_ty) = (root.id.0, root.ty.to_string());
        let text = self.source.slice(expr.span).trim().to_string();
        self.reported_locals.insert(root_id);
        self.hoists.entry(text).or_insert((expr.span, root_ty));
    }

    fn visit_call(&mut self, expr: &MirExpr, callee: &MirCallee, args: &[crate::mir::MirCallArg]) {
        let span = expr.span;
        let ty = &expr.ty;
        match callee {
            MirCallee::BuiltinPrint => {
                self.push(
                    span,
                    "Parallel kernel calls 'print'; GPU threads cannot perform host I/O."
                        .to_string(),
                    "host system call inside the kernel",
                    KernelFix::HostCall,
                );
                return;
            }
            MirCallee::BuiltinOk | MirCallee::BuiltinErr | MirCallee::BuiltinSome => {
                self.push(
                    span,
                    format!(
                        "Parallel kernel boxes a value into '{ty}'; kernels return one scalar per element."
                    ),
                    format!("'{ty}' is not a device scalar"),
                    KernelFix::HeapAllocation,
                );
                return;
            }
            MirCallee::Dynamic(_) => {
                self.push(
                    span,
                    "Parallel kernel calls a closure value; kernels cannot make indirect calls."
                        .to_string(),
                    "indirect call inside the kernel",
                    KernelFix::IndirectCall,
                );
                return;
            }
            MirCallee::ImportedFunction { module, name } => {
                if kernel_arg_index(module, name).is_some() {
                    self.push(
                        span,
                        format!(
                            "Parallel kernel launches nested parallel work ('{module}.{name}'); kernels cannot launch kernels."
                        ),
                        "nested 'std.par' call inside the kernel",
                        KernelFix::IndirectCall,
                    );
                    return;
                }
                if avocet_ffi::is_foreign_module(module) {
                    self.push(
                        span,
                        format!(
                            "Parallel kernel calls foreign function '{name}' from '{module}'; GPU threads cannot call C or Python."
                        ),
                        "foreign call inside the kernel",
                        KernelFix::HostCall,
                    );
                    return;
                }
            }
            MirCallee::Method { .. } => {
                if args.is_empty() && self.hoistable_root(expr).is_some() {
                    self.record_hoist(expr);
                    return;
                }
            }
            MirCallee::Function(id) => {
                if let Some((site, what)) = self.probe_fn(*id) {
                    let name = self.fns.get(id).map_or("?", |f| f.sig.name.as_str());
                    self.violations.push(Violation {
                        span,
                        message: format!(
                            "Parallel kernel calls '{name}', which is not device-safe: {what}."
                        ),
                        label: format!("'{name}' cannot run on the device"),
                        callee_site: Some((site, what)),
                        fix: KernelFix::UnsafeCallee,
                    });
                    return;
                }
            }
            MirCallee::BuiltinCast(_) => {}
        }
        if !is_device_scalar(ty) {
            let fix = if matches!(ty, Ty::Str) {
                KernelFix::StringFormatting
            } else {
                KernelFix::HeapAllocation
            };
            self.push(
                span,
                format!(
                    "Parallel kernel produces a value of heap type '{ty}'; 'std.par' closures must stay allocation-free."
                ),
                format!("'{ty}' allocated on the heap inside the kernel"),
                fix,
            );
            return;
        }
        if let MirCallee::Method { receiver, .. } = callee {
            self.visit(receiver);
        }
        for a in args {
            self.visit(&a.expr);
        }
    }

    /// Checks a user function called from (or passed as) a kernel. Returns the first unsafe
    /// construct inside it as `(span, description)`.
    fn probe_fn(&mut self, id: FnId) -> Option<(ByteSpan, String)> {
        let f = *self.fns.get(&id)?;
        if let Some(p) = f.sig.params.iter().find(|p| !is_device_scalar(&p.ty)) {
            return Some((
                f.sig.span,
                format!("parameter '{}' has heap type '{}'", p.name, p.ty),
            ));
        }
        if !is_device_scalar(&f.sig.return_type) {
            return Some((
                f.sig.span,
                format!("it returns heap type '{}'", f.sig.return_type),
            ));
        }
        if !self.visiting.insert(id) {
            return None;
        }
        let mut sub = KernelCx {
            source: self.source,
            fns: self.fns,
            locals: &f.locals,
            // Every local of the callee is its own (nothing is captured).
            kernel_span: ByteSpan::new(0, usize::MAX),
            violations: Vec::new(),
            reported_locals: HashSet::new(),
            hoists: BTreeMap::new(),
            visiting: std::mem::take(&mut self.visiting),
        };
        sub.visit_block(&f.body);
        self.visiting = std::mem::take(&mut sub.visiting);
        self.visiting.remove(&id);
        sub.violations
            .into_iter()
            .next()
            .map(|v| (v.span, v.label))
            .or_else(|| {
                sub.hoists
                    .into_iter()
                    .next()
                    .map(|(t, (s, _))| (s, format!("reads '{t}' from the heap")))
            })
    }
}

// ---------------------------------------------------------------------------------------------
// Structural traversal
// ---------------------------------------------------------------------------------------------

enum Child<'a> {
    Expr(&'a MirExpr),
    Block(&'a MirBlock),
}

/// Direct sub-expressions and sub-blocks of `expr`, in evaluation order.
fn children(expr: &MirExpr) -> Vec<Child<'_>> {
    use Child::{Block as B, Expr as E};
    match &expr.kind {
        MirExprKind::StringInterp(parts) => parts
            .iter()
            .filter_map(|p| match p {
                MirStringPart::Expr { expr, .. } => Some(E(expr)),
                MirStringPart::Literal(_) => None,
            })
            .collect(),
        MirExprKind::ListLit(items) | MirExprKind::TupleLit(items) => items.iter().map(E).collect(),
        MirExprKind::MapLit(entries) => entries
            .iter()
            .flat_map(|e| [E(&e.key), E(&e.value)])
            .collect(),
        MirExprKind::StructLit { fields, .. } => fields.iter().map(|f| E(&f.value)).collect(),
        MirExprKind::Lambda { body, .. } => vec![E(body)],
        MirExprKind::Match { scrutinee, arms } => {
            let mut out = vec![E(scrutinee.as_ref())];
            for arm in arms {
                if let Some(g) = &arm.guard {
                    out.push(E(g));
                }
                out.push(E(&arm.body));
            }
            out
        }
        MirExprKind::Unary { operand, .. } => vec![E(operand)],
        MirExprKind::Binary { left, right, .. } => vec![E(left), E(right)],
        MirExprKind::Call { callee, args } => {
            let mut out = match callee {
                MirCallee::Method { receiver, .. } => vec![E(receiver.as_ref())],
                MirCallee::Dynamic(inner) => vec![E(inner.as_ref())],
                _ => Vec::new(),
            };
            out.extend(args.iter().map(|a| E(&a.expr)));
            out
        }
        MirExprKind::Field { base, .. } => vec![E(base)],
        MirExprKind::Index { base, index } => vec![E(base), E(index)],
        MirExprKind::Try(inner) | MirExprKind::Old { inner, .. } => vec![E(inner)],
        MirExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            let mut out = vec![E(condition.as_ref()), B(then_branch)];
            if let Some(e) = else_branch {
                out.push(E(e));
            }
            out
        }
        MirExprKind::Block(b) | MirExprKind::AsyncBlock(b) => vec![B(b)],
        MirExprKind::IntLit(_)
        | MirExprKind::FloatLit(_)
        | MirExprKind::StringLit(_)
        | MirExprKind::BoolLit(_)
        | MirExprKind::NoneLit
        | MirExprKind::Local(_)
        | MirExprKind::ConstRef { .. }
        | MirExprKind::FnRef(_)
        | MirExprKind::ResultRef
        | MirExprKind::EnumVariant { .. }
        | MirExprKind::Error => Vec::new(),
    }
}
