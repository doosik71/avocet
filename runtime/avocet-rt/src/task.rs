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

use std::cell::{Cell, RefCell, UnsafeCell};
use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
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
        if let Some(pool) = TASK_POOL.get() {
            let _jobs = pool.jobs.lock().unwrap();
            pool.ready.notify_all();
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

type Completion = Arc<(Mutex<Option<bool>>, Condvar)>;

struct ScheduledTask {
    poll: TaskPoll,
    frame: usize,
    token: CancelToken,
    scope_token: Option<CancelToken>,
    audit: crate::alloc::TaskAudit,
    completion: Completion,
    suspended_at: Instant,
    delay: Duration,
}

impl ScheduledTask {
    fn remaining(&self) -> Duration {
        if self.token.is_cancelled() {
            Duration::ZERO
        } else {
            self.delay.saturating_sub(self.suspended_at.elapsed())
        }
    }

    fn poll_once(mut self, pool: &TaskPool) {
        let frame = std::ptr::with_exposed_provenance_mut(self.frame);
        let previous = CURRENT_SCOPE_TOKEN.replace(self.scope_token.clone());
        let delay = self
            .audit
            .run(|| poll_with_token(self.poll, frame, &self.token));
        CURRENT_SCOPE_TOKEN.replace(previous);
        if delay > 0 && !self.token.is_cancelled() {
            self.delay = Duration::from_millis(delay as u64);
            self.suspended_at = Instant::now();
            pool.submit(self);
        } else {
            *self.completion.0.lock().unwrap() = Some(delay == 0);
            self.completion.1.notify_all();
        }
    }
}

struct TaskPool {
    jobs: Mutex<VecDeque<ScheduledTask>>,
    ready: Condvar,
}

static TASK_POOL: OnceLock<TaskPool> = OnceLock::new();

thread_local! {
    static POOL_WORKER: Cell<bool> = const { Cell::new(false) };
    static CURRENT_TOKEN: RefCell<Option<CancelToken>> = const { RefCell::new(None) };
    static CURRENT_SCOPE_TOKEN: RefCell<Option<CancelToken>> = const { RefCell::new(None) };
    static LAST_RUN_COMPLETED: Cell<bool> = const { Cell::new(false) };
}

impl TaskPool {
    fn shared() -> &'static Self {
        TASK_POOL.get_or_init(|| {
            let pool = Self {
                jobs: Mutex::new(VecDeque::new()),
                ready: Condvar::new(),
            };
            // Workers must access the published pool. They wait on OnceLock until it is ready.
            let workers = thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 8));
            for _ in 0..workers {
                thread::spawn(|| {
                    POOL_WORKER.set(true);
                    let pool = Self::shared();
                    loop {
                        pool.take_ready(true).unwrap().poll_once(pool);
                    }
                });
            }
            pool
        })
    }

    fn submit(&self, job: ScheduledTask) {
        self.jobs.lock().unwrap().push_back(job);
        self.ready.notify_all();
    }

    fn take_ready(&self, wait: bool) -> Option<ScheduledTask> {
        let mut queue = self.jobs.lock().unwrap();
        loop {
            let next = queue
                .iter()
                .enumerate()
                .map(|(i, job)| (i, job.remaining()))
                .min_by_key(|(_, delay)| *delay);
            match next {
                Some((index, delay)) if delay.is_zero() => return queue.remove(index),
                _ if !wait => return None,
                Some((_, delay)) => {
                    queue = self
                        .ready
                        .wait_timeout(queue, delay.min(Duration::from_secs(3600)))
                        .unwrap()
                        .0;
                }
                None => queue = self.ready.wait(queue).unwrap(),
            }
        }
    }
}

fn wait_for_task(slot: &Completion) -> bool {
    let (result, ready) = &**slot;
    let mut value = result.lock().unwrap();
    while value.is_none() {
        if POOL_WORKER.get() {
            // A nested join must make progress even when the other workers are also joining.
            drop(value);
            let pool = TaskPool::shared();
            if let Some(job) = pool.take_ready(false) {
                job.poll_once(pool);
            }
            value = result.lock().unwrap();
            if value.is_none() {
                value = ready
                    .wait_timeout(value, Duration::from_millis(1))
                    .unwrap()
                    .0;
            }
        } else {
            value = ready.wait(value).unwrap();
        }
    }
    value.unwrap()
}

