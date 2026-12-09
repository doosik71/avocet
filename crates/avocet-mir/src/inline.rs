//! Hot-Loop & Small-Helper Inlining MIR pass (Week 31).
//!
//! Inlines small, non-recursive, straight-line helper functions called inside hot loops
//! (`while` / `for` bodies) before Perceus RC insertion, FBIP reuse analysis, Escape Analysis,
//! and Cranelift/MLIR codegen.
//!
//! Benefits:
//! 1. Eliminates C-ABI call frame setup/teardown overhead inside tight numerical, sorting,
//!    and parsing loops (both Cranelift and MLIR/LLVM backends).
//! 2. Exposes helper-constructed structs/lists directly to `escape.rs` for zero-RC stack
//!    promotion in the caller frame.
//! 3. Exposes cross-helper `drop` + `StructInit` pairs to `fbip.rs` for in-place reuse.

use std::collections::HashMap;

use avocet_diag::SourceFile;
use avocet_hir::{BindingOrigin, FnId, FnSig, LocalId, LocalInfo, Ty};
use serde::{Deserialize, Serialize};

use crate::cfg_builder::CfgLoweringContext;
use crate::mir::{
    MirBlock, MirCallArg, MirCallee, MirExpr, MirExprKind, MirFn, MirMapEntry, MirMatchArm,
    MirProgram, MirStmt, MirStringPart, MirStructLitField,
};

/// Maximum number of statements in a callee eligible for automatic hot-loop inlining.
pub const MAX_INLINE_STMTS: usize = 8;
/// Maximum expression AST node count in an inlinable callee to avoid code-size bloat.
pub const MAX_INLINE_EXPR_NODES: usize = 48;

/// Summary metrics collected by the MIR hot-loop inlining pass.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InliningStats {
    pub eligible_callees: usize,
    pub inlined_call_sites: usize,
    pub loop_inlined_sites: usize,
}

#[derive(Clone)]
struct InlineTemplate {
    params: Vec<LocalInfo>,
    extra_locals: Vec<LocalInfo>,
    prefix_stmts: Vec<MirStmt>,
    result_expr: MirExpr,
}

/// Runs hot-loop inlining across all functions, impl methods, and inline tests in `program`.
///
/// Only call sites nested inside `while` / `for` loops are inlined when `loop_only == true`
/// (preserving non-loop function boundaries and stack traces), while `loop_only == false`
/// aggressively inlines eligible small helpers at every call site (used for Release tuning).
pub fn run_hot_inlining_pass(
    source: &SourceFile,
    program: &mut MirProgram,
    loop_only: bool,
) -> InliningStats {
    let mut templates: HashMap<usize, InlineTemplate> = HashMap::new();
    for (idx, f) in program.functions.iter().enumerate() {
        if let Some(tpl) = build_inline_template(FnId(idx), f) {
            templates.insert(idx, tpl);
        }
    }

    let mut stats = InliningStats {
        eligible_callees: templates.len(),
        inlined_call_sites: 0,
        loop_inlined_sites: 0,
    };
    if templates.is_empty() {
        program.inlining_stats = stats.clone();
        return stats;
    }

    let fn_sigs: Vec<FnSig> = program.functions.iter().map(|f| f.sig.clone()).collect();
    let cfg_ctx = CfgLoweringContext::new(
        source,
        &fn_sigs,
        &program.structs,
        &program.enums,
        (&program.imported_structs, &program.imported_enums),
    );

    // Inline into top-level functions (never inline a function into itself).
    for fn_idx in 0..program.functions.len() {
        let mut caller_locals = program.functions[fn_idx].locals.clone();
        let mut body = program.functions[fn_idx].body.clone();
        let mut site_count = 0usize;
        let mut loop_count = 0usize;

        inline_in_block(
            &mut body,
            &mut caller_locals,
            &templates,
            Some(fn_idx),
            0,
            loop_only,
            &mut site_count,
            &mut loop_count,
        );

        if site_count > 0 {
            let f = &mut program.functions[fn_idx];
            f.locals = caller_locals;
            f.body = body;
            f.cfg =
                cfg_ctx.build_fn_cfg(f.sig.name.clone(), &f.sig, &f.locals, &f.contracts, &f.body);
            stats.inlined_call_sites += site_count;
            stats.loop_inlined_sites += loop_count;
        }
    }

    // Inline into impl methods.
    for imp in &mut program.impls {
        for m in &mut imp.methods {
            let mut caller_locals = m.locals.clone();
            let mut body = m.body.clone();
            let mut site_count = 0usize;
            let mut loop_count = 0usize;

            inline_in_block(
                &mut body,
                &mut caller_locals,
                &templates,
                None,
                0,
                loop_only,
                &mut site_count,
                &mut loop_count,
            );

            if site_count > 0 {
                m.locals = caller_locals;
                m.body = body;
                m.cfg = cfg_ctx.build_fn_cfg(
                    m.cfg.name.clone(),
                    &m.sig,
                    &m.locals,
                    &m.contracts,
                    &m.body,
                );
                stats.inlined_call_sites += site_count;
                stats.loop_inlined_sites += loop_count;
            }
        }
    }

    // Inline into inline tests (only loop calls so non-loop test call sites keep exact traces).
    for t in &mut program.tests {
        let mut caller_locals = t.locals.clone();
        let mut body = t.body.clone();
        let mut site_count = 0usize;
        let mut loop_count = 0usize;

        inline_in_block(
            &mut body,
            &mut caller_locals,
            &templates,
            None,
            0,
            true,
            &mut site_count,
            &mut loop_count,
        );

        if site_count > 0 {
            t.locals = caller_locals;
            t.body = body;
            t.cfg = cfg_ctx.build_test_cfg(&t.name, &t.locals, &t.body);
            stats.inlined_call_sites += site_count;
            stats.loop_inlined_sites += loop_count;
        }
    }

    program.inlining_stats = stats.clone();
    stats
}

