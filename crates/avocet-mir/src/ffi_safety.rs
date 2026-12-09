//! RFC-0004 FFI safety pass (Week 41): static enforcement of the memory pinning rules at the
//! C / Python boundary.
//!
//! - **`E6010` (`ffi_view_escape`, rule 3)**: `ffi.View<T>` borrows foreign memory and follows
//!   second-class reference rules. Returning it (directly or inside `Ok`/`Some`/tuples),
//!   storing it in a struct literal, or declaring it in a struct/enum/function signature is
//!   rejected with a `safe_auto_apply` `.to_owned()` copy patch where an expression exists.
//! - **`E6022` (`ffi_unchecked_null`)**: C `T*` results are `ffi.Ptr<T>?`. Using one where a
//!   non-null `ffi.Ptr<T>` is required (`ffi.c_str_view`, `ffi.Ptr<T>` parameters, typed
//!   `let`, returns) without `?` / `??` is rejected with a `?? return <fallback>` guard patch.
//! - **`W6030` (`ffi_missing_defer`, rule 4)**: C resource creators (`*_open`, `*_create`,
//!   `malloc`, ...) and `ffi.pin` guards must be released through `defer`, otherwise early
//!   returns, `?` propagation, and task cancellation leak native resources or leave buffers
//!   pinned forever.
//!
//! Rules 1–2 (scope auto-pinning and CoW on pinned buffers) are implemented by the CFG
//! builder (`ffi_pin` / `ffi_unpin`) and `avocet-rt` (`avocet_pin_enter` / `_exit`).

use std::collections::{HashMap, HashSet};

use avocet_diag::{
    ByteSpan, Diagnostic, NullGuardFallback, NullGuardSite, SourceFile, build_ffi_missing_defer,
    build_ffi_null_unchecked, build_ffi_view_escape,
};
use avocet_ffi::{FFI_BUILTIN_MODULE, FFI_PIN_GUARD, FFI_PTR, FFI_VIEW, ResourceRole};
use avocet_hir::{FnId, HirEnum, HirEnumVariantKind, LocalId, LocalInfo, Ty};

use crate::mir::{MirBlock, MirCallee, MirExpr, MirExprKind, MirProgram, MirStmt, MirStringPart};

/// Runs the RFC-0004 FFI safety checks (`E6010`, `E6022`, `W6030`) over `program`.
pub fn run_ffi_safety_pass(
    source: &SourceFile,
    program: &MirProgram,
    diagnostics: &mut Vec<Diagnostic>,
) {
    check_declarations(source, program, diagnostics);

    let ctx = ProgramCtx::new(program);
    for f in &program.functions {
        let ret_declares_view = contains_view(&f.sig.return_type);
        if let Some(view_ty) = find_view(&f.sig.return_type) {
            diagnostics.push(build_ffi_view_escape(
                source,
                format!(
                    "Function '{}' cannot return foreign view type '{view_ty}'; return an owned value instead.",
                    f.sig.name
                ),
                f.sig.span,
                format!("'{view_ty}' cannot escape via function return (RFC-0004 rule 3)"),
                None,
                None,
            ));
        }
        FnChecker::new(
            source,
            &ctx,
            &f.locals,
            &f.sig.return_type,
            ret_declares_view,
            diagnostics,
        )
        .check_body(&f.body);
    }
    for imp in &program.impls {
        for m in &imp.methods {
            let ret_declares_view = contains_view(&m.sig.return_type);
            FnChecker::new(
                source,
                &ctx,
                &m.locals,
                &m.sig.return_type,
                ret_declares_view,
                diagnostics,
            )
            .check_body(&m.body);
        }
    }
    for t in &program.tests {
        FnChecker::new(source, &ctx, &t.locals, &Ty::Unit, false, diagnostics).check_body(&t.body);
    }
}

// ---------------------------------------------------------------------------------------------
// Type helpers
// ---------------------------------------------------------------------------------------------