/// Lend a worker slot while the current worker waits on network I/O. Run the queued
/// job on a different stack: it may need the waiting task to resume before it can finish.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn lend_network_worker() {
    use std::sync::atomic::AtomicUsize;
    static HELPERS: AtomicUsize = AtomicUsize::new(0);
    const MAX_HELPERS: usize = 64;
    if !POOL_WORKER.get() {
        return;
    }
    if HELPERS.fetch_add(1, Ordering::Relaxed) >= MAX_HELPERS {
        HELPERS.fetch_sub(1, Ordering::Relaxed);
        return;
    }
    let pool = TaskPool::shared();
    let Some(job) = pool.take_ready(false) else {
        HELPERS.fetch_sub(1, Ordering::Release);
        return;
    };
    let pending = Arc::new(Mutex::new(Some(job)));
    let borrowed = Arc::clone(&pending);
    if thread::Builder::new()
        .name("avocet-network-worker".into())
        .spawn(move || {
            POOL_WORKER.set(true);
            let job = borrowed.lock().unwrap().take().unwrap();
            job.poll_once(pool);
            HELPERS.fetch_sub(1, Ordering::Release);
        })
        .is_err()
    {
        pool.submit(pending.lock().unwrap().take().unwrap());
        HELPERS.fetch_sub(1, Ordering::Release);
    }
}

/// Offloads a blocking filesystem operation. The operation runs without an Avocet heap
/// borrow, and its Rust result is handed back to the caller after the worker completes.
pub(crate) fn offload_io<T: Send, F: FnOnce() -> std::io::Result<T> + Send>(
    body: F,
) -> std::io::Result<T> {
    if avocet_task_current_cancelled() != 0 {
        return Err(std::io::ErrorKind::Interrupted.into());
    }
    struct Operation<F, T> {
        body: Option<F>,
        result: Option<std::io::Result<T>>,
    }
    unsafe extern "C" fn run<T, F: FnOnce() -> std::io::Result<T>>(frame: *mut u8) -> i64 {
        let operation = unsafe { &mut *frame.cast::<Operation<F, T>>() };
        operation.result = operation.body.take().map(|body| body());
        0
    }
    let mut operation = Operation {
        body: Some(body),
        result: None,
    };
    let completion = Arc::new((Mutex::new(None), Condvar::new()));
    TaskPool::shared().submit(ScheduledTask {
        poll: run::<T, F>,
        frame: std::ptr::from_mut(&mut operation).expose_provenance(),
        token: CancelToken::new(),
        scope_token: None,
        audit: crate::alloc::TaskAudit::default(),
        completion: completion.clone(),
        suspended_at: Instant::now(),
        delay: Duration::ZERO,
    });
    wait_for_task(&completion);
    operation
        .result
        .expect("worker completed the registered filesystem operation")
}

struct NativeScope {
    token: CancelToken,
    tasks: Mutex<Vec<Completion>>,
    compiled: Mutex<Vec<Arc<CompiledTask>>>,
}

struct CompiledTask {
    completion: Completion,
    words: Box<[UnsafeCell<u64>]>,
    cleanup: unsafe extern "C" fn(*mut u8),
}

// The worker exclusively accesses the frame until its completion is published. The caller
// reads the result and destroys captures only after waiting for that completion.
unsafe impl Sync for CompiledTask {}

impl CompiledTask {
    fn frame(&self) -> *mut u8 {
        self.words[0].get().cast()
    }
}

impl Drop for CompiledTask {
    fn drop(&mut self) {
        unsafe { (self.cleanup)(self.frame()) };
    }
}

/// A poll callback returns zero when its result is in the frame, a positive sleep duration
/// in milliseconds when suspended, or a negative value when cancelled.
pub type TaskPoll = unsafe extern "C" fn(*mut u8) -> i64;

// AOT traps exit directly. The JIT supplies its thread-local trap bridge under these names.
#[unsafe(no_mangle)]
pub extern "C" fn avocet_task_take_trap() -> u64 {
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn avocet_task_restore_trap(_word: u64) {}

/// Cancels the enclosing scope when an outlined task returns an error.
#[unsafe(no_mangle)]
pub extern "C" fn avocet_task_cancel_siblings() {
    if let Some(token) = CURRENT_SCOPE_TOKEN.with(|token| token.borrow().clone()) {
        token.cancel();
    }
}

fn poll_with_token(poll: TaskPoll, frame: *mut u8, token: &CancelToken) -> i64 {
    if token.is_cancelled() {
        return -1;
    }
    enter_poll(poll, frame, token)
}

fn enter_poll(poll: TaskPoll, frame: *mut u8, token: &CancelToken) -> i64 {
    struct RestoreToken(Option<CancelToken>);
    impl Drop for RestoreToken {
        fn drop(&mut self) {
            CURRENT_TOKEN.replace(self.0.take());
        }
    }
    let _restore = RestoreToken(CURRENT_TOKEN.replace(Some(token.clone())));
    unsafe { poll(frame) }
}

fn drive_poll(poll: TaskPoll, frame: *mut u8, token: CancelToken) -> bool {
    if token.is_cancelled() {
        return false;
    }
    loop {
        // After the first poll the frame must visit its cleanup edge even if cancellation
        // arrives between waking and polling again.
        match enter_poll(poll, frame, &token) {
            0 => return true,
            delay if delay > 0 => {
                // Keep the timeout within the platform Instant and Condvar ranges.
                let mut remaining = delay as u64;
                while remaining > 0 {
                    let chunk = remaining.min(86_400_000);
                    if !token.sleep_cancellable(Duration::from_millis(chunk)) {
                        // A generated frame resumes into its cancellation edge and unwinds
                        // the defers that were active at the suspension site.
                        enter_poll(poll, frame, &token);
                        return false;
                    }
                    remaining -= chunk;
                }
            }
            _ => return false,
        }
    }
}

/// Drives a poll callback on the current thread, inheriting any enclosing task's token.
/// Returns one on completion and zero on cancellation.
///
/// # Safety
/// The frame must satisfy the callback's requirements until this call returns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_task_run(poll: TaskPoll, frame: *mut u8) -> i64 {
    let token = CURRENT_TOKEN
        .with(|current| current.borrow().clone())
        .unwrap_or_default();
    let completed = drive_poll(poll, frame, token);
    LAST_RUN_COMPLETED.set(completed);
    i64::from(completed)
}