fn build_inline_template(fn_id: FnId, f: &MirFn) -> Option<InlineTemplate> {
    if f.sig.name == "main"
        || f.sig.is_async
        || !f.sig.generic_params.is_empty()
        || !f.contracts.is_empty()
        || f.sig.params.iter().any(|p| p.is_mut)
    {
        return None;
    }

    // Preserve dedicated FBIP functional updaters (`fn f(x: Node, ...) -> Node`) so
    // Perceus `drop_reuse` + `alloc_at` in-place codegen runs on their dedicated CFG.
    if let Ty::Named { name: ret_name, .. } = &f.sig.return_type
        && f.sig
            .params
            .iter()
            .any(|p| matches!(&p.ty, Ty::Named { name, .. } if name == ret_name))
    {
        return None;
    }

    if f.body.stmts.len() > MAX_INLINE_STMTS {
        return None;
    }

    let mut expr_nodes = 0usize;
    if !block_is_inlinable(&f.body, fn_id, &mut expr_nodes) || expr_nodes > MAX_INLINE_EXPR_NODES {
        return None;
    }

    // Extract `(prefix_stmts, result_expr)` from either:
    //  (1) `stmts` ending in `Return { value: Some(e) }` with `tail_expr == None`
    //  (2) `stmts` with no `Return` and `tail_expr == Some(e)`
    let (prefix_stmts, result_expr) = if let Some(tail) = &f.body.tail_expr {
        if f.body.stmts.iter().any(stmt_contains_return) {
            return None;
        }
        (f.body.stmts.clone(), (**tail).clone())
    } else if let Some((last, prefix)) = f.body.stmts.split_last() {
        if prefix.iter().any(stmt_contains_return) {
            return None;
        }
        match last {
            MirStmt::Return { value: Some(e), .. } => (prefix.to_vec(), e.clone()),
            MirStmt::Expr(e) => {
                // Support `if cond { return a } else { return b }` tail pattern.
                let normalized = normalize_returning_if_expr(e)?;
                (prefix.to_vec(), normalized)
            }
            _ => return None,
        }
    } else {
        return None;
    };

    let param_count = f.sig.params.len();
    if f.locals.len() < param_count {
        return None;
    }
    let params = f.locals[..param_count].to_vec();
    let extra_locals = f.locals[param_count..].to_vec();

    Some(InlineTemplate {
        params,
        extra_locals,
        prefix_stmts,
        result_expr,
    })
}

