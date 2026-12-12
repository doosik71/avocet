//! RFC-0004 FFI pinning runtime (Week 41).
//!
//! The 64-bit object header has a single `pinned` bit (bit 62). This module layers the
//! semantics the four pinning rules need on top of it:
//!
//! - **Rule 1 — scope pins (`avocet_pin_enter` / `avocet_pin_exit`)**: the compiler brackets
//!   every foreign call with `ffi_pin` / `ffi_unpin`. Pins nest (the same buffer passed twice,
//!   or a scope pin inside an `ffi.pin` guard): the header bit marks depth ≥ 1 and a side table
//!   tracks the extra depth, so only the *outermost* exit clears `flags.pinned`.
//! - **Rule 2 — no reuse / move while pinned**: `avocet_drop_reuse` already refuses pinned
//!   objects (CoW slow path). Additionally, a pinned object whose last owner drops is *parked*
//!   instead of freed, and a pinned list's data buffer is never reallocated or overwritten in
//!   place: [`detach_list_buffer_if_pinned`] copies it to fresh memory first and parks the old
//!   buffer. Foreign code therefore observes a stable address and stable bytes until the
//!   final unpin, which releases everything parked.
//! - **Rule 4 — long-lived guards (`ffi.pin(buf)` → `ffi.PinGuard<T>`)**:
//!   `avocet_pin_guard_acquire` takes `+1` RC and a pin; `avocet_pin_guard_release` (called by
//!   `defer guard.release()` or by a C completion callback) undoes both.
//!
//! Pins can cross threads (asynchronous C I/O completes elsewhere), so the side table is a
//! process-wide mutex. Shared objects serialize pin transitions with this table, while
//! the first pin on a thread-local object is a plain header bit flip.

use std::alloc::{Layout, dealloc};
use std::cell::Cell;
use std::collections::HashMap;
use std::ptr::NonNull;
use std::sync::{LazyLock, Mutex, MutexGuard};

use crate::alloc::{DropFn, avocet_dup, avocet_free, drop_typed, header_ptr_const};
use crate::header::HeaderKind;

struct ParkedObject {
    size: usize,
    align: usize,
    dtor: Option<DropFn>,
}

struct GuardEntry {
    size: usize,
    align: usize,
    count: u32,
}

#[derive(Default)]
struct PinTable {
    /// Pin depth beyond the first level (the header bit encodes depth >= 1).
    extra_depth: HashMap<usize, u32>,
    /// Objects whose last owner dropped while pinned; freed by the final `avocet_pin_exit`.
    parked_objects: HashMap<usize, ParkedObject>,
    /// Old list data buffers detached by CoW while pinned, keyed by list payload address.
    parked_buffers: HashMap<usize, Vec<(usize, Layout)>>,
    /// Live `ffi.PinGuard` registrations (layout needed to drop the guarded object).
    guards: HashMap<usize, GuardEntry>,
}

static PIN_TABLE: LazyLock<Mutex<PinTable>> = LazyLock::new(|| Mutex::new(PinTable::default()));

fn table() -> MutexGuard<'static, PinTable> {
    // A panic while holding the lock leaves the table structurally valid; keep going.
    PIN_TABLE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Thread-local pinning telemetry (mirrors `alloc_stats()` for FFI pin audits).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct PinStats {
    pub pin_enters: u64,
    pub pin_exits: u64,
    /// Pins taken on an already-pinned object (side-table depth > 1).
    pub nested_pins: u64,
    /// Objects whose free was postponed because they were pinned when the last owner dropped.
    pub parked_frees: u64,
    /// Pinned list buffers copied before mutation (rule 2 CoW slow path).
    pub cow_detaches: u64,
    pub guard_acquires: u64,
    pub guard_releases: u64,
}

thread_local! {
    static PIN_STATS: Cell<PinStats> = const { Cell::new(PinStats {
        pin_enters: 0,
        pin_exits: 0,
        nested_pins: 0,
        parked_frees: 0,
        cow_detaches: 0,
        guard_acquires: 0,
        guard_releases: 0,
    }) };
}

fn bump(f: impl FnOnce(&mut PinStats)) {
    PIN_STATS.with(|s| {
        let mut cur = s.get();
        f(&mut cur);
        s.set(cur);
    });
}

/// Returns this thread's pinning telemetry.
pub fn pin_stats() -> PinStats {
    PIN_STATS.with(Cell::get)
}

