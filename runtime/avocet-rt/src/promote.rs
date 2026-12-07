//! Iterative Object-Tree Atomic RC Promotion (`kind = 00 -> 01`) for `avocet-rt`
//! (Week 26, RFC-0001 §4.2).
//!
//! When an Avocet heap object crosses a `task.scope` `s.spawn` thread boundary, the
//! compiler emits a promotion boundary call that transitions the object and every
//! reachable heap child from `HeaderKind::ThreadLocal` (`00`) to `HeaderKind::SharedAtomic` (`01`).
//!
//! ## Key Properties
//!
//! - **O(1) stack depth**: Uses a thread-local worklist (`PROMOTE_WORKLIST`) so promoting a
//!   1,000,000-node linked list or deep tree never overflows the OS call stack.
//! - **O(1) short-circuiting**: Objects already marked `SharedAtomic` (`01`) or `StaticConst`
//!   (`10`) are skipped immediately without traversing their subtrees (since promotion is
//!   monotone and every descendant of a `SharedAtomic` object is already atomic or static).
//! - **TSAN-clean**: Every `00 -> 01` transition uses `ObjHeader::promote_to_atomic` with
//!   `Ordering::AcqRel` before the object is published across the `task.scope` spawn edge.

use std::cell::{Cell, RefCell};

use crate::alloc::header_ptr_const;
use crate::collections::list_elems_raw;
use crate::header::HeaderKind;

/// Type-specific child pointer scanner invoked during atomic RC promotion.
///
/// The scanner inspects owned RC child pointers inside `payload_ptr` and calls
/// [`avocet_promote_enqueue_child`] for each non-null child pointer.
pub type PromoteScanFn = unsafe extern "C" fn(payload_ptr: *mut u8);

#[derive(Copy, Clone)]
struct PromoteEntry {
    payload_ptr: *mut u8,
    scan: Option<PromoteScanFn>,
}

/// Thread-local telemetry for atomic RC object-tree promotion.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct PromoteStats {
    pub promoted_nodes: u64,
    pub already_atomic_skips: u64,
    pub static_const_skips: u64,
    pub max_worklist_len: usize,
}

thread_local! {
    static PROMOTE_WORKLIST: RefCell<Vec<PromoteEntry>> = const { RefCell::new(Vec::new()) };
    static IS_PROMOTING: Cell<bool> = const { Cell::new(false) };
    static PROMOTE_STATS: Cell<PromoteStats> = const { Cell::new(PromoteStats {
        promoted_nodes: 0,
        already_atomic_skips: 0,
        static_const_skips: 0,
        max_worklist_len: 0,
    }) };
}

/// Returns a snapshot of the current thread's atomic promotion telemetry.
pub fn promote_stats() -> PromoteStats {
    PROMOTE_STATS.with(Cell::get)
}

/// Resets the current thread's atomic promotion telemetry to zero.
pub fn reset_promote_stats() {
    PROMOTE_STATS.with(|s| s.set(PromoteStats::default()));
}

#[inline]
fn try_promote_header(payload_ptr: *mut u8) -> bool {
    if payload_ptr.is_null() {
        return false;
    }
    let hdr = unsafe { &*header_ptr_const(payload_ptr) };
    match hdr.kind() {
        HeaderKind::ThreadLocal => {
            if hdr.promote_to_atomic() {
                PROMOTE_STATS.with(|s| {
                    let mut st = s.get();
                    st.promoted_nodes += 1;
                    s.set(st);
                });
                true
            } else {
                PROMOTE_STATS.with(|s| {
                    let mut st = s.get();
                    st.already_atomic_skips += 1;
                    s.set(st);
                });
                false
            }
        }
        HeaderKind::SharedAtomic => {
            PROMOTE_STATS.with(|s| {
                let mut st = s.get();
                st.already_atomic_skips += 1;
                s.set(st);
            });
            false
        }
        HeaderKind::StaticConst | HeaderKind::Reserved => {
            PROMOTE_STATS.with(|s| {
                let mut st = s.get();
                st.static_const_skips += 1;
                s.set(st);
            });
            false
        }
    }
}

#[inline]
fn push_worklist(entry: PromoteEntry) {
    PROMOTE_WORKLIST.with(|w| {
        let mut list = w.borrow_mut();
        list.push(entry);
        let len = list.len();
        PROMOTE_STATS.with(|s| {
            let mut st = s.get();
            if len > st.max_worklist_len {
                st.max_worklist_len = len;
                s.set(st);
            }
        });
    });
}

#[inline]
fn pop_worklist() -> Option<PromoteEntry> {
    PROMOTE_WORKLIST.with(|w| w.borrow_mut().pop())
}

