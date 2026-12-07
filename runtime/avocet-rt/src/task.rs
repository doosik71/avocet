//! Structured Concurrency (`task.scope`), Cooperative Cancellation Trees, Timeout,
//! LIFO `defer` Unwinding, and Coroutine `Poll` Runtime for `avocet-rt` (Week 25).
//!
//! ## Guarantees
//!
//! 1. **Zero Orphan Tasks**: Every task spawned inside [`task_scope`] is joined before the scope
//!    returns — even on error, cancellation, or timeout.
//! 2. **Hierarchical Cancellation Propagation**: Cancelling a parent [`CancelToken`] atomically
//!    cancels all child scopes/tasks and wakes any blocked [`CancelToken::sleep_cancellable`]
//!    immediately via `Condvar`.
//! 3. **Strict LIFO `defer` Cleanup**: Every [`TaskContext`] executes all registered `defer`
//!    cleanups in strict LIFO order upon normal exit, error return, or mid-flight cancellation.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Structured concurrency task failure kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskError {
    /// Task or enclosing `task.scope` was cancelled before completion.
    Cancelled,
    /// Task exceeded its [`task_timeout`] deadline (inner task was cancelled & joined cleanly).
    TimedOut { limit_ms: u64 },
    /// Task panicked on its worker thread.
    Panicked,
}

impl fmt::Display for TaskError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => write!(f, "task cancelled"),
            Self::TimedOut { limit_ms } => write!(f, "task timed out after {limit_ms}ms"),
            Self::Panicked => write!(f, "task panicked"),
        }
    }
}

struct CancelNode {
    cancelled: AtomicBool,
    wake_lock: Mutex<bool>,
    wake_cv: Condvar,
    children: Mutex<Vec<CancelToken>>,
}

/// Thread-safe hierarchical cancellation token with instant `Condvar` wakeup.
#[derive(Clone)]
pub struct CancelToken {
    node: Arc<CancelNode>,
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelToken {
    /// Creates a new root cancellation token in the active (non-cancelled) state.
    pub fn new() -> Self {
        Self {
            node: Arc::new(CancelNode {
                cancelled: AtomicBool::new(false),
                wake_lock: Mutex::new(false),
                wake_cv: Condvar::new(),
                children: Mutex::new(Vec::new()),
            }),
        }
    }

    /// Creates a child token linked to `self`. If `self` is already cancelled, the child starts
    /// cancelled immediately; otherwise cancelling `self` automatically cancels the child.
    pub fn child(&self) -> Self {
        let child = Self::new();
        let mut guard = self.node.children.lock().unwrap();
        if self.is_cancelled() {
            child.cancel();
        } else {
            guard.push(child.clone());
        }
        child
    }

    /// Atomically marks this token (and all descendants) cancelled and wakes waiting threads.
    pub fn cancel(&self) {
        if self.node.cancelled.swap(true, Ordering::AcqRel) {
            return;
        }
        {
            let mut flag = self.node.wake_lock.lock().unwrap();
            *flag = true;
            self.node.wake_cv.notify_all();
        }
        let children: Vec<CancelToken> = {
            let mut guard = self.node.children.lock().unwrap();
            std::mem::take(&mut *guard)
        };
        for child in children {
            child.cancel();
        }
    }

    /// Returns `true` if this token (or any ancestor) has been cancelled.
    #[inline]
    pub fn is_cancelled(&self) -> bool {
        self.node.cancelled.load(Ordering::Acquire)
    }

    /// Sleeps for up to `duration`, waking immediately if cancelled.
    ///
    /// Returns `true` if the full duration elapsed without cancellation, or `false` if cancelled.
    pub fn sleep_cancellable(&self, duration: Duration) -> bool {
        if self.is_cancelled() {
            return false;
        }
        if duration.is_zero() {
            return !self.is_cancelled();
        }
        let deadline = Instant::now() + duration;
        let mut guard = self.node.wake_lock.lock().unwrap();
        while !*guard && !self.is_cancelled() {
            let now = Instant::now();
            if now >= deadline {
                return true;
            }
            let remaining = deadline - now;
            let (new_guard, wait_res) = self.node.wake_cv.wait_timeout(guard, remaining).unwrap();
            guard = new_guard;
            if wait_res.timed_out() {
                return !self.is_cancelled();
            }
        }
        false
    }
}

/// Per-task execution context providing cooperative cancellation and LIFO `defer` unwinding.
pub struct TaskContext {
    token: CancelToken,
    defers: Vec<Box<dyn FnOnce() + Send>>,
}

impl TaskContext {
    /// Creates a new `TaskContext` bound to `token`.
    pub fn new(token: CancelToken) -> Self {
        Self {
            token,
            defers: Vec::new(),
        }
    }

