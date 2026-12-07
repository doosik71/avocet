//! `async fn` Coroutine State-Machine Lowering & Compile-Time Structured Concurrency
//! (`task.scope`) Orphan-Task Checker (Week 25).
//!
//! ## Responsibilities
//!
//! 1. **Coroutine State Machine Lowering**:
//!    - Lowers every `async fn` into an explicit [`AsyncStateMachine`] with:
//!      - `Start` → `Suspended(await #k)` → `Completed` state transitions
//!      - `Cancelled` transition from every suspension point that runs all active `defer`
//!        cleanups in strict LIFO order
//!      - Exact frame field layout (`frame_fields`) capturing only locals live across suspension
//!        points
//! 2. **Compile-Time Structured Concurrency (`E2044`)**:
//!    - Statically forbids orphan tasks and escaping `TaskHandle<T>` / `TaskScope`:
//!      - Storing `TaskHandle<T>` or `TaskScope` in a `struct` field → `E2044`
//!      - Returning `TaskHandle<T>` or `TaskScope` from a function or `task.scope` closure → `E2044`
//!      - Assigning a `TaskHandle<T>` or `TaskScope` into an outer-scope local variable → `E2044`
//!      - Spawning outside an active `task.scope(|s| ...)` closure → `E2044`

use std::collections::{BTreeSet, HashSet};
use std::fmt::Write;

use avocet_diag::{ByteSpan, Diagnostic, SourceFile, build_orphan_task_violation};
use avocet_hir::{LocalId, LocalInfo, Ty};
use avocet_parser::UnaryOp;
use serde::{Deserialize, Serialize};

use crate::mir::{
    MirBlock, MirCallee, MirExpr, MirExprKind, MirFn, MirProgram, MirStmt, MirStringPart,
};

/// Explicit state in a lowered `async fn` coroutine state machine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AsyncState {
    Start,
    Suspended {
        await_index: usize,
        awaited_ty: Ty,
        active_defers: usize,
    },
    Cancelled {
        lifo_defer_count: usize,
    },
    Completed,
}

/// Captured local variable stored inside a coroutine's heap/stack frame across suspension points.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AsyncFrameField {
    pub local_id: LocalId,
    pub name: String,
    pub ty: Ty,
}

/// Single `await` suspension point inside a lowered coroutine state machine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuspendPoint {
    pub await_index: usize,
    pub from_state: usize,
    pub resume_state: usize,
    pub awaited_ty: Ty,
    pub live_locals: Vec<String>,
    pub active_defers: usize,
    pub inside_task_scope: bool,
    pub span: ByteSpan,
}

/// Structured concurrency `task.scope` site discovered inside an `async fn`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskScopeSite {
    pub spawn_count: usize,
    pub has_timeout: bool,
    pub active_defers_at_entry: usize,
    pub span: ByteSpan,
}

/// Lowered coroutine state machine for an `async fn` or `async` method.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AsyncStateMachine {
    pub fn_name: String,
    pub return_ty: Ty,
    pub states: Vec<AsyncState>,
    pub frame_fields: Vec<AsyncFrameField>,
    pub suspend_points: Vec<SuspendPoint>,
    pub task_scopes: Vec<TaskScopeSite>,
    pub total_defers: usize,
    pub cancel_safe: bool,
}

impl AsyncStateMachine {
    /// Formats a deterministic textual dump of the lowered coroutine state machine.
    pub fn dump(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "async_sm {} -> {} (states={}, awaits={}, frame_fields={}, task_scopes={}, defers={}, cancel_safe={})",
            self.fn_name,
            self.return_ty,
            self.states.len(),
            self.suspend_points.len(),
            self.frame_fields.len(),
            self.task_scopes.len(),
            self.total_defers,
            self.cancel_safe,
        );
        for f in &self.frame_fields {
            let _ = writeln!(out, "  frame _{}: {} ({})", f.local_id.0, f.name, f.ty);
        }
        for (idx, st) in self.states.iter().enumerate() {
            match st {
                AsyncState::Start => {
                    let _ = writeln!(out, "  state {idx}: Start");
                }
                AsyncState::Suspended {
                    await_index,
                    awaited_ty,
                    active_defers,
                } => {
                    let _ = writeln!(
                        out,
                        "  state {idx}: Suspended(await#{await_index}: {awaited_ty}, cancel_defers={active_defers})"
                    );
                }
                AsyncState::Cancelled { lifo_defer_count } => {
                    let _ = writeln!(
                        out,
                        "  state {idx}: Cancelled(unwind_lifo_defers={lifo_defer_count})"
                    );
                }
                AsyncState::Completed => {
                    let _ = writeln!(out, "  state {idx}: Completed");
                }
            }
        }
        out
    }
}