fn normalize_returning_if_expr(expr: &MirExpr) -> Option<MirExpr> {
    let MirExprKind::If {
        condition,
        then_branch,
        else_branch: Some(else_box),
    } = &expr.kind
    else {
        return None;
    };
    let then_norm = normalize_returning_branch(then_branch)?;
    let else_norm = match &else_box.kind {
        MirExprKind::Block(b) => {
            let nb = normalize_returning_branch(b)?;
            MirExpr {
                ty: nb.ty.clone(),
                span: else_box.span,
                kind: MirExprKind::Block(nb),
            }
        }
        MirExprKind::If { .. } => normalize_returning_if_expr(else_box)?,
        _ => return None,
    };
    Some(MirExpr {
        ty: then_norm.ty.clone(),
        span: expr.span,
        kind: MirExprKind::If {
            condition: condition.clone(),
            then_branch: then_norm,
            else_branch: Some(Box::new(else_norm)),
        },
    })
}

fn normalize_returning_branch(block: &MirBlock) -> Option<MirBlock> {
    if let Some(tail) = &block.tail_expr {
        if block.stmts.iter().any(stmt_contains_return) {
            return None;
        }
        return Some(MirBlock {
            stmts: block.stmts.clone(),
            tail_expr: Some(tail.clone()),
            ty: tail.ty.clone(),
            span: block.span,
        });
    }
    let (last, prefix) = block.stmts.split_last()?;
    if prefix.iter().any(stmt_contains_return) {
        return None;
    }
    if let MirStmt::Return { value: Some(e), .. } = last {
        Some(MirBlock {
            stmts: prefix.to_vec(),
            tail_expr: Some(Box::new(e.clone())),
            ty: e.ty.clone(),
            span: block.span,
        })
    } else {
        None
    }
}

fn stmt_contains_return(stmt: &MirStmt) -> bool {
    match stmt {
        MirStmt::Return { .. } => true,
        MirStmt::While { body, .. } | MirStmt::For { body, .. } => {
            body.stmts.iter().any(stmt_contains_return)
        }
        MirStmt::Expr(e) => expr_contains_return(e),
        _ => false,
    }
}

fn expr_contains_return(expr: &MirExpr) -> bool {
    match &expr.kind {
        MirExprKind::If {
            then_branch,
            else_branch,
            ..
        } => {
            then_branch.stmts.iter().any(stmt_contains_return)
                || else_branch.as_deref().is_some_and(expr_contains_return)
        }
        MirExprKind::Block(b) | MirExprKind::AsyncBlock(b) => {
            b.stmts.iter().any(stmt_contains_return)
        }
        _ => false,
    }
}

fn block_is_inlinable(block: &MirBlock, self_id: FnId, nodes: &mut usize) -> bool {
    for stmt in &block.stmts {
        match stmt {
            MirStmt::Let { value, .. } => {
                if !expr_is_inlinable(value, self_id, nodes) {
                    return false;
                }
            }
            MirStmt::Assign { target, value, .. } => {
                if !expr_is_inlinable(target, self_id, nodes)
                    || !expr_is_inlinable(value, self_id, nodes)
                {
                    return false;
                }
            }
            MirStmt::Return { value: Some(v), .. } | MirStmt::Expr(v) => {
                if !expr_is_inlinable(v, self_id, nodes) {
                    return false;
                }
            }
            // Disallow loops, defers, asserts, consts, and bare returns inside tiny inline helpers.
            MirStmt::Return { value: None, .. }
            | MirStmt::While { .. }
            | MirStmt::For { .. }
            | MirStmt::Defer { .. }
            | MirStmt::Assert { .. }
            | MirStmt::Const(_) => return false,
        }
    }
    if let Some(tail) = &block.tail_expr
        && !expr_is_inlinable(tail, self_id, nodes)
    {
        return false;
    }
    true
}