    /// Returns a clone of this task's [`CancelToken`].
    pub fn token(&self) -> CancelToken {
        self.token.clone()
    }

    /// Returns `true` if this task (or its enclosing scope) has been cancelled.
    #[inline]
    pub fn is_cancelled(&self) -> bool {
        self.token.is_cancelled()
    }

    /// Triggers cancellation on this task's token (and any child scopes).
    pub fn cancel(&self) {
        self.token.cancel();
    }

    /// Registers a cleanup closure to execute in strict LIFO order when this task exits
    /// (whether via normal return, error propagation, or cancellation).
    pub fn defer<F>(&mut self, cleanup: F)
    where
        F: FnOnce() + Send + 'static,
    {
        self.defers.push(Box::new(cleanup));
    }

    /// Sleeps for `ms` milliseconds, waking immediately if cancelled (`false` = cancelled).
    pub fn sleep_ms(&self, ms: u64) -> bool {
        self.token.sleep_cancellable(Duration::from_millis(ms))
    }

    /// Explicitly drains all registered `defer` cleanups in strict LIFO order.
    pub fn run_defers_lifo(&mut self) {
        while let Some(cleanup) = self.defers.pop() {
            cleanup();
        }
    }
}

impl Drop for TaskContext {
    fn drop(&mut self) {
        self.run_defers_lifo();
    }
}

type TaskSlot<T> = Arc<(Mutex<Option<Result<T, TaskError>>>, Condvar)>;

/// Handle to a task spawned inside a [`TaskScope`]. Cannot escape the `'scope` lifetime.
pub struct ScopedHandle<'scope, T> {
    slot: TaskSlot<T>,
    _marker: std::marker::PhantomData<&'scope ()>,
}

impl<T> ScopedHandle<'_, T> {
    /// Blocks until the spawned task completes and returns its output (or [`TaskError`]).
    pub fn await_value(self) -> Result<T, TaskError> {
        let (lock, cv) = &*self.slot;
        let mut guard = lock.lock().unwrap();
        while guard.is_none() {
            guard = cv.wait(guard).unwrap();
        }
        guard.take().unwrap()
    }
}

/// Active structured concurrency scope handle (`s` in `task.scope(|s| ...)`).
///
/// All tasks spawned on `s` run concurrently on scoped worker threads and are guaranteed to
/// finish their LIFO `defer` cleanups and join before [`task_scope`] returns.
pub struct TaskScope<'scope, 'env> {
    thread_scope: &'scope thread::Scope<'scope, 'env>,
    token: CancelToken,
}

impl<'scope, 'env> TaskScope<'scope, 'env> {
    /// Returns the scope's cancellation token.
    pub fn token(&self) -> CancelToken {
        self.token.clone()
    }

    /// Cancels all tasks running inside this scope.
    pub fn cancel(&self) {
        self.token.cancel();
    }