/// Resets this thread's pinning telemetry.
pub fn reset_pin_stats() {
    PIN_STATS.with(|s| s.set(PinStats::default()));
}

fn is_static(payload_ptr: *const u8) -> bool {
    let hdr = unsafe { &*header_ptr_const(payload_ptr) };
    hdr.kind() == HeaderKind::StaticConst
}

/// Rule 1: takes one pin level on `payload_ptr` (`flags.pinned = 1` on the first level).
///
/// # Safety
/// `payload_ptr` must be null or a live Avocet payload pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_pin_enter(payload_ptr: *mut u8) {
    if payload_ptr.is_null() || is_static(payload_ptr) {
        return;
    }
    let hdr = unsafe { &*header_ptr_const(payload_ptr) };
    bump(|s| s.pin_enters += 1);
    if hdr.kind() == HeaderKind::ThreadLocal && !hdr.is_pinned() {
        hdr.set_pinned(true);
        return;
    }
    let mut pins = table();
    if hdr.is_pinned() {
        *pins.extra_depth.entry(payload_ptr as usize).or_insert(0) += 1;
        bump(|s| s.nested_pins += 1);
    } else {
        hdr.set_pinned(true);
    }
}

/// Rule 1: releases one pin level. On the outermost exit it clears `flags.pinned` and frees
/// anything parked while the object was pinned. Returns `true` if the object is now unpinned.
///
/// # Safety
/// `payload_ptr` must be null or a payload pointer previously passed to [`avocet_pin_enter`]
/// (parked objects stay valid until this call releases them).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_pin_exit(payload_ptr: *mut u8) -> bool {
    if payload_ptr.is_null() || is_static(payload_ptr) {
        return true;
    }
    let key = payload_ptr as usize;
    let hdr = unsafe { &*header_ptr_const(payload_ptr) };
    let (parked_obj, parked_bufs) = {
        let mut t = table();
        if !hdr.is_pinned() {
            return true;
        }
        bump(|s| s.pin_exits += 1);
        if let Some(depth) = t.extra_depth.get_mut(&key) {
            *depth -= 1;
            if *depth == 0 {
                t.extra_depth.remove(&key);
            }
            return false;
        }
        hdr.set_pinned(false);
        (t.parked_objects.remove(&key), t.parked_buffers.remove(&key))
    };
    // Release parked memory outside the lock: destructors may drop (and park) children.
    for (buf, layout) in parked_bufs.unwrap_or_default() {
        unsafe { dealloc(buf as *mut u8, layout) };
    }
    if let Some(obj) = parked_obj {
        if let Some(dtor) = obj.dtor {
            unsafe { dtor(payload_ptr) };
        }
        unsafe { avocet_free(payload_ptr, obj.size, obj.align) };
    }
    true
}

/// Returns the current pin depth of `payload_ptr` (`0` = unpinned).
///
/// # Safety
/// `payload_ptr` must be null or a live (or parked) Avocet payload pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_pin_depth(payload_ptr: *const u8) -> u32 {
    if payload_ptr.is_null() {
        return 0;
    }
    let hdr = unsafe { &*header_ptr_const(payload_ptr) };
    let pins = table();
    u32::from(hdr.is_pinned())
        + pins
            .extra_depth
            .get(&(payload_ptr as usize))
            .copied()
            .unwrap_or(0)
}

/// Rule 2: called by the allocator when the last owner of a *pinned* object drops. The object
/// is kept alive (foreign code may still read it) and freed by the final [`avocet_pin_exit`].
pub(crate) fn park_pinned_object(
    payload_ptr: *mut u8,
    size: usize,
    align: usize,
    dtor: Option<DropFn>,
) {
    table()
        .parked_objects
        .insert(payload_ptr as usize, ParkedObject { size, align, dtor });
    bump(|s| s.parked_frees += 1);
}

/// Rule 2 for list buffers: if `list_payload` is pinned, copies its data buffer (capacity
/// `cap` × 8 bytes) to fresh memory, parks the old buffer until the final unpin, and returns
/// the new buffer. Returns `None` when the list is not pinned (mutate in place).
///
/// # Safety
/// `list_payload` must be a live Avocet list payload whose buffer is `old_data[..cap]`.
pub(crate) unsafe fn detach_list_buffer_if_pinned(
    list_payload: *mut u8,
    old_data: *mut i64,
    len: usize,
    cap: usize,
) -> Option<*mut i64> {
    let hdr = unsafe { &*header_ptr_const(list_payload) };
    if !hdr.is_pinned() || old_data.is_null() || cap == 0 {
        return None;
    }
    let layout = Layout::array::<i64>(cap).expect("avocet-rt: pinned list layout");
    let fresh = unsafe { std::alloc::alloc(layout) as *mut i64 };
    if fresh.is_null() {
        std::alloc::handle_alloc_error(layout);
    }
    unsafe { std::ptr::copy_nonoverlapping(old_data, fresh, len) };
    table()
        .parked_buffers
        .entry(list_payload as usize)
        .or_default()
        .push((old_data as usize, layout));
    bump(|s| s.cow_detaches += 1);
    Some(fresh)
}