/// Runs Week 25 coroutine state-machine lowering and compile-time structured concurrency
/// (`E2044` orphan-task escape) verification over `program`.
pub fn run_async_and_task_scope_pass(
    source: &SourceFile,
    program: &mut MirProgram,
    diagnostics: &mut Vec<Diagnostic>,
) {
    // 1. Struct field ban: no struct may store `TaskHandle<T>` or `TaskScope`.
    for s in &program.structs {
        for field in &s.fields {
            if let Some(cap) = ty_contains_task_capability(&field.ty) {
                diagnostics.push(build_orphan_task_violation(
                    source,
                    format!(
                        "Struct field '{}.{}' cannot store '{}' (structured concurrency forbids escaping tasks).",
                        s.name, field.name, cap
                    ),
                    field.span,
                    format!("'{cap}' cannot be stored in a struct field"),
                    Some((s.span, format!("struct '{}' declared here", s.name))),
                    false,
                ));
            }
        }
    }

    // 2. Lower every `async fn` and check orphan-task escapes on all functions.
    for f in &mut program.functions {
        check_fn_orphan_task_escapes(source, f, diagnostics);
        if f.sig.is_async {
            f.async_sm = Some(lower_async_state_machine(f));
        }
    }

    // 3. Same for all `impl` methods.
    for imp in &mut program.impls {
        for m in &mut imp.methods {
            check_fn_orphan_task_escapes(source, m, diagnostics);
            if m.sig.is_async {
                m.async_sm = Some(lower_async_state_machine(m));
            }
        }
    }

    // 4. Check inline `test` blocks for orphan task escapes too.
    for t in &program.tests {
        let mut checker = OrphanTaskChecker::new(source, &t.locals, diagnostics);
        checker.check_block(&t.body, None);
    }
}

/// Returns `Some("TaskHandle")` or `Some("TaskScope")` if `ty` contains a scoped task capability.
pub fn ty_contains_task_capability(ty: &Ty) -> Option<&'static str> {
    match ty {
        Ty::Named { name, args } => {
            if name == "TaskHandle" {
                return Some("TaskHandle");
            }
            if name == "TaskScope" {
                return Some("TaskScope");
            }
            for a in args {
                if let Some(found) = ty_contains_task_capability(a) {
                    return Some(found);
                }
            }
            None
        }
        Ty::Optional(inner) | Ty::List(inner) => ty_contains_task_capability(inner),
        Ty::Map { key, value } => {
            ty_contains_task_capability(key).or_else(|| ty_contains_task_capability(value))
        }
        Ty::Tuple(elems) => elems.iter().find_map(ty_contains_task_capability),
        Ty::Result { ok, err } => {
            ty_contains_task_capability(ok).or_else(|| ty_contains_task_capability(err))
        }
        Ty::Fn { params, ret } => params
            .iter()
            .find_map(ty_contains_task_capability)
            .or_else(|| ty_contains_task_capability(ret)),
        _ => None,
    }
}

// ============================================================================
// 1. Coroutine State Machine Lowering (`async fn`)
// ============================================================================