/// Enqueues a child heap object onto the thread-local promotion worklist if it is non-null
/// and transitions from `ThreadLocal` (`00`) to `SharedAtomic` (`01`).
///
/// Called by compiler-generated type-specific [`PromoteScanFn`] scanners.
///
/// # Safety
/// `child_ptr` must be null or a valid Avocet heap/static payload pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_promote_enqueue_child(
    child_ptr: *mut u8,
    scan: Option<PromoteScanFn>,
) {
    if try_promote_header(child_ptr) && scan.is_some() {
        push_worklist(PromoteEntry {
            payload_ptr: child_ptr,
            scan,
        });
    }
}

/// Promotes `payload_ptr` and all reachable RC-managed descendants from `ThreadLocal` (`00`)
/// to `SharedAtomic` (`01`) iteratively in **O(1)** stack depth.
///
/// Returns the total number of objects transitioned from `00` to `01` by this call.
///
/// # Safety
/// `payload_ptr` must be null or a valid Avocet heap/static payload pointer compatible with `scan`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_promote_tree(
    payload_ptr: *mut u8,
    scan: Option<PromoteScanFn>,
) -> usize {
    if !try_promote_header(payload_ptr) {
        return 0;
    }

    let start_promoted = PROMOTE_STATS.with(|s| s.get().promoted_nodes);
    if scan.is_some() {
        push_worklist(PromoteEntry { payload_ptr, scan });
    }

    // Re-entrancy guard: if invoked inside an active promotion loop, let the outer loop drain.
    let already_promoting = IS_PROMOTING.with(|flag| {
        if flag.get() {
            true
        } else {
            flag.set(true);
            false
        }
    });
    if already_promoting {
        return 1;
    }

    while let Some(entry) = pop_worklist() {
        if let Some(child_scan) = entry.scan {
            // SAFETY: `entry.payload_ptr` is a live object whose header was just promoted.
            unsafe { child_scan(entry.payload_ptr) };
        }
    }

    IS_PROMOTING.with(|flag| flag.set(false));
    let end_promoted = PROMOTE_STATS.with(|s| s.get().promoted_nodes);
    // Include the root node itself (which incremented `promoted_nodes` before `start_promoted`).
    (end_promoted - start_promoted) as usize + 1
}

/// Promotes a Perceus heap string (`AvocetStr`, leaf object with no RC children) from `00` to `01`.
///
/// Returns `1` if promoted, `0` if null/already atomic/static const.
///
/// # Safety
/// `s` must be null or a valid Avocet string payload pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_promote_str(s: *mut u8) -> usize {
    usize::from(try_promote_header(s))
}

/// Promotes a Perceus heap list (`AvocetList`) holding non-RC primitive elements (`[i64]`, `[f64]`,
/// `[bool]`, `[Id<T>]`) from `00` to `01`.
///
/// Returns `1` if promoted, `0` if null/already atomic/static const.
///
/// # Safety
/// `list` must be null or a valid pointer returned by `avocet_list_new`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_promote_list_shallow(list: *mut u8) -> usize {
    usize::from(try_promote_header(list))
}

/// Promotes a Perceus heap list (`AvocetList`) holding RC-managed elements (e.g. `[str]`, `[Node]`)
/// from `00` to `01`, recursively promoting every non-null element with `elem_scan`.
///
/// Returns the total number of heap objects transitioned from `00` to `01`.
///
/// # Safety
/// `list` must be null or a valid pointer returned by `avocet_list_new` whose elements are
/// null or valid Avocet payload pointers compatible with `elem_scan`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_promote_list(
    list: *mut u8,
    elem_scan: Option<PromoteScanFn>,
) -> usize {
    if !try_promote_header(list) {
        return 0;
    }
    let mut count = 1usize;
    let elems = unsafe { list_elems_raw(list) };
    for &raw_word in elems {
        let child = raw_word as usize as *mut u8;
        if !child.is_null() {
            count += unsafe { avocet_promote_tree(child, elem_scan) };
        }
    }
    count
}

/// Promotes a tagged union box (`enum`, `Option<T>`, `Result<T, E>`) and any RC-managed payload
/// fields selected by bitmask `rc_field_mask` (bit `i` = field `i` is a heap pointer).
///
/// Returns the total number of heap objects transitioned from `00` to `01`.
///
/// # Safety
/// `tagged` must be null or a valid pointer returned by `avocet_tagged_alloc`/`avocet_tagged_new1`
/// with at least `arity` fields; every field whose bit is set in `rc_field_mask` must be null or
/// a valid Avocet payload pointer compatible with `field_scan`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_promote_tagged(
    tagged: *mut u8,
    arity: usize,
    rc_field_mask: u64,
    field_scan: Option<PromoteScanFn>,
) -> usize {
    if !try_promote_header(tagged) {
        return 0;
    }
    let mut count = 1usize;
    let slots = tagged as *const i64;
    for i in 0..arity.min(64) {
        if (rc_field_mask & (1u64 << i)) != 0 {
            let child = unsafe { *slots.add(1 + i) } as usize as *mut u8;
            if !child.is_null() {
                count += unsafe { avocet_promote_tree(child, field_scan) };
            }
        }
    }
    count
}