/// Rule 2 for a pinned list that grows: the old buffer is parked instead of freed.
/// Returns `true` if the buffer was parked (caller must not deallocate it).
pub(crate) fn park_list_buffer_if_pinned(
    list_payload: *mut u8,
    old_data: *mut i64,
    layout: Layout,
) -> bool {
    let hdr = unsafe { &*header_ptr_const(list_payload) };
    if !hdr.is_pinned() {
        return false;
    }
    table()
        .parked_buffers
        .entry(list_payload as usize)
        .or_default()
        .push((old_data as usize, layout));
    bump(|s| s.cow_detaches += 1);
    true
}

/// Rule 4: `ffi.pin(buf)` — takes `+1` RC and one pin level so `buf` stays alive and
/// immobile after the current call returns. Returns the guard handle (the payload pointer).
///
/// # Safety
/// `payload_ptr` must be null or a live Avocet payload allocated with `(size, align)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_pin_guard_acquire(
    payload_ptr: *mut u8,
    size: usize,
    align: usize,
) -> *mut u8 {
    if payload_ptr.is_null() {
        return payload_ptr;
    }
    unsafe {
        avocet_dup(payload_ptr);
        avocet_pin_enter(payload_ptr);
    }
    table()
        .guards
        .entry(payload_ptr as usize)
        .and_modify(|g| g.count += 1)
        .or_insert(GuardEntry {
            size,
            align,
            count: 1,
        });
    bump(|s| s.guard_acquires += 1);
    payload_ptr
}

/// Rule 4: `guard.release()` (from `defer` or a C completion callback) — drops the pin level
/// and the `+1` RC taken by [`avocet_pin_guard_acquire`]. Returns `true` if this released the
/// last reference and the object was freed. Releasing an unknown guard is a no-op.
///
/// # Safety
/// `guard` must be null or a handle returned by [`avocet_pin_guard_acquire`] that has not been
/// released more times than it was acquired.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_pin_guard_release(guard: *mut u8) -> bool {
    if guard.is_null() {
        return false;
    }
    let layout = {
        let mut t = table();
        let key = guard as usize;
        let Some(entry) = t.guards.get_mut(&key) else {
            return false;
        };
        let layout = (entry.size, entry.align);
        entry.count -= 1;
        if entry.count == 0 {
            t.guards.remove(&key);
        }
        layout
    };
    bump(|s| s.guard_releases += 1);
    unsafe {
        avocet_pin_exit(guard);
        crate::alloc::avocet_drop(guard, layout.0, layout.1)
    }
}

/// Typed Rust-side `ffi.PinGuard<T>`: keeps a heap object alive and pinned until released.
/// Dropping the guard releases it, so Rust embedders cannot leak a pin by accident.
pub struct PinGuard<T> {
    ptr: Option<NonNull<T>>,
}

impl<T> PinGuard<T> {
    /// Pins `ptr` (rule 4): `+1` RC and one pin level.
    ///
    /// # Safety
    /// `ptr` must be a live object allocated by [`crate::alloc_typed`].
    pub unsafe fn new(ptr: NonNull<T>) -> Self {
        unsafe {
            avocet_dup(ptr.as_ptr() as *mut u8);
            avocet_pin_enter(ptr.as_ptr() as *mut u8);
        }
        bump(|s| s.guard_acquires += 1);
        Self { ptr: Some(ptr) }
    }

    /// Raw address handed to foreign code; stable until the guard is released.
    pub fn as_ptr(&self) -> *const T {
        self.ptr
            .map_or(std::ptr::null(), |p| p.as_ptr() as *const T)
    }

    /// Releases the pin and the guard's reference. Returns `true` if the object was freed.
    pub fn release(mut self) -> bool {
        self.release_inner()
    }