fn lower_async_state_machine(f: &MirFn) -> AsyncStateMachine {
    let mut builder = StateMachineBuilder {
        locals: &f.locals,
        suspend_points: Vec::new(),
        task_scopes: Vec::new(),
        captured_local_ids: BTreeSet::new(),
        declared_before_await: BTreeSet::new(),
        used_after_await: BTreeSet::new(),
        total_defers: 0,
        active_defers: 0,
        scope_depth: 0,
    };

    // Function parameters are live at entry.
    for p in &f.sig.params {
        builder.declared_before_await.insert(p.local_id.0);
    }

    builder.walk_block(&f.body);

    // Frame fields = locals live across at least one await suspension point.
    let mut frame_fields = Vec::new();
    for id in &builder.captured_local_ids {
        if let Some(info) = f.locals.get(*id) {
            frame_fields.push(AsyncFrameField {
                local_id: LocalId(*id),
                name: info.name.clone(),
                ty: info.ty.clone(),
            });
        }
    }

    // Build explicit state enum: Start (0), Suspended(0..k), Cancelled, Completed.
    let mut states = Vec::with_capacity(builder.suspend_points.len() + 3);
    states.push(AsyncState::Start);
    let mut max_active_defers = builder.total_defers;
    for sp in &builder.suspend_points {
        max_active_defers = max_active_defers.max(sp.active_defers);
        states.push(AsyncState::Suspended {
            await_index: sp.await_index,
            awaited_ty: sp.awaited_ty.clone(),
            active_defers: sp.active_defers,
        });
    }
    states.push(AsyncState::Cancelled {
        lifo_defer_count: max_active_defers,
    });
    states.push(AsyncState::Completed);

    AsyncStateMachine {
        fn_name: f.sig.name.clone(),
        return_ty: f.sig.return_type.clone(),
        states,
        frame_fields,
        suspend_points: builder.suspend_points,
        task_scopes: builder.task_scopes,
        total_defers: builder.total_defers,
        cancel_safe: true,
    }
}

struct StateMachineBuilder<'a> {
    locals: &'a [LocalInfo],
    suspend_points: Vec<SuspendPoint>,
    task_scopes: Vec<TaskScopeSite>,
    captured_local_ids: BTreeSet<usize>,
    declared_before_await: BTreeSet<usize>,
    used_after_await: BTreeSet<usize>,
    total_defers: usize,
    active_defers: usize,
    scope_depth: usize,
}

