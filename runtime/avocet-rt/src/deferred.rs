//! Thread-local free-list Deferred Drop for `avocet-rt` (Week 20, RFC-0001 §4.4).
//!
//! Dropping deeply nested heap structures (e.g., a 1,000,000-node linked list or deep tree)
//! recursively overflows the OS call stack. Instead, `avocet_drop_deferred` pushes dead objects
//! onto a thread-local worklist (`DEFERRED_FREE_LIST`) and reclaims them iteratively in **O(1)**
//! stack depth — either completely or incrementally within a per-frame node budget.

use std::cell::{Cell, RefCell};

use crate::alloc::{avocet_free, header_ptr_const};
use crate::header::DropAction;

/// Type-specific child pointer scanner invoked right before freeing a deferred object.
///
/// The scanner inspects owned child pointers inside `payload_ptr` and calls
/// [`avocet_enqueue_deferred_child`] on each non-null child. Because enqueueing pushes onto
/// the thread-local free-list instead of recursing, stack depth remains strictly **O(1)**.
pub type ChildScanFn = unsafe extern "C" fn(payload_ptr: *mut u8);

#[derive(Copy, Clone)]
struct DeferredEntry {
    payload_ptr: *mut u8,
    payload_size: usize,
    payload_align: usize,
    child_scan: Option<ChildScanFn>,
}

/// Telemetry for thread-local deferred drop reclamation.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct DeferredDropStats {
    pub enqueued_total: u64,
    pub reclaimed_total: u64,
    pub max_queue_len: usize,
    pub pending_len: usize,
}

thread_local! {
    static DEFERRED_FREE_LIST: RefCell<Vec<DeferredEntry>> = const { RefCell::new(Vec::new()) };
    static IS_DRAINING: Cell<bool> = const { Cell::new(false) };
    static ENQUEUED_TOTAL: Cell<u64> = const { Cell::new(0) };
    static RECLAIMED_TOTAL: Cell<u64> = const { Cell::new(0) };
    static MAX_QUEUE_LEN: Cell<usize> = const { Cell::new(0) };
}

/// Returns current thread-local deferred drop statistics.
pub fn deferred_drop_stats() -> DeferredDropStats {
    let pending_len = DEFERRED_FREE_LIST.with(|q| q.borrow().len());
    DeferredDropStats {
        enqueued_total: ENQUEUED_TOTAL.with(Cell::get),
        reclaimed_total: RECLAIMED_TOTAL.with(Cell::get),
        max_queue_len: MAX_QUEUE_LEN.with(Cell::get),
        pending_len,
    }
}

/// Resets thread-local deferred drop statistics (does not discard pending entries).
pub fn reset_deferred_drop_stats() {
    ENQUEUED_TOTAL.with(|c| c.set(0));
    RECLAIMED_TOTAL.with(|c| c.set(0));
    MAX_QUEUE_LEN.with(|c| c.set(0));
}

/// Returns the number of objects currently waiting in the thread-local deferred free-list.
#[unsafe(no_mangle)]
pub extern "C" fn avocet_deferred_pending() -> usize {
    DEFERRED_FREE_LIST.with(|q| q.borrow().len())
}

/// Decrements RC of `child_ptr`; if it was the last owner, pushes it onto the thread-local
/// deferred free-list without recursing.
///
/// # Safety
/// `child_ptr` must be null or a valid Avocet heap/static payload pointer matching
/// `(child_size, child_align)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_enqueue_deferred_child(
    child_ptr: *mut u8,
    child_size: usize,
    child_align: usize,
    child_scan: Option<ChildScanFn>,
) {
    if child_ptr.is_null() {
        return;
    }
    let hdr = unsafe { &*header_ptr_const(child_ptr) };
    if hdr.drop_ref() == DropAction::Free {
        push_deferred(DeferredEntry {
            payload_ptr: child_ptr,
            payload_size: child_size,
            payload_align: child_align,
            child_scan,
        });
    }
}