/// Reports completion of the coroutine just driven on this worker by its callback adapter.
#[unsafe(no_mangle)]
pub extern "C" fn avocet_task_last_run_completed() -> i64 {
    i64::from(LAST_RUN_COMPLETED.get())
}

/// Checks the token of the task running on this thread.
#[unsafe(no_mangle)]
pub extern "C" fn avocet_task_current_cancelled() -> i64 {
    i64::from(CURRENT_TOKEN.with(|current| {
        current
            .borrow()
            .as_ref()
            .is_some_and(CancelToken::is_cancelled)
    }))
}

/// Schedules a poll callback on the worker pool. The caller retains ownership of the frame.
///
/// # Safety
/// `scope_ptr` must name a live C scope. The frame must be safe to send to a worker thread and
/// remain exclusively accessible to the callback until await, join, or scope exit completes.
/// The returned handle must be joined exactly once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_task_spawn(
    scope_ptr: *mut u8,
    poll: TaskPoll,
    frame: *mut u8,
) -> *mut u8 {
    let scope = unsafe { &*scope_ptr.cast::<NativeScope>() };
    let slot: Completion = Arc::new((Mutex::new(None), Condvar::new()));
    scope.tasks.lock().unwrap().push(slot.clone());
    TaskPool::shared().submit(ScheduledTask {
        completion: slot.clone(),
        token: scope.token.child(),
        scope_token: Some(scope.token.clone()),
        audit: crate::alloc::TaskAudit::inherit(),
        poll,
        frame: frame.expose_provenance(),
        suspended_at: Instant::now(),
        delay: Duration::ZERO,
    });
    Box::into_raw(Box::new(slot)).cast()
}

/// Waits for the task. Returns one on completion and zero on cancellation.
///
/// # Safety
/// The handle must be live and must not be consumed by a concurrent join.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_task_await(handle: *const u8) -> i64 {
    i64::from(wait_for_task(unsafe { &*handle.cast::<Completion>() }))
}

/// Waits for the task and consumes its handle.
///
/// # Safety
/// The handle must be live and exclusively owned by the caller.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_task_join(handle: *mut u8) -> i64 {
    let slot = unsafe { Box::from_raw(handle.cast::<Completion>()) };
    i64::from(wait_for_task(&slot))
}

/// Starts a compiled closure. The scope owns the returned handle and its captures.
///
/// # Safety
/// `scope_ptr` must name a live scope. `args` must contain `count` valid capture words,
/// each with one owned reference for heap values. Both callbacks must accept a frame of
/// two result words followed by those captures, and remain callable until scope exit.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_task_spawn_words(
    scope_ptr: *mut u8,
    poll: TaskPoll,
    cleanup: unsafe extern "C" fn(*mut u8),
    args: *const u64,
    count: usize,
) -> *const u8 {
    let scope = unsafe { &*scope_ptr.cast::<NativeScope>() };
    let mut words = Vec::with_capacity(count + 2);
    words.extend([UnsafeCell::new(0), UnsafeCell::new(0)]);
    if count != 0 {
        words.extend(
            unsafe { std::slice::from_raw_parts(args, count) }
                .iter()
                .copied()
                .map(UnsafeCell::new),
        );
    }
    let task = Arc::new(CompiledTask {
        completion: Arc::new((Mutex::new(None), Condvar::new())),
        words: words.into_boxed_slice(),
        cleanup,
    });
    let result = Arc::as_ptr(&task).cast();
    let job = ScheduledTask {
        completion: task.completion.clone(),
        token: scope.token.child(),
        scope_token: Some(scope.token.clone()),
        audit: crate::alloc::TaskAudit::inherit(),
        poll,
        frame: task.frame().expose_provenance(),
        suspended_at: Instant::now(),
        delay: Duration::ZERO,
    };
    scope.compiled.lock().unwrap().push(task);
    TaskPool::shared().submit(job);
    result
}