impl StateMachineBuilder<'_> {
    fn walk_block(&mut self, block: &MirBlock) {
        let saved_defers = self.active_defers;
        for (idx, stmt) in block.stmts.iter().enumerate() {
            // Collect locals used in statements AFTER `idx` to compute exact live-across-await set.
            let mut future_uses = BTreeSet::new();
            for later in &block.stmts[idx + 1..] {
                collect_stmt_local_uses(later, &mut future_uses);
            }
            if let Some(tail) = &block.tail_expr {
                collect_expr_local_uses(tail, &mut future_uses);
            }

            match stmt {
                MirStmt::Let {
                    local_id, value, ..
                } => {
                    self.walk_expr(value, &future_uses);
                    self.declared_before_await.insert(local_id.0);
                }
                MirStmt::Assign { target, value, .. } => {
                    self.walk_expr(target, &future_uses);
                    self.walk_expr(value, &future_uses);
                }
                MirStmt::Expr(e) => self.walk_expr(e, &future_uses),
                MirStmt::Return { value, .. } => {
                    if let Some(v) = value {
                        self.walk_expr(v, &future_uses);
                    }
                }
                MirStmt::While {
                    condition, body, ..
                } => {
                    let mut loop_uses = future_uses.clone();
                    collect_block_local_uses(body, &mut loop_uses);
                    self.walk_expr(condition, &loop_uses);
                    self.walk_block(body);
                }
                MirStmt::For { iterable, body, .. } => {
                    let mut loop_uses = future_uses.clone();
                    collect_block_local_uses(body, &mut loop_uses);
                    self.walk_expr(iterable, &loop_uses);
                    self.walk_block(body);
                }
                MirStmt::Defer { body, .. } => {
                    // Locals captured by an active `defer` MUST stay live across every subsequent await!
                    collect_expr_local_uses(body, &mut self.used_after_await);
                    self.total_defers += 1;
                    self.active_defers += 1;
                }
                MirStmt::Assert { condition, .. } => self.walk_expr(condition, &future_uses),
                MirStmt::Const(_) => {}
            }
        }
        if let Some(tail) = &block.tail_expr {
            let empty = BTreeSet::new();
            self.walk_expr(tail, &empty);
        }
        self.active_defers = saved_defers;
    }

    fn walk_expr(&mut self, expr: &MirExpr, future_uses: &BTreeSet<usize>) {
        match &expr.kind {
            MirExprKind::Unary {
                op: UnaryOp::Await,
                operand,
            } => {
                self.walk_expr(operand, future_uses);
                let await_index = self.suspend_points.len();
                let mut live_names = Vec::new();
                for &id in &self.declared_before_await {
                    if future_uses.contains(&id) || self.used_after_await.contains(&id) {
                        self.captured_local_ids.insert(id);
                        if let Some(info) = self.locals.get(id) {
                            live_names.push(info.name.clone());
                        }
                    }
                }
                self.suspend_points.push(SuspendPoint {
                    await_index,
                    from_state: await_index,
                    resume_state: await_index + 1,
                    awaited_ty: expr.ty.clone(),
                    live_locals: live_names,
                    active_defers: self.active_defers,
                    inside_task_scope: self.scope_depth > 0,
                    span: expr.span,
                });
            }
            MirExprKind::Unary { operand, .. } | MirExprKind::Try(operand) => {
                self.walk_expr(operand, future_uses);
            }
            MirExprKind::Binary { left, right, .. } => {
                let mut right_uses = future_uses.clone();
                collect_expr_local_uses(right, &mut right_uses);
                self.walk_expr(left, &right_uses);
                self.walk_expr(right, future_uses);
            }
            MirExprKind::Call { callee, args } => {
                let is_task_scope = matches!(
                    callee,
                    MirCallee::ImportedFunction { module, name }
                        if module == "task" && name == "scope"
                );
                let is_task_timeout = matches!(
                    callee,
                    MirCallee::ImportedFunction { module, name }
                        if module == "task" && name == "timeout"
                );
                if is_task_scope {
                    let spawns = args.iter().map(|a| count_spawns_in_expr(&a.expr)).sum();
                    self.task_scopes.push(TaskScopeSite {
                        spawn_count: spawns,
                        has_timeout: false,
                        active_defers_at_entry: self.active_defers,
                        span: expr.span,
                    });
                    self.scope_depth += 1;
                    for a in args {
                        self.walk_expr(&a.expr, future_uses);
                    }
                    self.scope_depth -= 1;
                    return;
                }
                if is_task_timeout {
                    let spawns = args.iter().map(|a| count_spawns_in_expr(&a.expr)).sum();
                    self.task_scopes.push(TaskScopeSite {
                        spawn_count: spawns,
                        has_timeout: true,
                        active_defers_at_entry: self.active_defers,
                        span: expr.span,
                    });
                }
                match callee {
                    MirCallee::Method { receiver, .. } => self.walk_expr(receiver, future_uses),
                    MirCallee::Dynamic(inner) => self.walk_expr(inner, future_uses),
                    _ => {}
                }
                for a in args {
                    self.walk_expr(&a.expr, future_uses);
                }
            }
            MirExprKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                self.walk_expr(condition, future_uses);
                self.walk_block(then_branch);
                if let Some(eb) = else_branch {
                    self.walk_expr(eb, future_uses);
                }
            }
            MirExprKind::Block(b) | MirExprKind::AsyncBlock(b) => self.walk_block(b),
            MirExprKind::StructLit { fields, .. } => {
                for f in fields {
                    self.walk_expr(&f.value, future_uses);
                }
            }
            MirExprKind::Field { base, .. } => self.walk_expr(base, future_uses),
            MirExprKind::ListLit(es) | MirExprKind::TupleLit(es) => {
                for e in es {
                    self.walk_expr(e, future_uses);
                }
            }
            MirExprKind::MapLit(entries) => {
                for e in entries {
                    self.walk_expr(&e.key, future_uses);
                    self.walk_expr(&e.value, future_uses);
                }
            }
            MirExprKind::Index { base, index } => {
                self.walk_expr(base, future_uses);
                self.walk_expr(index, future_uses);
            }
            MirExprKind::Match { scrutinee, arms } => {
                self.walk_expr(scrutinee, future_uses);
                for arm in arms {
                    if let Some(g) = &arm.guard {
                        self.walk_expr(g, future_uses);
                    }
                    self.walk_expr(&arm.body, future_uses);
                }
            }
            MirExprKind::Lambda { body, .. } => self.walk_expr(body, future_uses),
            MirExprKind::StringInterp(parts) => {
                for p in parts {
                    if let MirStringPart::Expr { expr, .. } = p {
                        self.walk_expr(expr, future_uses);
                    }
                }
            }
            _ => {}
        }
    }
}