#[inline]
fn push_deferred(entry: DeferredEntry) {
    DEFERRED_FREE_LIST.with(|q| {
        let mut list = q.borrow_mut();
        list.push(entry);
        let len = list.len();
        MAX_QUEUE_LEN.with(|m| {
            if len > m.get() {
                m.set(len);
            }
        });
    });
    ENQUEUED_TOTAL.with(|c| c.set(c.get() + 1));
}

#[inline]
fn pop_deferred() -> Option<DeferredEntry> {
    DEFERRED_FREE_LIST.with(|q| q.borrow_mut().pop())
}

/// Drains up to `max_nodes` objects from the thread-local deferred free-list iteratively
/// in **O(1)** stack depth. Returns the number of objects freed in this call.
#[unsafe(no_mangle)]
pub extern "C" fn avocet_drain_deferred(max_nodes: usize) -> usize {
    if max_nodes == 0 {
        return 0;
    }
    // Re-entrancy guard: if already inside a drain loop, return immediately so stack stays O(1).
    let already_draining = IS_DRAINING.with(|flag| {
        if flag.get() {
            true
        } else {
            flag.set(true);
            false
        }
    });
    if already_draining {
        return 0;
    }

    let mut freed = 0usize;
    while freed < max_nodes {
        let Some(entry) = pop_deferred() else {
            break;
        };
        if let Some(scan) = entry.child_scan {
            // SAFETY: `entry.payload_ptr` is uniquely owned (RC reached 0) and live until freed below.
            unsafe { scan(entry.payload_ptr) };
        }
        // SAFETY: All child references have been scanned/enqueued; now deallocate this node.
        unsafe {
            avocet_free(entry.payload_ptr, entry.payload_size, entry.payload_align);
        }
        freed += 1;
    }

    RECLAIMED_TOTAL.with(|c| c.set(c.get() + freed as u64));
    IS_DRAINING.with(|flag| flag.set(false));
    freed
}

/// Drains ALL pending objects from the thread-local deferred free-list iteratively.
#[unsafe(no_mangle)]
pub extern "C" fn avocet_drain_deferred_all() -> usize {
    avocet_drain_deferred(usize::MAX)
}

/// Drops `payload_ptr` using the thread-local deferred free-list with an explicit per-call
/// reclamation budget (`max_nodes`).
///
/// - If `max_nodes == 0`, the object (if dead) is only enqueued for later incremental draining.
/// - Returns `true` if `payload_ptr`'s own RC reached zero (enqueued/freed), `false` otherwise.
///
/// # Safety
/// `payload_ptr` must be null or a valid Avocet heap/static payload pointer matching
/// `(payload_size, payload_align)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_drop_deferred_budget(
    payload_ptr: *mut u8,
    payload_size: usize,
    payload_align: usize,
    child_scan: Option<ChildScanFn>,
    max_nodes: usize,
) -> bool {
    if payload_ptr.is_null() {
        return false;
    }
    let hdr = unsafe { &*header_ptr_const(payload_ptr) };
    if hdr.drop_ref() != DropAction::Free {
        return false;
    }
    push_deferred(DeferredEntry {
        payload_ptr,
        payload_size,
        payload_align,
        child_scan,
    });
    if max_nodes > 0 {
        let _ = avocet_drain_deferred(max_nodes);
    }
    true
}

/// Drops `payload_ptr` and iteratively reclaims all unreachable descendants in **O(1)** stack depth
/// (zero stack overflow even for 1,000,000+ deep linked lists or trees).
///
/// # Safety
/// `payload_ptr` must be null or a valid Avocet heap/static payload pointer matching
/// `(payload_size, payload_align)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_drop_deferred(
    payload_ptr: *mut u8,
    payload_size: usize,
    payload_align: usize,
    child_scan: Option<ChildScanFn>,
) -> bool {
    unsafe {
        avocet_drop_deferred_budget(
            payload_ptr,
            payload_size,
            payload_align,
            child_scan,
            usize::MAX,
        )
    }
}