fn expr_is_inlinable(expr: &MirExpr, self_id: FnId, nodes: &mut usize) -> bool {
    *nodes += 1;
    if *nodes > MAX_INLINE_EXPR_NODES {
        return false;
    }
    match &expr.kind {
        MirExprKind::IntLit(_)
        | MirExprKind::FloatLit(_)
        | MirExprKind::StringLit(_)
        | MirExprKind::BoolLit(_)
        | MirExprKind::NoneLit
        | MirExprKind::Local(_)
        | MirExprKind::ConstRef { .. }
        | MirExprKind::EnumVariant { .. } => true,
        MirExprKind::Unary { operand, .. } => expr_is_inlinable(operand, self_id, nodes),
        MirExprKind::Binary { left, right, .. } => {
            expr_is_inlinable(left, self_id, nodes) && expr_is_inlinable(right, self_id, nodes)
        }
        MirExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            expr_is_inlinable(condition, self_id, nodes)
                && block_is_inlinable(then_branch, self_id, nodes)
                && else_branch
                    .as_deref()
                    .is_none_or(|e| expr_is_inlinable(e, self_id, nodes))
        }
        MirExprKind::Block(b) => block_is_inlinable(b, self_id, nodes),
        MirExprKind::StructLit { fields, .. } => fields
            .iter()
            .all(|f| expr_is_inlinable(&f.value, self_id, nodes)),
        MirExprKind::Field { base, .. } => expr_is_inlinable(base, self_id, nodes),
        MirExprKind::ListLit(es) | MirExprKind::TupleLit(es) => {
            es.iter().all(|e| expr_is_inlinable(e, self_id, nodes))
        }
        MirExprKind::Index { base, index } => {
            expr_is_inlinable(base, self_id, nodes) && expr_is_inlinable(index, self_id, nodes)
        }
        MirExprKind::Call { callee, args } => {
            // Avoid recursion and mut-arg calls inside inlined templates.
            if matches!(callee, MirCallee::Function(id) if *id == self_id) {
                return false;
            }
            if matches!(
                callee,
                MirCallee::Dynamic(_)
                    | MirCallee::BuiltinPrint
                    | MirCallee::ImportedFunction { .. }
            ) {
                return false;
            }
            if args.iter().any(|a| a.pass_by_mut) {
                return false;
            }
            if let MirCallee::Method {
                receiver,
                is_mut_self,
                ..
            } = callee
                && (*is_mut_self || !expr_is_inlinable(receiver, self_id, nodes))
            {
                return false;
            }
            args.iter()
                .all(|a| expr_is_inlinable(&a.expr, self_id, nodes))
        }
        // Keep lambdas, match patterns, try, async blocks, and string interp out of tiny templates.
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn inline_in_block(
    block: &mut MirBlock,
    caller_locals: &mut Vec<LocalInfo>,
    templates: &HashMap<usize, InlineTemplate>,
    self_fn_idx: Option<usize>,
    loop_depth: usize,
    loop_only: bool,
    site_count: &mut usize,
    loop_count: &mut usize,
) {
    for stmt in &mut block.stmts {
        match stmt {
            MirStmt::Let { value, .. } => {
                inline_in_expr(
                    value,
                    caller_locals,
                    templates,
                    self_fn_idx,
                    loop_depth,
                    loop_only,
                    site_count,
                    loop_count,
                );
            }
            MirStmt::Assign { target, value, .. } => {
                inline_in_expr(
                    target,
                    caller_locals,
                    templates,
                    self_fn_idx,
                    loop_depth,
                    loop_only,
                    site_count,
                    loop_count,
                );
                inline_in_expr(
                    value,
                    caller_locals,
                    templates,
                    self_fn_idx,
                    loop_depth,
                    loop_only,
                    site_count,
                    loop_count,
                );
            }
            MirStmt::Return { value: Some(v), .. } | MirStmt::Expr(v) => {
                inline_in_expr(
                    v,
                    caller_locals,
                    templates,
                    self_fn_idx,
                    loop_depth,
                    loop_only,
                    site_count,
                    loop_count,
                );
            }
            MirStmt::Assert {
                condition, message, ..
            } => {
                inline_in_expr(
                    condition,
                    caller_locals,
                    templates,
                    self_fn_idx,
                    loop_depth,
                    loop_only,
                    site_count,
                    loop_count,
                );
                if let Some(m) = message {
                    inline_in_expr(
                        m,
                        caller_locals,
                        templates,
                        self_fn_idx,
                        loop_depth,
                        loop_only,
                        site_count,
                        loop_count,
                    );
                }
            }
            MirStmt::While {
                condition, body, ..
            } => {
                inline_in_expr(
                    condition,
                    caller_locals,
                    templates,
                    self_fn_idx,
                    loop_depth + 1,
                    loop_only,
                    site_count,
                    loop_count,
                );
                inline_in_block(
                    body,
                    caller_locals,
                    templates,
                    self_fn_idx,
                    loop_depth + 1,
                    loop_only,
                    site_count,
                    loop_count,
                );
            }
            MirStmt::For { iterable, body, .. } => {
                inline_in_expr(
                    iterable,
                    caller_locals,
                    templates,
                    self_fn_idx,
                    loop_depth,
                    loop_only,
                    site_count,
                    loop_count,
                );
                inline_in_block(
                    body,
                    caller_locals,
                    templates,
                    self_fn_idx,
                    loop_depth + 1,
                    loop_only,
                    site_count,
                    loop_count,
                );
            }
            MirStmt::Defer { body, .. } => {
                inline_in_expr(
                    body,
                    caller_locals,
                    templates,
                    self_fn_idx,
                    loop_depth,
                    loop_only,
                    site_count,
                    loop_count,
                );
            }
            MirStmt::Return { value: None, .. } | MirStmt::Const(_) => {}
        }
    }
    if let Some(tail) = &mut block.tail_expr {
        inline_in_expr(
            tail,
            caller_locals,
            templates,
            self_fn_idx,
            loop_depth,
            loop_only,
            site_count,
            loop_count,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn inline_in_expr(
    expr: &mut MirExpr,
    caller_locals: &mut Vec<LocalInfo>,
    templates: &HashMap<usize, InlineTemplate>,
    self_fn_idx: Option<usize>,
    loop_depth: usize,
    loop_only: bool,
    site_count: &mut usize,
    loop_count: &mut usize,
) {
    // First recursively inline arguments / nested sub-expressions bottom-up.
    match &mut expr.kind {
        MirExprKind::Unary { operand, .. } | MirExprKind::Try(operand) => {
            inline_in_expr(
                operand,
                caller_locals,
                templates,
                self_fn_idx,
                loop_depth,
                loop_only,
                site_count,
                loop_count,
            );
        }
        MirExprKind::Binary { left, right, .. } => {
            inline_in_expr(
                left,
                caller_locals,
                templates,
                self_fn_idx,
                loop_depth,
                loop_only,
                site_count,
                loop_count,
            );
            inline_in_expr(
                right,
                caller_locals,
                templates,
                self_fn_idx,
                loop_depth,
                loop_only,
                site_count,
                loop_count,
            );
        }
        MirExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            inline_in_expr(
                condition,
                caller_locals,
                templates,
                self_fn_idx,
                loop_depth,
                loop_only,
                site_count,
                loop_count,
            );
            inline_in_block(
                then_branch,
                caller_locals,
                templates,
                self_fn_idx,
                loop_depth,
                loop_only,
                site_count,
                loop_count,
            );
            if let Some(eb) = else_branch {
                inline_in_expr(
                    eb,
                    caller_locals,
                    templates,
                    self_fn_idx,
                    loop_depth,
                    loop_only,
                    site_count,
                    loop_count,
                );
            }
        }
        MirExprKind::Block(b) | MirExprKind::AsyncBlock(b) => {
            inline_in_block(
                b,
                caller_locals,
                templates,
                self_fn_idx,
                loop_depth,
                loop_only,
                site_count,
                loop_count,
            );
        }
        MirExprKind::StructLit { fields, .. } => {
            for f in fields {
                inline_in_expr(
                    &mut f.value,
                    caller_locals,
                    templates,
                    self_fn_idx,
                    loop_depth,
                    loop_only,
                    site_count,
                    loop_count,
                );
            }
        }
        MirExprKind::Field { base, .. } => {
            inline_in_expr(
                base,
                caller_locals,
                templates,
                self_fn_idx,
                loop_depth,
                loop_only,
                site_count,
                loop_count,
            );
        }
        MirExprKind::ListLit(es) | MirExprKind::TupleLit(es) => {
            for e in es {
                inline_in_expr(
                    e,
                    caller_locals,
                    templates,
                    self_fn_idx,
                    loop_depth,
                    loop_only,
                    site_count,
                    loop_count,
                );
            }
        }
        MirExprKind::MapLit(entries) => {
            for e in entries {
                inline_in_expr(
                    &mut e.key,
                    caller_locals,
                    templates,
                    self_fn_idx,
                    loop_depth,
                    loop_only,
                    site_count,
                    loop_count,
                );
                inline_in_expr(
                    &mut e.value,
                    caller_locals,
                    templates,
                    self_fn_idx,
                    loop_depth,
                    loop_only,
                    site_count,
                    loop_count,
                );
            }
        }
        MirExprKind::Index { base, index } => {
            inline_in_expr(
                base,
                caller_locals,
                templates,
                self_fn_idx,
                loop_depth,
                loop_only,
                site_count,
                loop_count,
            );
            inline_in_expr(
                index,
                caller_locals,
                templates,
                self_fn_idx,
                loop_depth,
                loop_only,
                site_count,
                loop_count,
            );
        }
        MirExprKind::Match { scrutinee, arms } => {
            inline_in_expr(
                scrutinee,
                caller_locals,
                templates,
                self_fn_idx,
                loop_depth,
                loop_only,
                site_count,
                loop_count,
            );
            for arm in arms {
                if let Some(g) = &mut arm.guard {
                    inline_in_expr(
                        g,
                        caller_locals,
                        templates,
                        self_fn_idx,
                        loop_depth,
                        loop_only,
                        site_count,
                        loop_count,
                    );
                }
                inline_in_expr(
                    &mut arm.body,
                    caller_locals,
                    templates,
                    self_fn_idx,
                    loop_depth,
                    loop_only,
                    site_count,
                    loop_count,
                );
            }
        }
        MirExprKind::StringInterp(parts) => {
            for p in parts {
                if let MirStringPart::Expr { expr: e, .. } = p {
                    inline_in_expr(
                        e,
                        caller_locals,
                        templates,
                        self_fn_idx,
                        loop_depth,
                        loop_only,
                        site_count,
                        loop_count,
                    );
                }
            }
        }
        MirExprKind::Call { callee, args } => {
            if let MirCallee::Method { receiver, .. } = callee {
                inline_in_expr(
                    receiver,
                    caller_locals,
                    templates,
                    self_fn_idx,
                    loop_depth,
                    loop_only,
                    site_count,
                    loop_count,
                );
            } else if let MirCallee::Dynamic(inner) = callee {
                inline_in_expr(
                    inner,
                    caller_locals,
                    templates,
                    self_fn_idx,
                    loop_depth,
                    loop_only,
                    site_count,
                    loop_count,
                );
            }
            for a in args {
                inline_in_expr(
                    &mut a.expr,
                    caller_locals,
                    templates,
                    self_fn_idx,
                    loop_depth,
                    loop_only,
                    site_count,
                    loop_count,
                );
            }
        }
        _ => {}
    }

    // Now check if this node itself is an inlinable call!
    let should_inline = !loop_only || loop_depth > 0;
    if !should_inline {
        return;
    }

    let callee_idx = match &expr.kind {
        MirExprKind::Call {
            callee: MirCallee::Function(FnId(idx)),
            args,
        } if Some(*idx) != self_fn_idx && !args.iter().any(|a| a.pass_by_mut) => Some(*idx),
        _ => None,
    };

    let Some(idx) = callee_idx else {
        return;
    };
    let Some(tpl) = templates.get(&idx) else {
        return;
    };

    let MirExprKind::Call { args, .. } = &expr.kind else {
        return;
    };
    if args.len() != tpl.params.len() {
        return;
    }

    // Allocate fresh caller locals for every parameter & body local of the callee.
    let mut local_remap: HashMap<usize, LocalId> = HashMap::new();
    let mut stmts: Vec<MirStmt> = Vec::with_capacity(tpl.params.len() + tpl.prefix_stmts.len());

    for (p_info, arg) in tpl.params.iter().zip(args.iter()) {
        let new_id = LocalId(caller_locals.len());
        local_remap.insert(p_info.id.0, new_id);
        caller_locals.push(LocalInfo {
            id: new_id,
            name: format!("__inl_{}_{}", p_info.name, new_id.0),
            ty: p_info.ty.clone(),
            is_mut: p_info.is_mut,
            origin: BindingOrigin::Let {
                insert_mut_at: arg.span.start,
            },
            decl_span: arg.span,
        });
        stmts.push(MirStmt::Let {
            local_id: new_id,
            value: arg.expr.clone(),
            span: arg.span,
        });
    }

    for l_info in &tpl.extra_locals {
        let new_id = LocalId(caller_locals.len());
        local_remap.insert(l_info.id.0, new_id);
        caller_locals.push(LocalInfo {
            id: new_id,
            name: format!("__inl_{}_{}", l_info.name, new_id.0),
            ty: l_info.ty.clone(),
            is_mut: l_info.is_mut,
            origin: BindingOrigin::Let {
                insert_mut_at: expr.span.start,
            },
            decl_span: expr.span,
        });
    }

    for s in &tpl.prefix_stmts {
        stmts.push(remap_stmt(s, &local_remap));
    }
    let tail_expr = remap_expr(&tpl.result_expr, &local_remap);
    let block_ty = if expr.ty == Ty::Error {
        tail_expr.ty.clone()
    } else {
        expr.ty.clone()
    };

    expr.kind = MirExprKind::Block(MirBlock {
        stmts,
        tail_expr: Some(Box::new(tail_expr)),
        ty: block_ty,
        span: expr.span,
    });
    *site_count += 1;
    if loop_depth > 0 {
        *loop_count += 1;
    }
}

fn remap_block(block: &MirBlock, map: &HashMap<usize, LocalId>) -> MirBlock {
    MirBlock {
        stmts: block.stmts.iter().map(|s| remap_stmt(s, map)).collect(),
        tail_expr: block
            .tail_expr
            .as_deref()
            .map(|e| Box::new(remap_expr(e, map))),
        ty: block.ty.clone(),
        span: block.span,
    }
}

fn remap_stmt(stmt: &MirStmt, map: &HashMap<usize, LocalId>) -> MirStmt {
    match stmt {
        MirStmt::Let {
            local_id,
            value,
            span,
        } => MirStmt::Let {
            local_id: map.get(&local_id.0).copied().unwrap_or(*local_id),
            value: remap_expr(value, map),
            span: *span,
        },
        MirStmt::Assign {
            target,
            op,
            value,
            span,
        } => MirStmt::Assign {
            target: remap_expr(target, map),
            op: *op,
            value: remap_expr(value, map),
            span: *span,
        },
        MirStmt::Return { value, span } => MirStmt::Return {
            value: value.as_ref().map(|v| remap_expr(v, map)),
            span: *span,
        },
        MirStmt::Expr(e) => MirStmt::Expr(remap_expr(e, map)),
        MirStmt::Assert {
            condition,
            message,
            span,
        } => MirStmt::Assert {
            condition: remap_expr(condition, map),
            message: message.as_ref().map(|m| remap_expr(m, map)),
            span: *span,
        },
        MirStmt::While {
            condition,
            body,
            span,
        } => MirStmt::While {
            condition: remap_expr(condition, map),
            body: remap_block(body, map),
            span: *span,
        },
        MirStmt::For {
            pattern,
            iterable,
            body,
            span,
        } => MirStmt::For {
            pattern: pattern.clone(),
            iterable: remap_expr(iterable, map),
            body: remap_block(body, map),
            span: *span,
        },
        MirStmt::Defer { body, span } => MirStmt::Defer {
            body: remap_expr(body, map),
            span: *span,
        },
        MirStmt::Const(c) => MirStmt::Const(c.clone()),
    }
}

fn remap_expr(expr: &MirExpr, map: &HashMap<usize, LocalId>) -> MirExpr {
    let kind = match &expr.kind {
        MirExprKind::Local(id) => MirExprKind::Local(map.get(&id.0).copied().unwrap_or(*id)),
        MirExprKind::Unary { op, operand } => MirExprKind::Unary {
            op: *op,
            operand: Box::new(remap_expr(operand, map)),
        },
        MirExprKind::Binary { op, left, right } => MirExprKind::Binary {
            op: *op,
            left: Box::new(remap_expr(left, map)),
            right: Box::new(remap_expr(right, map)),
        },
        MirExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => MirExprKind::If {
            condition: Box::new(remap_expr(condition, map)),
            then_branch: remap_block(then_branch, map),
            else_branch: else_branch.as_deref().map(|e| Box::new(remap_expr(e, map))),
        },
        MirExprKind::Block(b) => MirExprKind::Block(remap_block(b, map)),
        MirExprKind::AsyncBlock(b) => MirExprKind::AsyncBlock(remap_block(b, map)),
        MirExprKind::StructLit {
            struct_id,
            enum_variant,
            fields,
        } => MirExprKind::StructLit {
            struct_id: *struct_id,
            enum_variant: enum_variant.clone(),
            fields: fields
                .iter()
                .map(|f| MirStructLitField {
                    name: f.name.clone(),
                    value: remap_expr(&f.value, map),
                    span: f.span,
                })
                .collect(),
        },
        MirExprKind::Field { base, field } => MirExprKind::Field {
            base: Box::new(remap_expr(base, map)),
            field: field.clone(),
        },
        MirExprKind::ListLit(es) => {
            MirExprKind::ListLit(es.iter().map(|e| remap_expr(e, map)).collect())
        }
        MirExprKind::TupleLit(es) => {
            MirExprKind::TupleLit(es.iter().map(|e| remap_expr(e, map)).collect())
        }
        MirExprKind::MapLit(entries) => MirExprKind::MapLit(
            entries
                .iter()
                .map(|e| MirMapEntry {
                    key: remap_expr(&e.key, map),
                    value: remap_expr(&e.value, map),
                    span: e.span,
                })
                .collect(),
        ),
        MirExprKind::Index { base, index } => MirExprKind::Index {
            base: Box::new(remap_expr(base, map)),
            index: Box::new(remap_expr(index, map)),
        },
        MirExprKind::Call { callee, args } => {
            let new_callee = match callee {
                MirCallee::Method {
                    receiver,
                    method,
                    is_mut_self,
                } => MirCallee::Method {
                    receiver: Box::new(remap_expr(receiver, map)),
                    method: method.clone(),
                    is_mut_self: *is_mut_self,
                },
                MirCallee::Dynamic(inner) => MirCallee::Dynamic(Box::new(remap_expr(inner, map))),
                other => other.clone(),
            };
            MirExprKind::Call {
                callee: new_callee,
                args: args
                    .iter()
                    .map(|a| MirCallArg {
                        expr: remap_expr(&a.expr, map),
                        pass_by_mut: a.pass_by_mut,
                        span: a.span,
                    })
                    .collect(),
            }
        }
        MirExprKind::Try(inner) => MirExprKind::Try(Box::new(remap_expr(inner, map))),
        MirExprKind::Match { scrutinee, arms } => MirExprKind::Match {
            scrutinee: Box::new(remap_expr(scrutinee, map)),
            arms: arms
                .iter()
                .map(|a| MirMatchArm {
                    pattern: a.pattern.clone(),
                    guard: a.guard.as_ref().map(|g| remap_expr(g, map)),
                    body: remap_expr(&a.body, map),
                    span: a.span,
                })
                .collect(),
        },
        other => other.clone(),
    };
    MirExpr {
        kind,
        ty: expr.ty.clone(),
        span: expr.span,
    }
}