fn count_spawns_in_block(block: &MirBlock) -> usize {
    let mut n = 0;
    for s in &block.stmts {
        match s {
            MirStmt::Let { value, .. } => n += count_spawns_in_expr(value),
            MirStmt::Assign { target, value, .. } => {
                n += count_spawns_in_expr(target) + count_spawns_in_expr(value);
            }
            MirStmt::Expr(e)
            | MirStmt::Defer { body: e, .. }
            | MirStmt::Assert { condition: e, .. } => {
                n += count_spawns_in_expr(e);
            }
            MirStmt::Return { value: Some(v), .. } => n += count_spawns_in_expr(v),
            MirStmt::While {
                condition, body, ..
            } => n += count_spawns_in_expr(condition) + count_spawns_in_block(body),
            MirStmt::For { iterable, body, .. } => {
                n += count_spawns_in_expr(iterable) + count_spawns_in_block(body);
            }
            _ => {}
        }
    }
    if let Some(t) = &block.tail_expr {
        n += count_spawns_in_expr(t);
    }
    n
}

fn count_spawns_in_expr(expr: &MirExpr) -> usize {
    match &expr.kind {
        MirExprKind::Call { callee, args } => {
            let mut n = usize::from(matches!(
                callee,
                MirCallee::Method { receiver, method, .. }
                    if matches!(&receiver.ty, Ty::Named { name, .. } if name == "TaskScope")
                        && method == "spawn"
            ));
            for a in args {
                n += count_spawns_in_expr(&a.expr);
            }
            n
        }
        MirExprKind::Lambda { body, .. } => count_spawns_in_expr(body),
        MirExprKind::Block(b) | MirExprKind::AsyncBlock(b) => count_spawns_in_block(b),
        MirExprKind::Unary { operand, .. } | MirExprKind::Try(operand) => {
            count_spawns_in_expr(operand)
        }
        MirExprKind::Binary { left, right, .. } => {
            count_spawns_in_expr(left) + count_spawns_in_expr(right)
        }
        MirExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            count_spawns_in_expr(condition)
                + count_spawns_in_block(then_branch)
                + else_branch.as_ref().map_or(0, |e| count_spawns_in_expr(e))
        }
        MirExprKind::Match { scrutinee, arms } => {
            count_spawns_in_expr(scrutinee)
                + arms
                    .iter()
                    .map(|a| count_spawns_in_expr(&a.body))
                    .sum::<usize>()
        }
        _ => 0,
    }
}

fn collect_block_local_uses(block: &MirBlock, out: &mut BTreeSet<usize>) {
    for stmt in &block.stmts {
        collect_stmt_local_uses(stmt, out);
    }
    if let Some(t) = &block.tail_expr {
        collect_expr_local_uses(t, out);
    }
}

fn collect_stmt_local_uses(stmt: &MirStmt, out: &mut BTreeSet<usize>) {
    match stmt {
        MirStmt::Let { value, .. } => collect_expr_local_uses(value, out),
        MirStmt::Assign { target, value, .. } => {
            collect_expr_local_uses(target, out);
            collect_expr_local_uses(value, out);
        }
        MirStmt::Expr(e)
        | MirStmt::Defer { body: e, .. }
        | MirStmt::Assert { condition: e, .. } => {
            collect_expr_local_uses(e, out);
        }
        MirStmt::Return { value: Some(v), .. } => collect_expr_local_uses(v, out),
        MirStmt::While {
            condition, body, ..
        } => {
            collect_expr_local_uses(condition, out);
            collect_block_local_uses(body, out);
        }
        MirStmt::For { iterable, body, .. } => {
            collect_expr_local_uses(iterable, out);
            collect_block_local_uses(body, out);
        }
        _ => {}
    }
}