fn find_view(ty: &Ty) -> Option<String> {
    match ty {
        Ty::Named { name, args } if name == FFI_VIEW => (!args.is_empty()).then(|| ty.to_string()),
        Ty::Named { args, .. } => args.iter().find_map(find_view),
        Ty::List(inner) | Ty::Optional(inner) => find_view(inner),
        Ty::Map { key, value } => find_view(key).or_else(|| find_view(value)),
        Ty::Result { ok, err } => find_view(ok).or_else(|| find_view(err)),
        Ty::Tuple(elems) => elems.iter().find_map(find_view),
        Ty::Fn { params, ret } => params.iter().find_map(find_view).or_else(|| find_view(ret)),
        _ => None,
    }
}

fn contains_view(ty: &Ty) -> bool {
    find_view(ty).is_some()
}

fn is_ptr(ty: &Ty) -> bool {
    matches!(ty, Ty::Named { name, .. } if name == FFI_PTR)
}

fn is_nullable_ptr(ty: &Ty) -> bool {
    matches!(ty, Ty::Optional(inner) if is_ptr(inner))
}

fn is_pin_guard(ty: &Ty) -> bool {
    matches!(ty, Ty::Named { name, .. } if name == FFI_PIN_GUARD)
}

/// Descends through `Ok(..)` / `Err(..)` / `Some(..)` / tuple / `if` / block wrappers to the
/// innermost expression whose own type is `ffi.View<T>` (the precise `.to_owned()` target).
fn innermost_view_expr(expr: &MirExpr) -> Option<&MirExpr> {
    if matches!(&expr.ty, Ty::Named { name, .. } if name == FFI_VIEW) {
        return Some(expr);
    }
    match &expr.kind {
        MirExprKind::Call {
            callee: MirCallee::BuiltinOk | MirCallee::BuiltinErr | MirCallee::BuiltinSome,
            args,
        } => args.iter().find_map(|a| innermost_view_expr(&a.expr)),
        MirExprKind::TupleLit(elems) => elems.iter().find_map(innermost_view_expr),
        MirExprKind::Block(b) => b.tail_expr.as_deref().and_then(innermost_view_expr),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------
// Declarations: struct fields / enum payloads must not hold `ffi.View<T>`
// ---------------------------------------------------------------------------------------------

fn check_declarations(source: &SourceFile, program: &MirProgram, out: &mut Vec<Diagnostic>) {
    for s in &program.structs {
        for field in &s.fields {
            if let Some(view_ty) = find_view(&field.ty) {
                out.push(build_ffi_view_escape(
                    source,
                    format!(
                        "Struct '{}' field '{}' cannot store foreign view type '{view_ty}'.",
                        s.name, field.name
                    ),
                    field.span,
                    format!("'{view_ty}' borrows C/Python memory and cannot be stored"),
                    Some((s.span, format!("in struct '{}'", s.name))),
                    None,
                ));
            }
        }
    }
    for e in &program.enums {
        for variant in &e.variants {
            let tys: Vec<&Ty> = match &variant.kind {
                HirEnumVariantKind::Unit => Vec::new(),
                HirEnumVariantKind::Tuple(tys) => tys.iter().collect(),
                HirEnumVariantKind::Struct(fields) => fields.iter().map(|f| &f.ty).collect(),
            };
            if let Some(view_ty) = tys.into_iter().find_map(find_view) {
                out.push(build_ffi_view_escape(
                    source,
                    format!(
                        "Enum '{}' variant '{}' cannot store foreign view type '{view_ty}'.",
                        e.name, variant.name
                    ),
                    variant.span,
                    format!("'{view_ty}' borrows C/Python memory and cannot be stored"),
                    Some((e.span, format!("in enum '{}'", e.name))),
                    None,
                ));
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Per-function checker
// ---------------------------------------------------------------------------------------------

struct ProgramCtx<'p> {
    /// Parameter types of every top-level function (for `ffi.Ptr<T>` argument checks).
    fn_params: HashMap<FnId, Vec<Ty>>,
    /// Foreign module path → source alias (`c:sqlite3.h` → `sqlite`) for patch text.
    foreign_aliases: HashMap<String, String>,
    enums: &'p [HirEnum],
}

impl<'p> ProgramCtx<'p> {
    fn new(program: &'p MirProgram) -> Self {
        let fn_params = program
            .functions
            .iter()
            .map(|f| {
                (
                    f.sig.id,
                    f.sig.params.iter().map(|p| p.ty.clone()).collect(),
                )
            })
            .collect();
        let foreign_aliases = program
            .imports
            .iter()
            .filter_map(|u| {
                u.foreign
                    .as_ref()
                    .map(|f| (f.module.clone(), u.alias.clone()))
            })
            .collect();
        Self {
            fn_params,
            foreign_aliases,
            enums: &program.enums,
        }
    }
}

/// A C resource creator call or `ffi.pin` guard acquisition awaiting a deferred release.
struct Acquisition {
    kind: AcquireKind,
    call_span: ByteSpan,
    /// End offset of the enclosing statement (where a `defer` line is inserted).
    stmt_end: usize,
    /// Handle variable the release should receive, if it can be determined.
    handle: Option<String>,
}

enum AcquireKind {
    CResource {
        module: String,
        creator: String,
        suggested_release: String,
    },
    PinGuard,
}

#[derive(Default)]
struct ReleaseSites {
    /// `(module, releaser fn)` calls inside `defer` bodies.
    deferred_c: Vec<(String, String)>,
    /// `(module, releaser fn, span)` calls outside `defer` bodies.
    manual_c: Vec<(String, String, ByteSpan)>,
    /// Guard locals released with `g.release()` inside `defer`.
    deferred_guards: HashSet<LocalId>,
    /// Guard locals released manually (`g.release()` outside `defer`).
    manual_guards: HashMap<LocalId, ByteSpan>,
    /// Guard locals whose ownership leaves the function (returned, stored, passed to C).
    transferred_guards: HashSet<LocalId>,
}

struct FnChecker<'a, 'p> {
    source: &'a SourceFile,
    ctx: &'a ProgramCtx<'p>,
    locals: &'a [LocalInfo],
    return_type: &'a Ty,
    ret_declares_view: bool,
    diagnostics: &'a mut Vec<Diagnostic>,
    /// `let` initializer of each immutable local: `(value span, value is a literal 'none')`.
    let_inits: HashMap<LocalId, (ByteSpan, bool)>,
    acquisitions: Vec<Acquisition>,
    guard_locals: HashMap<LocalId, usize>,
    releases: ReleaseSites,
    defer_depth: usize,
    reported_null_uses: HashSet<(usize, usize)>,
}

impl<'a, 'p> FnChecker<'a, 'p> {
    fn new(
        source: &'a SourceFile,
        ctx: &'a ProgramCtx<'p>,
        locals: &'a [LocalInfo],
        return_type: &'a Ty,
        ret_declares_view: bool,
        diagnostics: &'a mut Vec<Diagnostic>,
    ) -> Self {
        Self {
            source,
            ctx,
            locals,
            return_type,
            ret_declares_view,
            diagnostics,
            let_inits: HashMap::new(),
            acquisitions: Vec::new(),
            guard_locals: HashMap::new(),
            releases: ReleaseSites::default(),
            defer_depth: 0,
            reported_null_uses: HashSet::new(),
        }
    }

    fn check_body(mut self, body: &MirBlock) {
        self.check_block(body);
        if let Some(tail) = &body.tail_expr {
            self.check_escaping_return(tail);
        }
        self.report_missing_defers();
    }

    fn local_name(&self, id: LocalId) -> &str {
        self.locals.get(id.0).map_or("value", |l| l.name.as_str())
    }

    fn check_block(&mut self, block: &MirBlock) {
        for stmt in &block.stmts {
            self.check_stmt(stmt);
        }
        if let Some(tail) = &block.tail_expr {
            self.check_expr(tail);
        }
    }

    fn check_stmt(&mut self, stmt: &MirStmt) {
        match stmt {
            MirStmt::Let {
                local_id,
                value,
                span,
            } => {
                let is_mut = self.locals.get(local_id.0).is_some_and(|l| l.is_mut);
                if !is_mut {
                    self.let_inits.insert(
                        *local_id,
                        (value.span, matches!(value.kind, MirExprKind::NoneLit)),
                    );
                }
                // Record acquisitions at the outermost statement first so the `defer` patch
                // lands after the whole `let`, not inside a nested `ffi { }` block.
                self.note_acquisitions(value, span.end, Some(*local_id));
                self.check_expr(value);
                // `let p: ffi.Ptr<T> = nullable_ptr` (type annotation demands non-null).
                if let Some(local_ty) = self.locals.get(local_id.0).map(|l| l.ty.clone())
                    && is_ptr(&local_ty)
                {
                    self.check_null_use(value, "initializes a non-null 'ffi.Ptr<T>' binding");
                }
            }
            MirStmt::Assign {
                target,
                value,
                span,
                ..
            } => {
                self.note_acquisitions(value, span.end, None);
                self.check_expr(target);
                self.check_expr(value);
                if is_ptr(&target.ty) {
                    self.check_null_use(value, "is assigned to a non-null 'ffi.Ptr<T>' place");
                }
            }
            MirStmt::Return { value: Some(v), .. } => {
                self.check_expr(v);
                self.check_escaping_return(v);
            }
            MirStmt::Return { value: None, .. } | MirStmt::Const(_) => {}
            MirStmt::Assert {
                condition, message, ..
            } => {
                self.check_expr(condition);
                if let Some(m) = message {
                    self.check_expr(m);
                }
            }
            MirStmt::While {
                condition, body, ..
            } => {
                self.check_expr(condition);
                self.check_block(body);
            }
            MirStmt::For { iterable, body, .. } => {
                self.check_expr(iterable);
                self.check_block(body);
            }
            MirStmt::Defer { body, .. } => {
                self.defer_depth += 1;
                self.check_expr(body);
                self.defer_depth -= 1;
            }
            MirStmt::Expr(e) => {
                self.note_acquisitions(e, e.span.end, None);
                self.check_expr(e);
            }
        }
    }

    /// Records C resource creators / `ffi.pin` guards acquired by a statement's value.
    fn note_acquisitions(&mut self, value: &MirExpr, stmt_end: usize, bound: Option<LocalId>) {
        if self.defer_depth > 0 {
            return;
        }
        let mut found: Vec<Acquisition> = Vec::new();
        visit_expr(value, &mut |e| {
            let MirExprKind::Call {
                callee: MirCallee::ImportedFunction { module, name },
                args,
            } = &e.kind
            else {
                return;
            };
            if module == FFI_BUILTIN_MODULE && name == "pin" {
                found.push(Acquisition {
                    kind: AcquireKind::PinGuard,
                    call_span: e.span,
                    stmt_end,
                    handle: None,
                });
                return;
            }
            // Python objects are garbage collected: resource pairing applies to C imports only.
            if !module.starts_with(avocet_ffi::C_MODULE_PREFIX) {
                return;
            }
            if let Some(ResourceRole::Creator { suggested_release }) =
                avocet_ffi::classify_resource_fn(name)
            {
                // Out-parameter creators (`sqlite3_open(path, ffi.addr_of(db))`) hand the
                // resource back through the `addr_of` target.
                let out_param = args.iter().find_map(|a| match &a.expr.kind {
                    MirExprKind::Call {
                        callee: MirCallee::ImportedFunction { module, name },
                        args: inner,
                    } if module == FFI_BUILTIN_MODULE && name == "addr_of" => {
                        inner.first().and_then(|x| match &x.expr.kind {
                            MirExprKind::Local(id) => Some(*id),
                            _ => None,
                        })
                    }
                    _ => None,
                });
                found.push(Acquisition {
                    kind: AcquireKind::CResource {
                        module: module.clone(),
                        creator: name.clone(),
                        suggested_release,
                    },
                    call_span: e.span,
                    stmt_end,
                    handle: out_param.map(|id| id.0.to_string()),
                });
            }
        });
        for mut acq in found {
            if self
                .acquisitions
                .iter()
                .any(|a| a.call_span == acq.call_span)
            {
                continue;
            }
            // Resolve handle names: out-param local, else the bound `let` local.
            acq.handle = match (&acq.kind, acq.handle.take(), bound) {
                (AcquireKind::CResource { .. }, Some(out_id), _) => out_id
                    .parse::<usize>()
                    .ok()
                    .map(|i| self.local_name(LocalId(i)).to_string()),
                (_, None, Some(id)) => Some(self.local_name(id).to_string()),
                _ => None,
            };
            if let (AcquireKind::PinGuard, Some(id)) = (&acq.kind, bound) {
                self.guard_locals.insert(id, self.acquisitions.len());
            }
            self.acquisitions.push(acq);
        }
    }

    fn check_expr(&mut self, expr: &MirExpr) {
        match &expr.kind {
            MirExprKind::Call { callee, args } => {
                match callee {
                    // E6022: `ffi.c_str_view(p)` dereferences `p`.
                    MirCallee::ImportedFunction { module, name }
                        if module == FFI_BUILTIN_MODULE && name == "c_str_view" =>
                    {
                        if let Some(a) = args.first() {
                            self.check_null_use(&a.expr, "is dereferenced by 'ffi.c_str_view'");
                        }
                    }
                    // E6022: Avocet functions declaring a non-null `ffi.Ptr<T>` parameter.
                    MirCallee::Function(id) => {
                        if let Some(params) = self.ctx.fn_params.get(id) {
                            for (a, pty) in args.iter().zip(params.iter()) {
                                if is_ptr(pty) {
                                    self.check_null_use(
                                        &a.expr,
                                        "is passed to a non-null 'ffi.Ptr<T>' parameter",
                                    );
                                }
                            }
                        }
                    }
                    // W6030 bookkeeping: releasers and guard releases.
                    MirCallee::ImportedFunction { module, name }
                        if module.starts_with(avocet_ffi::C_MODULE_PREFIX) =>
                    {
                        if matches!(
                            avocet_ffi::classify_resource_fn(name),
                            Some(ResourceRole::Releaser)
                        ) {
                            if self.defer_depth > 0 {
                                self.releases
                                    .deferred_c
                                    .push((module.clone(), name.clone()));
                            } else {
                                self.releases.manual_c.push((
                                    module.clone(),
                                    name.clone(),
                                    expr.span,
                                ));
                            }
                        }
                        // Passing a guard to C transfers release responsibility to C.
                        for a in args {
                            if let MirExprKind::Local(id) = &a.expr.kind
                                && is_pin_guard(&a.expr.ty)
                            {
                                self.releases.transferred_guards.insert(*id);
                            }
                        }
                    }
                    MirCallee::Method {
                        receiver, method, ..
                    } if method == "release" && is_pin_guard(&receiver.ty) => {
                        if let MirExprKind::Local(id) = &receiver.kind {
                            if self.defer_depth > 0 {
                                self.releases.deferred_guards.insert(*id);
                            } else {
                                self.releases.manual_guards.insert(*id, expr.span);
                            }
                        }
                    }
                    _ => {}
                }
                if let MirCallee::Method { receiver, .. } | MirCallee::Dynamic(receiver) = callee {
                    self.check_expr(receiver);
                }
                for a in args {
                    self.check_expr(&a.expr);
                }
            }
            MirExprKind::StructLit { fields, .. } => {
                for f in fields {
                    self.check_expr(&f.value);
                    if let Some(view_ty) = find_view(&f.value.ty) {
                        let target = innermost_view_expr(&f.value).map(|e| e.span);
                        self.diagnostics.push(build_ffi_view_escape(
                            self.source,
                            format!(
                                "Struct field '{}' cannot store foreign view '{view_ty}'; copy it with '.to_owned()'.",
                                f.name
                            ),
                            f.value.span,
                            format!("'{view_ty}' would outlive the foreign memory it borrows"),
                            None,
                            target,
                        ));
                    }
                    if let MirExprKind::Local(id) = &f.value.kind
                        && is_pin_guard(&f.value.ty)
                    {
                        self.releases.transferred_guards.insert(*id);
                    }
                }
            }
            // Nested blocks (`ffi { }`, `?? return ...`, `if` branches) keep statement-level
            // tracking: `let` initializers, `return` escapes, and `defer` depth.
            MirExprKind::Block(b) | MirExprKind::AsyncBlock(b) => self.check_block(b),
            MirExprKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                self.check_expr(condition);
                self.check_block(then_branch);
                if let Some(e) = else_branch {
                    self.check_expr(e);
                }
            }
            _ => visit_children(expr, &mut |child| self.check_expr(child)),
        }
    }

    /// `E6010` for returned values that carry an `ffi.View<T>` (unless the signature itself
    /// already declared the view, which is reported once at the signature).
    fn check_escaping_return(&mut self, value: &MirExpr) {
        if let MirExprKind::Local(id) = &value.kind
            && is_pin_guard(&value.ty)
        {
            self.releases.transferred_guards.insert(*id);
        }
        if is_ptr(self.return_type) {
            self.check_null_use(value, "is returned as a non-null 'ffi.Ptr<T>'");
        }
        if self.ret_declares_view {
            return;
        }
        if let Some(view_ty) = find_view(&value.ty) {
            let target = innermost_view_expr(value).map(|e| e.span);
            self.diagnostics.push(build_ffi_view_escape(
                self.source,
                format!(
                    "Cannot return foreign view '{view_ty}': it borrows C/Python memory that is only valid inside this function."
                ),
                target.unwrap_or(value.span),
                format!("'{view_ty}' escapes via return (RFC-0004 rule 3)"),
                None,
                target,
            ));
        }
    }

    /// `E6022` when `value` is a nullable `ffi.Ptr<T>?` reaching a non-null use.
    fn check_null_use(&mut self, value: &MirExpr, use_desc: &str) {
        if !is_nullable_ptr(&value.ty) {
            return;
        }
        if !self
            .reported_null_uses
            .insert((value.span.start, value.span.end))
        {
            return;
        }
        let (subject, decl_span, site) = match &value.kind {
            MirExprKind::Local(id) => {
                let name = self.local_name(*id).to_string();
                let decl = self.locals.get(id.0).map(|l| l.decl_span);
                let site = match self.let_inits.get(id) {
                    Some((init_span, false)) => NullGuardSite::AfterInitializer(init_span.end),
                    _ => NullGuardSite::WrapUse(value.span),
                };
                (name, decl, site)
            }
            _ => (
                self.source.slice(value.span).trim().to_string(),
                None,
                NullGuardSite::WrapUse(value.span),
            ),
        };
        let fallback = self.null_guard_fallback();
        self.diagnostics.push(build_ffi_null_unchecked(
            self.source,
            &subject,
            value.span,
            format!("'{subject}' may be NULL here and {use_desc}"),
            decl_span,
            site,
            fallback,
        ));
    }

    /// Chooses the `?? return ...` fallback from the enclosing function's return type.
    fn null_guard_fallback(&self) -> Option<NullGuardFallback> {
        match self.return_type {
            Ty::Unit => Some(NullGuardFallback {
                return_text: "return".to_string(),
                safe_auto_apply: true,
                confidence: 0.9,
            }),
            Ty::Optional(_) => Some(NullGuardFallback {
                return_text: "return none".to_string(),
                safe_auto_apply: true,
                confidence: 0.92,
            }),
            Ty::Result { err, .. } => match err.as_ref() {
                Ty::Str => Some(NullGuardFallback {
                    return_text: "return Err(\"unexpected NULL pointer from C\")".to_string(),
                    safe_auto_apply: false,
                    confidence: 0.75,
                }),
                Ty::Named { name, args } if args.is_empty() => {
                    let e = self.ctx.enums.iter().find(|e| &e.name == name)?;
                    let unit = e
                        .variants
                        .iter()
                        .find(|v| matches!(v.kind, HirEnumVariantKind::Unit))?;
                    Some(NullGuardFallback {
                        return_text: format!("return Err({}.{})", e.name, unit.name),
                        safe_auto_apply: false,
                        confidence: 0.75,
                    })
                }
                _ => None,
            },
            _ => None,
        }
    }

    fn report_missing_defers(&mut self) {
        let acquisitions = std::mem::take(&mut self.acquisitions);
        let guard_of: HashMap<usize, LocalId> =
            self.guard_locals.iter().map(|(l, i)| (*i, *l)).collect();
        for (idx, acq) in acquisitions.iter().enumerate() {
            match &acq.kind {
                AcquireKind::CResource {
                    module,
                    creator,
                    suggested_release,
                } => {
                    let released =
                        self.releases.deferred_c.iter().any(|(m, r)| {
                            m == module && avocet_ffi::is_matching_release(creator, r)
                        });
                    if released {
                        continue;
                    }
                    let manual = self
                        .releases
                        .manual_c
                        .iter()
                        .find(|(m, r, _)| {
                            m == module && avocet_ffi::is_matching_release(creator, r)
                        })
                        .map(|(_, _, s)| *s);
                    let alias = self
                        .ctx
                        .foreign_aliases
                        .get(module)
                        .cloned()
                        .unwrap_or_else(|| "c".to_string());
                    let defer_text = acq
                        .handle
                        .as_ref()
                        .map(|h| format!("defer ffi {{ {alias}.{suggested_release}({h}) }}"));
                    self.diagnostics.push(build_ffi_missing_defer(
                        self.source,
                        format!(
                            "C resource acquired by '{creator}' is not released with 'defer'; pair it with 'defer ffi {{ {alias}.{suggested_release}(...) }}'."
                        ),
                        acq.call_span,
                        format!("'{creator}' acquires a native resource here"),
                        Some(acq.stmt_end),
                        defer_text,
                        manual,
                        false,
                    ));
                }
                AcquireKind::PinGuard => {
                    let local = guard_of.get(&idx).copied();
                    if let Some(id) = local
                        && (self.releases.deferred_guards.contains(&id)
                            || self.releases.transferred_guards.contains(&id))
                    {
                        continue;
                    }
                    let manual = local.and_then(|id| self.releases.manual_guards.get(&id).copied());
                    let defer_text = acq.handle.as_ref().map(|h| format!("defer {h}.release()"));
                    let message = match &acq.handle {
                        Some(h) => format!(
                            "Pin guard '{h}' from 'ffi.pin' is never released with 'defer'; the buffer stays pinned (no FBIP reuse, no free) until 'release()' runs."
                        ),
                        None => "Pin guard from 'ffi.pin' is discarded without 'release()'; the buffer stays pinned forever.".to_string(),
                    };
                    self.diagnostics.push(build_ffi_missing_defer(
                        self.source,
                        message,
                        acq.call_span,
                        "'ffi.pin' acquires a long-lived pin here (RFC-0004 rule 4)",
                        Some(acq.stmt_end),
                        defer_text,
                        manual,
                        manual.is_none(),
                    ));
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Generic MIR expression traversal
// ---------------------------------------------------------------------------------------------

/// Calls `f` on `expr` and every nested sub-expression (including statements in blocks).
fn visit_expr(expr: &MirExpr, f: &mut dyn FnMut(&MirExpr)) {
    f(expr);
    visit_children(expr, &mut |child| visit_expr(child, f));
}

/// Calls `f` on every expression of `block`, nested ones included.
pub fn visit_block_exprs(block: &MirBlock, f: &mut dyn FnMut(&MirExpr)) {
    visit_block_children(block, &mut |e| visit_expr(e, f));
}

/// Calls `f` on every statement of `block` and of the blocks nested in it.
pub fn visit_block_stmts(block: &MirBlock, f: &mut dyn FnMut(&MirStmt)) {
    fn in_block(block: &MirBlock, f: &mut dyn FnMut(&MirStmt)) {
        for stmt in &block.stmts {
            f(stmt);
            if let MirStmt::While { body, .. } | MirStmt::For { body, .. } = stmt {
                in_block(body, f);
            }
        }
    }
    in_block(block, f);
    visit_block_exprs(block, &mut |e| match &e.kind {
        MirExprKind::Block(b) | MirExprKind::AsyncBlock(b) => in_block(b, f),
        MirExprKind::If { then_branch, .. } => in_block(then_branch, f),
        _ => {}
    });
}

fn visit_block_children(block: &MirBlock, f: &mut dyn FnMut(&MirExpr)) {
    for stmt in &block.stmts {
        match stmt {
            MirStmt::Let { value, .. } => f(value),
            MirStmt::Assign { target, value, .. } => {
                f(target);
                f(value);
            }
            MirStmt::Return { value: Some(v), .. } => f(v),
            MirStmt::Return { value: None, .. } | MirStmt::Const(_) => {}
            MirStmt::Assert {
                condition, message, ..
            } => {
                f(condition);
                if let Some(m) = message {
                    f(m);
                }
            }
            MirStmt::While {
                condition, body, ..
            } => {
                f(condition);
                visit_block_children(body, f);
            }
            MirStmt::For { iterable, body, .. } => {
                f(iterable);
                visit_block_children(body, f);
            }
            MirStmt::Defer { body, .. } => f(body),
            MirStmt::Expr(e) => f(e),
        }
    }
    if let Some(tail) = &block.tail_expr {
        f(tail);
    }
}

/// Calls `f` on each direct sub-expression of `expr`.
fn visit_children(expr: &MirExpr, f: &mut dyn FnMut(&MirExpr)) {
    match &expr.kind {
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
        | MirExprKind::Error => {}
        MirExprKind::StringInterp(parts) => {
            for p in parts {
                if let MirStringPart::Expr { expr, .. } = p {
                    f(expr);
                }
            }
        }
        MirExprKind::ListLit(elems) | MirExprKind::TupleLit(elems) => {
            for e in elems {
                f(e);
            }
        }
        MirExprKind::MapLit(entries) => {
            for e in entries {
                f(&e.key);
                f(&e.value);
            }
        }
        MirExprKind::StructLit { fields, .. } => {
            for fl in fields {
                f(&fl.value);
            }
        }
        MirExprKind::Lambda { body, .. } => f(body),
        MirExprKind::Match { scrutinee, arms } => {
            f(scrutinee);
            for arm in arms {
                if let Some(g) = &arm.guard {
                    f(g);
                }
                f(&arm.body);
            }
        }
        MirExprKind::Unary { operand, .. } => f(operand),
        MirExprKind::Binary { left, right, .. } => {
            f(left);
            f(right);
        }
        MirExprKind::Call { callee, args } => {
            if let MirCallee::Method { receiver, .. } | MirCallee::Dynamic(receiver) = callee {
                f(receiver);
            }
            for a in args {
                f(&a.expr);
            }
        }
        MirExprKind::Field { base, .. } => f(base),
        MirExprKind::Index { base, index } => {
            f(base);
            f(index);
        }
        MirExprKind::Try(inner) | MirExprKind::Old { inner, .. } => f(inner),
        MirExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            f(condition);
            visit_block_children(then_branch, f);
            if let Some(e) = else_branch {
                f(e);
            }
        }
        MirExprKind::Block(b) | MirExprKind::AsyncBlock(b) => visit_block_children(b, f),
    }
}