/// Waits for a compiled task and copies its result and trap words.
///
/// # Safety
/// The handle must belong to an active scope. `output` must hold two writable words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_task_await_words(handle: *const u8, output: *mut u64) -> i64 {
    let task = unsafe { &*handle.cast::<CompiledTask>() };
    let completed = wait_for_task(&task.completion);
    unsafe {
        output.write(*task.words[0].get());
        output.add(1).write(*task.words[1].get());
    }
    i64::from(completed)
}

/// Waits for a compiled timeout callback, cancelling and joining it on deadline.
///
/// # Safety
/// The scope and its task handle must be live, and `output` must hold two writable words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_task_timeout_words(
    scope: *mut u8,
    handle: *const u8,
    ms: i64,
    output: *mut u64,
) -> i64 {
    let scope = unsafe { &*scope.cast::<NativeScope>() };
    let task = unsafe { &*handle.cast::<CompiledTask>() };
    let limit = Duration::from_millis(ms.max(0) as u64);
    let start = Instant::now();
    let wait_until_deadline = || {
        let (result, ready) = &*task.completion;
        let mut value = result.lock().unwrap();
        while value.is_none() {
            let remaining = limit.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                drop(value);
                scope.token.cancel();
                return false;
            }
            value = ready
                .wait_timeout(value, remaining.min(Duration::from_secs(3600)))
                .unwrap()
                .0;
        }
        *value == Some(true)
    };
    let completed = if POOL_WORKER.get() {
        // Joining on a worker may run the callback inline. Keep the timer independent
        // so it can interrupt a sleeping callback even if every pool worker is busy.
        thread::scope(|threads| {
            let timer = threads.spawn(wait_until_deadline);
            wait_for_task(&task.completion);
            timer.join().unwrap()
        })
    } else {
        let completed = wait_until_deadline();
        wait_for_task(&task.completion);
        completed
    };
    // A trap is restored by scope_close. Do not expose a trapped callback's value as a Result.
    if completed && unsafe { *task.words[1].get() == 0 } {
        unsafe {
            output.write(*task.words[0].get());
            output.add(1).write(*task.words[1].get());
        }
        1
    } else {
        0
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn avocet_task_timeout_message() -> *mut u8 {
    let message = b"task timed out";
    unsafe { crate::collections::avocet_str_new(message.as_ptr(), message.len()) }
}

/// Creates a scope that owns cancellation and completion for its spawned tasks.
#[unsafe(no_mangle)]
pub extern "C" fn avocet_task_scope_enter() -> *mut u8 {
    let token = CURRENT_TOKEN
        .with(|current| current.borrow().as_ref().map(CancelToken::child))
        .unwrap_or_default();
    Box::into_raw(Box::new(NativeScope {
        token,
        tasks: Mutex::new(Vec::new()),
        compiled: Mutex::new(Vec::new()),
    }))
    .cast()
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
    unsafe { &*scope_ptr.cast::<NativeScope>() }.token.cancel();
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
    i64::from(
        unsafe { &*scope_ptr.cast::<NativeScope>() }
            .token
            .is_cancelled(),
    )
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
    let scope = unsafe { &*scope_ptr.cast::<NativeScope>() };
    i64::from(
        scope
            .token
            .sleep_cancellable(Duration::from_millis(ms as u64)),
    )
}

/// Cancels and frees a `task.scope` handle created by [`avocet_task_scope_enter`].
///
/// # Safety
/// `scope_ptr` must be null or a live pointer returned by [`avocet_task_scope_enter`],
/// freed at most once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_task_scope_exit(scope_ptr: *mut u8) {
    unsafe { avocet_task_scope_close(scope_ptr) };
}

/// Closes a compiled scope and reports the first worker trap, encoded as a nonzero word.
///
/// # Safety
/// The scope must be null or exclusively owned by this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_task_scope_close(scope_ptr: *mut u8) -> u64 {
    if scope_ptr.is_null() {
        return 0;
    }
    let scope = unsafe { Box::from_raw(scope_ptr.cast::<NativeScope>()) };
    scope.token.cancel();
    for task in scope.tasks.into_inner().unwrap() {
        wait_for_task(&task);
    }
    let mut trap = 0;
    for task in scope.compiled.into_inner().unwrap() {
        wait_for_task(&task.completion);
        if trap == 0 {
            trap = unsafe { *task.words[1].get() };
        }
    }
    trap
}