fn collect_expr_local_uses(expr: &MirExpr, out: &mut BTreeSet<usize>) {
    match &expr.kind {
        MirExprKind::Local(id) => {
            out.insert(id.0);
        }
        MirExprKind::Unary { operand, .. } | MirExprKind::Try(operand) => {
            collect_expr_local_uses(operand, out);
        }
        MirExprKind::Binary { left, right, .. } => {
            collect_expr_local_uses(left, out);
            collect_expr_local_uses(right, out);
        }
        MirExprKind::Call { callee, args } => {
            match callee {
                MirCallee::Method { receiver, .. } => collect_expr_local_uses(receiver, out),
                MirCallee::Dynamic(inner) => collect_expr_local_uses(inner, out),
                _ => {}
            }
            for a in args {
                collect_expr_local_uses(&a.expr, out);
            }
        }
        MirExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            collect_expr_local_uses(condition, out);
            collect_block_local_uses(then_branch, out);
            if let Some(eb) = else_branch {
                collect_expr_local_uses(eb, out);
            }
        }
        MirExprKind::Block(b) | MirExprKind::AsyncBlock(b) => collect_block_local_uses(b, out),
        MirExprKind::StructLit { fields, .. } => {
            for f in fields {
                collect_expr_local_uses(&f.value, out);
            }
        }
        MirExprKind::Field { base, .. } => collect_expr_local_uses(base, out),
        MirExprKind::ListLit(es) | MirExprKind::TupleLit(es) => {
            for e in es {
                collect_expr_local_uses(e, out);
            }
        }
        MirExprKind::MapLit(entries) => {
            for e in entries {
                collect_expr_local_uses(&e.key, out);
                collect_expr_local_uses(&e.value, out);
            }
        }
        MirExprKind::Index { base, index } => {
            collect_expr_local_uses(base, out);
            collect_expr_local_uses(index, out);
        }
        MirExprKind::Match { scrutinee, arms } => {
            collect_expr_local_uses(scrutinee, out);
            for arm in arms {
                if let Some(g) = &arm.guard {
                    collect_expr_local_uses(g, out);
                }
                collect_expr_local_uses(&arm.body, out);
            }
        }
        MirExprKind::Lambda { body, .. } => collect_expr_local_uses(body, out),
        MirExprKind::StringInterp(parts) => {
            for p in parts {
                if let MirStringPart::Expr { expr, .. } = p {
                    collect_expr_local_uses(expr, out);
                }
            }
        }
        _ => {}
    }
}

// ============================================================================
// 2. Compile-Time Structured Concurrency Orphan-Task Checker (`E2044`)
// ============================================================================

fn check_fn_orphan_task_escapes(source: &SourceFile, f: &MirFn, diagnostics: &mut Vec<Diagnostic>) {
    // Function return type cannot expose `TaskHandle<T>` or `TaskScope`.
    if let Some(cap) = ty_contains_task_capability(&f.sig.return_type) {
        diagnostics.push(build_orphan_task_violation(
            source,
            format!(
                "Function '{}' cannot return '{}' (orphan tasks cannot escape their 'task.scope').",
                f.sig.name, cap
            ),
            f.sig.span,
            format!("cannot return '{cap}' across function boundary"),
            None,
            cap == "TaskHandle",
        ));
    }

    let mut checker = OrphanTaskChecker::new(source, &f.locals, diagnostics);
    checker.check_block(&f.body, None);
}

#[derive(Clone)]
struct ActiveScopeFrame {
    scope_span: ByteSpan,
    /// Locals declared *inside* this `task.scope` closure (allowed to hold `TaskHandle`/`TaskScope`).
    inner_locals: HashSet<usize>,
}

struct OrphanTaskChecker<'a> {
    source: &'a SourceFile,
    locals: &'a [LocalInfo],
    diagnostics: &'a mut Vec<Diagnostic>,
    scope_stack: Vec<ActiveScopeFrame>,
}

impl<'a> OrphanTaskChecker<'a> {
    fn new(
        source: &'a SourceFile,
        locals: &'a [LocalInfo],
        diagnostics: &'a mut Vec<Diagnostic>,
    ) -> Self {
        Self {
            source,
            locals,
            diagnostics,
            scope_stack: Vec::new(),
        }
    }