    /// Returns `true` if this scope has been cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.token.is_cancelled()
    }

    /// Spawns a concurrent task bound strictly to this scope's lifetime.
    pub fn spawn<T, F>(&self, f: F) -> ScopedHandle<'scope, T>
    where
        T: Send + 'scope,
        F: FnOnce(&mut TaskContext) -> T + Send + 'scope,
    {
        let slot: TaskSlot<T> = Arc::new((Mutex::new(None), Condvar::new()));
        let slot_tx = Arc::clone(&slot);
        let child_token = self.token.child();
        let scope_token = self.token.clone();

        self.thread_scope.spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut ctx = TaskContext::new(child_token);
                let val = f(&mut ctx);
                // Ensure LIFO defers finish BEFORE signalling completion to awaiting caller!
                ctx.run_defers_lifo();
                val
            }));
            let res = match outcome {
                Ok(v) => Ok(v),
                Err(_) => {
                    scope_token.cancel();
                    Err(TaskError::Panicked)
                }
            };
            let (lock, cv) = &*slot_tx;
            let mut guard = lock.lock().unwrap();
            *guard = Some(res);
            cv.notify_all();
        });

        ScopedHandle {
            slot,
            _marker: std::marker::PhantomData,
        }
    }

    /// Spawns a fallible (`Result<T, E>`) concurrent task: if it returns `Err(e)`, the enclosing
    /// scope's [`CancelToken`] is immediately cancelled so all sibling tasks unwind their `defer`
    /// cleanups cleanly!
    pub fn spawn_fallible<T, E, F>(&self, f: F) -> ScopedHandle<'scope, Result<T, E>>
    where
        T: Send + 'scope,
        E: Send + 'scope,
        F: FnOnce(&mut TaskContext) -> Result<T, E> + Send + 'scope,
    {
        let scope_token = self.token.clone();
        self.spawn(move |ctx| {
            let res = f(ctx);
            if res.is_err() {
                scope_token.cancel();
            }
            res
        })
    }
}

/// Runs a structured concurrency scope with a fresh root [`CancelToken`].
///
/// Guarantees that every spawned task completes its LIFO `defer` cleanups and joins before
/// returning. If `body` returns `Err` (or panics), the scope cancels all remaining child tasks
/// before joining them.
pub fn task_scope<R, F>(body: F) -> R
where
    F: for<'scope> FnOnce(&TaskScope<'scope, '_>, &mut TaskContext) -> R,
{
    let root = CancelToken::new();
    task_scope_with_token(root, body)
}

/// Runs a structured concurrency scope linked as a child of `parent_token`.
pub fn task_scope_with_token<R, F>(parent_token: CancelToken, body: F) -> R
where
    F: for<'scope> FnOnce(&TaskScope<'scope, '_>, &mut TaskContext) -> R,
{
    let scope_token = parent_token.child();
    thread::scope(|ts| {
        let scope = TaskScope {
            thread_scope: ts,
            token: scope_token.clone(),
        };
        let mut scope_ctx = TaskContext::new(scope_token.clone());
        let result = body(&scope, &mut scope_ctx);
        // Cancel any un-awaited background tasks still running inside this scope before
        // `thread::scope` joins all child threads, ensuring zero hangs or orphan tasks.
        scope_token.cancel();
        // Run scope-level LIFO defers before returning.
        scope_ctx.run_defers_lifo();
        result
    })
}

/// Runs `body` inside a structured scope with a strict `limit` timeout.
///
/// If `limit` elapses before `body` completes:
/// 1. Cancels the inner task's [`CancelToken`] immediately (waking any cancellable sleep/wait).
/// 2. Joins the inner task thread so all of its LIFO `defer` cleanups finish deterministically.
/// 3. Returns `Err(TaskError::TimedOut { limit_ms })`.
pub fn task_timeout<T, F>(limit: Duration, body: F) -> Result<T, TaskError>
where
    T: Send,
    F: FnOnce(&mut TaskContext) -> T + Send,
{
    let token = CancelToken::new();
    let done: TaskSlot<T> = Arc::new((Mutex::new(None), Condvar::new()));

    thread::scope(|ts| {
        let done_tx = Arc::clone(&done);
        let child_token = token.child();
        ts.spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut ctx = TaskContext::new(child_token);
                let val = body(&mut ctx);
                ctx.run_defers_lifo();
                val
            }));
            let res = match outcome {
                Ok(v) => Ok(v),
                Err(_) => Err(TaskError::Panicked),
            };
            let (lock, cv) = &*done_tx;
            let mut guard = lock.lock().unwrap();
            *guard = Some(res);
            cv.notify_all();
        });

        let (lock, cv) = &*done;
        let deadline = Instant::now() + limit;
        let mut guard = lock.lock().unwrap();
        while guard.is_none() {
            let now = Instant::now();
            if now >= deadline {
                // Deadline expired: trigger cooperative cancellation and let `thread::scope`
                // join the worker thread after its LIFO `defer` cleanups complete!
                drop(guard);
                token.cancel();
                return Err(TaskError::TimedOut {
                    limit_ms: limit.as_millis() as u64,
                });
            }
            let (new_guard, wait_res) = cv.wait_timeout(guard, deadline - now).unwrap();
            guard = new_guard;
            if wait_res.timed_out() && guard.is_none() {
                drop(guard);
                token.cancel();
                return Err(TaskError::TimedOut {
                    limit_ms: limit.as_millis() as u64,
                });
            }
        }
        guard.take().unwrap()
    })
}