    fn release_inner(&mut self) -> bool {
        let Some(ptr) = self.ptr.take() else {
            return false;
        };
        bump(|s| s.guard_releases += 1);
        unsafe {
            avocet_pin_exit(ptr.as_ptr() as *mut u8);
            drop_typed(ptr)
        }
    }
}

impl<T> Drop for PinGuard<T> {
    fn drop(&mut self) {
        self.release_inner();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alloc::{
        alloc_at_typed, alloc_stats, alloc_typed, avocet_is_pinned, drop_reuse_typed,
        reset_alloc_stats,
    };

    #[test]
    fn nested_scope_pins_clear_only_on_outermost_exit() {
        reset_pin_stats();
        let p = alloc_typed(42u64);
        let raw = p.as_ptr() as *mut u8;
        unsafe {
            avocet_pin_enter(raw);
            avocet_pin_enter(raw);
            assert_eq!(avocet_pin_depth(raw), 2);
            assert!(!avocet_pin_exit(raw), "inner exit must keep the pin");
            assert!(avocet_is_pinned(raw));
            assert!(avocet_pin_exit(raw), "outer exit unpins");
            assert!(!avocet_is_pinned(raw));
            assert_eq!(avocet_pin_depth(raw), 0);
            assert!(drop_typed(p));
        }
        let s = pin_stats();
        assert_eq!((s.pin_enters, s.pin_exits, s.nested_pins), (2, 2, 1));
    }

    #[test]
    fn pinned_object_blocks_fbip_reuse_and_forces_cow() {
        // Rule 2: `drop_reuse` on a pinned object must not hand out its memory.
        let p = alloc_typed(7u64);
        let raw = p.as_ptr() as *mut u8;
        unsafe {
            crate::alloc::avocet_dup(raw); // second owner held by the "callback"
            avocet_pin_enter(raw);
            assert!(
                drop_reuse_typed(p).is_none(),
                "pinned object must take the CoW path"
            );
            let fresh = alloc_at_typed(None, 8u64);
            assert_ne!(fresh.as_ptr() as *mut u8, raw, "CoW allocates new memory");
            assert_eq!(*p.as_ptr(), 7, "foreign-visible bytes are unchanged");
            avocet_pin_exit(raw);
            assert!(drop_typed(p));
            assert!(drop_typed(fresh));
        }
    }

    #[test]
    fn last_owner_drop_while_pinned_parks_until_unpin() {
        reset_pin_stats();
        reset_alloc_stats();
        let p = alloc_typed([1u64, 2, 3, 4]);
        let raw = p.as_ptr() as *mut u8;
        unsafe {
            avocet_pin_enter(raw);
            assert!(!drop_typed(p), "pinned object must not be freed yet");
            assert_eq!(
                (*p.as_ptr())[2],
                3,
                "memory stays readable for the C callee"
            );
            assert!(alloc_stats().live_bytes > 0);
            assert!(avocet_pin_exit(raw));
        }
        assert_eq!(pin_stats().parked_frees, 1);
        assert_eq!(
            alloc_stats().live_objects,
            0,
            "parked object freed at final unpin"
        );
    }

    #[test]
    fn c_abi_pin_guard_outlives_owner_and_releases() {
        reset_alloc_stats();
        let p = alloc_typed(99u64);
        let raw = p.as_ptr() as *mut u8;
        unsafe {
            let g = avocet_pin_guard_acquire(raw, 8, 8);
            assert_eq!(g, raw);
            assert!(!drop_typed(p), "guard holds +1 RC");
            assert!(avocet_is_pinned(raw));
            assert_eq!(*(g as *const u64), 99);
            assert!(
                avocet_pin_guard_release(g),
                "release drops the last reference"
            );
            assert!(!avocet_pin_guard_release(g), "double release is a no-op");
        }
        assert_eq!(alloc_stats().live_objects, 0);
    }

    #[test]
    fn typed_pin_guard_composes_with_scope_pins() {
        let p = alloc_typed(5u32);
        let raw = p.as_ptr() as *mut u8;
        let guard = unsafe { PinGuard::new(p) };
        unsafe {
            avocet_pin_enter(raw); // scope pin for a call made while the guard is held
            assert_eq!(avocet_pin_depth(raw), 2);
            avocet_pin_exit(raw);
            assert!(avocet_is_pinned(raw), "guard keeps the object pinned");
        }
        assert_eq!(guard.as_ptr() as *mut u8, raw);
        assert!(!guard.release(), "owner still holds a reference");
        unsafe {
            assert!(!avocet_is_pinned(raw));
            assert!(drop_typed(p));
        }
    }
}