    fn check_block(&mut self, block: &MirBlock, active_scope_return_check: Option<ByteSpan>) {
        for stmt in &block.stmts {
            match stmt {
                MirStmt::Let {
                    local_id, value, ..
                } => {
                    if let Some(frame) = self.scope_stack.last_mut() {
                        frame.inner_locals.insert(local_id.0);
                    }
                    self.check_expr(value);
                }
                MirStmt::Assign {
                    target,
                    value,
                    span,
                    ..
                } => {
                    self.check_expr(target);
                    self.check_expr(value);
                    // Ban assigning `TaskHandle<T>` or `TaskScope` to a local declared OUTSIDE the
                    // current `task.scope` closure!
                    if let Some(cap) = ty_contains_task_capability(&value.ty)
                        && let Some(root_local) = root_local_of_expr(target)
                        && let Some(frame) = self.scope_stack.last()
                        && !frame.inner_locals.contains(&root_local.0)
                    {
                        let vname = self
                            .locals
                            .get(root_local.0)
                            .map_or("variable", |l| l.name.as_str());
                        self.diagnostics.push(build_orphan_task_violation(
                            self.source,
                            format!(
                                "Cannot assign '{cap}' to outer variable '{vname}'; tasks cannot escape 'task.scope'."
                            ),
                            *span,
                            format!("'{cap}' escapes enclosing 'task.scope' via '{vname}'"),
                            Some((
                                frame.scope_span,
                                "enclosing 'task.scope' starts here".to_string(),
                            )),
                            cap == "TaskHandle",
                        ));
                    }
                }
                MirStmt::Expr(e)
                | MirStmt::Defer { body: e, .. }
                | MirStmt::Assert { condition: e, .. } => {
                    self.check_expr(e);
                }
                MirStmt::Return { value: Some(v), .. } => {
                    self.check_expr(v);
                    if let Some(scope_span) = active_scope_return_check
                        && let Some(cap) = ty_contains_task_capability(&v.ty)
                    {
                        self.diagnostics.push(build_orphan_task_violation(
                            self.source,
                            format!(
                                "Cannot return '{cap}' out of 'task.scope'; await spawned tasks before scope exit."
                            ),
                            v.span,
                            format!("'{cap}' escapes 'task.scope' via return"),
                            Some((scope_span, "enclosing 'task.scope' starts here".to_string())),
                            cap == "TaskHandle",
                        ));
                    }
                }
                MirStmt::Return { value: None, .. } | MirStmt::Const(_) => {}
                MirStmt::While {
                    condition, body, ..
                } => {
                    self.check_expr(condition);
                    self.check_block(body, active_scope_return_check);
                }
                MirStmt::For { iterable, body, .. } => {
                    self.check_expr(iterable);
                    self.check_block(body, active_scope_return_check);
                }
            }
        }
        if let Some(tail) = &block.tail_expr {
            self.check_expr(tail);
            if let Some(scope_span) = active_scope_return_check
                && let Some(cap) = ty_contains_task_capability(&tail.ty)
            {
                self.diagnostics.push(build_orphan_task_violation(
                    self.source,
                    format!(
                        "Cannot return '{cap}' from 'task.scope'; await spawned tasks before scope exit."
                    ),
                    tail.span,
                    format!("'{cap}' escapes 'task.scope'"),
                    Some((scope_span, "enclosing 'task.scope' starts here".to_string())),
                    cap == "TaskHandle",
                ));
            }
        }
    }