// ============================================================================
// Coroutine State Machine Poll Runtime
// ============================================================================

/// Result of polling an Avocet coroutine state machine one step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Poll<T> {
    Pending,
    Ready(T),
    Cancelled,
}

/// Pollable coroutine state machine interface for lowered `async fn` bodies.
pub trait Coroutine {
    type Output;
    fn poll(&mut self, ctx: &mut TaskContext) -> Poll<Self::Output>;
}

/// Drives a [`Coroutine`] state machine to completion or cooperative cancellation,
/// executing all [`TaskContext`] LIFO `defer` cleanups before returning.
pub fn block_on<C: Coroutine>(mut coro: C, ctx: &mut TaskContext) -> Result<C::Output, TaskError> {
    loop {
        if ctx.is_cancelled() {
            ctx.run_defers_lifo();
            return Err(TaskError::Cancelled);
        }
        match coro.poll(ctx) {
            Poll::Ready(val) => {
                ctx.run_defers_lifo();
                return Ok(val);
            }
            Poll::Cancelled => {
                ctx.run_defers_lifo();
                return Err(TaskError::Cancelled);
            }
            Poll::Pending => {
                thread::yield_now();
            }
        }
    }
}

// ============================================================================
// C-ABI Entry Points for Cranelift JIT / AOT Structured Concurrency
// ============================================================================

/// Creates a new heap-boxed [`CancelToken`] handle for a `task.scope` region.
#[unsafe(no_mangle)]
pub extern "C" fn avocet_task_scope_enter() -> *mut u8 {
    let token = Box::new(CancelToken::new());
    Box::into_raw(token) as *mut u8
}

/// Cancels an active `task.scope` handle.
///
/// # Safety
/// `scope_ptr` must be null or a live pointer returned by [`avocet_task_scope_enter`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_task_scope_cancel(scope_ptr: *mut u8) {
    if scope_ptr.is_null() {
        return;
    }
    let token = unsafe { &*(scope_ptr as *const CancelToken) };
    token.cancel();
}

/// Returns `1` if `scope_ptr` has been cancelled, `0` otherwise.
///
/// # Safety
/// `scope_ptr` must be null or a live pointer returned by [`avocet_task_scope_enter`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_task_is_cancelled(scope_ptr: *const u8) -> i64 {
    if scope_ptr.is_null() {
        return 0;
    }
    let token = unsafe { &*(scope_ptr as *const CancelToken) };
    i64::from(token.is_cancelled())
}

/// Cancellable sleep for `ms` milliseconds (`1` = full duration elapsed, `0` = cancelled early).
///
/// # Safety
/// `scope_ptr` must be null or a live pointer returned by [`avocet_task_scope_enter`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_task_sleep_ms(scope_ptr: *const u8, ms: i64) -> i64 {
    if ms <= 0 {
        return 1;
    }
    if scope_ptr.is_null() {
        thread::sleep(Duration::from_millis(ms as u64));
        return 1;
    }
    let token = unsafe { &*(scope_ptr as *const CancelToken) };
    i64::from(token.sleep_cancellable(Duration::from_millis(ms as u64)))
}

/// Cancels and frees a `task.scope` handle created by [`avocet_task_scope_enter`].
///
/// # Safety
/// `scope_ptr` must be null or a live pointer returned by [`avocet_task_scope_enter`],
/// freed at most once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_task_scope_exit(scope_ptr: *mut u8) {
    if scope_ptr.is_null() {
        return;
    }
    let token = unsafe { Box::from_raw(scope_ptr as *mut CancelToken) };
    token.cancel();
    drop(token);
}