    fn check_expr(&mut self, expr: &MirExpr) {
        match &expr.kind {
            MirExprKind::Call { callee, args } => {
                // Entering `task.scope(|s| ...)`
                if matches!(
                    callee,
                    MirCallee::ImportedFunction { module, name }
                        if module == "task" && name == "scope"
                ) {
                    for arg in args {
                        if let MirExprKind::Lambda { params, body } = &arg.expr.kind {
                            let mut inner_locals = HashSet::new();
                            for p in params {
                                inner_locals.insert(p.local_id.0);
                            }
                            self.scope_stack.push(ActiveScopeFrame {
                                scope_span: expr.span,
                                inner_locals,
                            });
                            match &body.kind {
                                MirExprKind::Block(b) | MirExprKind::AsyncBlock(b) => {
                                    self.check_block(b, Some(expr.span));
                                }
                                _ => {
                                    self.check_expr(body);
                                    if let Some(cap) = ty_contains_task_capability(&body.ty) {
                                        self.diagnostics.push(build_orphan_task_violation(
                                            self.source,
                                            format!(
                                                "Cannot return '{cap}' from 'task.scope'; await spawned tasks before scope exit."
                                            ),
                                            body.span,
                                            format!("'{cap}' escapes 'task.scope'"),
                                            Some((
                                                expr.span,
                                                "enclosing 'task.scope' starts here".to_string(),
                                            )),
                                            cap == "TaskHandle",
                                        ));
                                    }
                                }
                            }
                            self.scope_stack.pop();
                        } else {
                            self.check_expr(&arg.expr);
                        }
                    }
                    return;
                }

                // Spawning outside an active `task.scope(|s| ...)` is forbidden!
                if let MirCallee::Method {
                    receiver, method, ..
                } = callee
                    && matches!(&receiver.ty, Ty::Named { name, .. } if name == "TaskScope")
                    && method == "spawn"
                    && self.scope_stack.is_empty()
                {
                    self.diagnostics.push(build_orphan_task_violation(
                        self.source,
                        "Cannot call 'spawn' outside 'task.scope(|s| ...)' (orphan tasks are forbidden).",
                        expr.span,
                        "orphan task spawn outside 'task.scope'",
                        None,
                        false,
                    ));
                }

                match callee {
                    MirCallee::Method { receiver, .. } => self.check_expr(receiver),
                    MirCallee::Dynamic(inner) => self.check_expr(inner),
                    _ => {}
                }
                for a in args {
                    self.check_expr(&a.expr);
                }
            }
            MirExprKind::Unary { operand, .. } | MirExprKind::Try(operand) => {
                self.check_expr(operand);
            }
            MirExprKind::Binary { left, right, .. } => {
                self.check_expr(left);
                self.check_expr(right);
            }
            MirExprKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                let scope_span = self.scope_stack.last().map(|f| f.scope_span);
                self.check_expr(condition);
                self.check_block(then_branch, scope_span);
                if let Some(eb) = else_branch {
                    self.check_expr(eb);
                }
            }
            MirExprKind::Block(b) | MirExprKind::AsyncBlock(b) => {
                let scope_span = self.scope_stack.last().map(|f| f.scope_span);
                self.check_block(b, scope_span);
            }
            MirExprKind::StructLit { fields, .. } => {
                for f in fields {
                    self.check_expr(&f.value);
                    if let Some(cap) = ty_contains_task_capability(&f.value.ty) {
                        self.diagnostics.push(build_orphan_task_violation(
                            self.source,
                            format!(
                                "Cannot store '{cap}' in struct field '{}' (tasks cannot escape 'task.scope').",
                                f.name
                            ),
                            f.value.span,
                            format!("'{cap}' stored into struct field"),
                            self.scope_stack.last().map(|fr| {
                                (
                                    fr.scope_span,
                                    "enclosing 'task.scope' starts here".to_string(),
                                )
                            }),
                            cap == "TaskHandle",
                        ));
                    }
                }
            }
            MirExprKind::Field { base, .. } => self.check_expr(base),
            MirExprKind::ListLit(es) | MirExprKind::TupleLit(es) => {
                for e in es {
                    self.check_expr(e);
                }
            }
            MirExprKind::MapLit(entries) => {
                for e in entries {
                    self.check_expr(&e.key);
                    self.check_expr(&e.value);
                }
            }
            MirExprKind::Index { base, index } => {
                self.check_expr(base);
                self.check_expr(index);
            }
            MirExprKind::Match { scrutinee, arms } => {
                self.check_expr(scrutinee);
                for arm in arms {
                    if let Some(g) = &arm.guard {
                        self.check_expr(g);
                    }
                    self.check_expr(&arm.body);
                }
            }
            MirExprKind::Lambda { body, .. } => self.check_expr(body),
            MirExprKind::StringInterp(parts) => {
                for p in parts {
                    if let MirStringPart::Expr { expr, .. } = p {
                        self.check_expr(expr);
                    }
                }
            }
            _ => {}
        }
    }
}

fn root_local_of_expr(expr: &MirExpr) -> Option<LocalId> {
    match &expr.kind {
        MirExprKind::Local(id) => Some(*id),
        MirExprKind::Field { base, .. } | MirExprKind::Index { base, .. } => {
            root_local_of_expr(base)
        }
        _ => None,
    }
}
