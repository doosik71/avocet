//! Perceus heap allocator, C-ABI runtime entry points, and immortal `StaticBox<T>`
//! for `avocet-rt` (Week 17).
//!
//! ## Heap Object Layout
//!
//! Every heap allocation guarantees that the 8-byte [`ObjHeader`] sits immediately
//! before `payload_ptr` (`header_ptr == payload_ptr - 8`), regardless of payload alignment:
//!
//! ```text
//!  align <= 8:  [ ObjHeader (8B) | Payload (payload_size B) ]
//!               ^base == ^header ^payload_ptr (base + 8)
//!
//!  align > 8:   [ pad (align - 8 B) | ObjHeader (8B) | Payload (payload_size B) ]
//!               ^base               ^header          ^payload_ptr (base + align)
//! ```
//!
//! For all standard structs and scalars (`align <= 8`), total heap overhead is **exactly 8 bytes**.

use std::alloc::{Layout, alloc, dealloc, handle_alloc_error};
use std::cell::Cell;
use std::mem::{align_of, size_of};
use std::ptr::{self, NonNull};

use crate::header::{DropAction, HeaderKind, ObjHeader};

/// Destructor callback invoked on `payload_ptr` immediately before deallocating a heap object.
pub type DropFn = unsafe extern "C" fn(*mut u8);

/// Thread-local allocation and Perceus reuse telemetry.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct AllocStats {
    pub alloc_count: u64,
    pub free_count: u64,
    pub reuse_hits: u64,
    pub cow_allocs: u64,
    pub live_objects: u64,
    pub live_bytes: u64,
}

thread_local! {
    static STATS: Cell<AllocStats> = const { Cell::new(AllocStats {
        alloc_count: 0,
        free_count: 0,
        reuse_hits: 0,
        cow_allocs: 0,
        live_objects: 0,
        live_bytes: 0,
    }) };
}

/// Returns a snapshot of the current thread's allocation and FBIP reuse statistics.
pub fn alloc_stats() -> AllocStats {
    STATS.with(Cell::get)
}

/// Resets the current thread's allocation statistics to zero (useful in unit tests).
pub fn reset_alloc_stats() {
    STATS.with(|s| s.set(AllocStats::default()));
}

#[inline]
fn record_alloc(total_bytes: usize) {
    STATS.with(|s| {
        let mut cur = s.get();
        cur.alloc_count += 1;
        cur.live_objects += 1;
        cur.live_bytes += total_bytes as u64;
        s.set(cur);
    });
}

#[inline]
fn record_free(total_bytes: usize) {
    STATS.with(|s| {
        let mut cur = s.get();
        cur.free_count += 1;
        cur.live_objects = cur.live_objects.saturating_sub(1);
        cur.live_bytes = cur.live_bytes.saturating_sub(total_bytes as u64);
        s.set(cur);
    });
}

#[inline]
fn record_reuse_hit() {
    STATS.with(|s| {
        let mut cur = s.get();
        cur.reuse_hits += 1;
        s.set(cur);
    });
}

#[inline]
fn record_cow_alloc() {
    STATS.with(|s| {
        let mut cur = s.get();
        cur.cow_allocs += 1;
        s.set(cur);
    });
}

/// Computes `(Layout, payload_offset)` for a heap object with `(payload_size, payload_align)`.
///
/// Always satisfies:
/// - `eff_align = payload_align.max(8)` (power of two)
/// - `payload_offset = eff_align >= 8`
/// - `header_ptr = payload_ptr - 8` is 8-byte aligned.
#[inline]
pub fn object_layout(payload_size: usize, payload_align: usize) -> (Layout, usize) {
    let eff_align = payload_align.max(align_of::<ObjHeader>());
    assert!(
        eff_align.is_power_of_two(),
        "avocet-rt: payload_align ({payload_align}) must be a power of two"
    );
    let payload_offset = eff_align;
    let total_size = payload_offset
        .checked_add(payload_size)
        .expect("avocet-rt: allocation size overflow");
    let layout = Layout::from_size_align(total_size, eff_align)
        .expect("avocet-rt: invalid allocation layout");
    (layout, payload_offset)
}

/// Returns a pointer to the 8-byte [`ObjHeader`] immediately preceding `payload_ptr`.
///
/// # Safety
/// `payload_ptr` must be a non-null payload pointer created by [`avocet_alloc`] or [`StaticBox`].
#[inline]
pub unsafe fn header_ptr_const(payload_ptr: *const u8) -> *const ObjHeader {
    debug_assert!(!payload_ptr.is_null());
    // SAFETY: Every Avocet heap object and StaticBox places `ObjHeader` at `payload_ptr - 8`.
    unsafe { payload_ptr.sub(size_of::<ObjHeader>()) as *const ObjHeader }
}

/// Returns a mutable pointer to the 8-byte [`ObjHeader`] immediately preceding `payload_ptr`.
///
/// # Safety
/// `payload_ptr` must be a non-null payload pointer created by [`avocet_alloc`] or [`StaticBox`].
#[inline]
pub unsafe fn header_ptr_mut(payload_ptr: *mut u8) -> *mut ObjHeader {
    debug_assert!(!payload_ptr.is_null());
    // SAFETY: Every Avocet heap object and StaticBox places `ObjHeader` at `payload_ptr - 8`.
    unsafe { payload_ptr.sub(size_of::<ObjHeader>()) as *mut ObjHeader }
}

/// Allocates a thread-local (`kind = 00`, `ref_count = 0`, `flags = 00`) Avocet heap object
/// and returns a non-null pointer to its payload.
#[unsafe(no_mangle)]
pub extern "C" fn avocet_alloc(payload_size: usize, payload_align: usize) -> *mut u8 {
    let (layout, payload_offset) = object_layout(payload_size, payload_align);
    // SAFETY: `layout.size()` is always >= 8 (`payload_offset >= 8`).
    let base = unsafe { alloc(layout) };
    if base.is_null() {
        handle_alloc_error(layout);
    }
    // SAFETY: `payload_offset <= layout.size()` and `header` sits at `payload_offset - 8`.
    let payload_ptr = unsafe { base.add(payload_offset) };
    let header_ptr = unsafe { payload_ptr.sub(size_of::<ObjHeader>()) as *mut ObjHeader };
    unsafe {
        ptr::write(header_ptr, ObjHeader::new_thread_local());
    }
    record_alloc(layout.size());
    payload_ptr
}

/// Deallocates a heap object previously returned by [`avocet_alloc`].
///
/// # Safety
/// - `payload_ptr` must have been allocated via [`avocet_alloc`] with the same
///   `(payload_size, payload_align)` and must not be a [`StaticBox`].
/// - Caller must hold the sole remaining reference and must not use `payload_ptr` afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_free(
    payload_ptr: *mut u8,
    payload_size: usize,
    payload_align: usize,
) {
    if payload_ptr.is_null() {
        return;
    }
    let (layout, payload_offset) = object_layout(payload_size, payload_align);
    // SAFETY: `payload_ptr` was constructed as `base + payload_offset`.
    let base = unsafe { payload_ptr.sub(payload_offset) };
    unsafe {
        dealloc(base, layout);
    }
    record_free(layout.size());
}

/// Increments the reference count of `payload_ptr` (`Perceus dup`).
///
/// - Null pointer or `StaticConst` (`kind = 10`): no-op.
/// - `ThreadLocal` (`kind = 00`): plain non-atomic increment.
/// - `SharedAtomic` (`kind = 01`): atomic increment.
///
/// # Safety
/// `payload_ptr` must be null or a live Avocet payload pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_dup(payload_ptr: *mut u8) {
    if payload_ptr.is_null() {
        return;
    }
    // SAFETY: Caller guarantees `payload_ptr` is a valid Avocet object payload.
    let hdr = unsafe { &*header_ptr_const(payload_ptr) };
    hdr.dup();
}

/// Decrements the reference count of `payload_ptr`, freeing it when the last owner drops.
///
/// Returns `true` if the object was freed, or `false` if it remains alive (or is `StaticConst`).
///
/// # Safety
/// `payload_ptr` must be null or a live Avocet payload pointer matching `(payload_size, payload_align)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_drop(
    payload_ptr: *mut u8,
    payload_size: usize,
    payload_align: usize,
) -> bool {
    unsafe { avocet_drop_with_dtor(payload_ptr, payload_size, payload_align, None) }
}

/// Decrements the reference count of `payload_ptr`. If this was the last owner, invokes the
/// optional destructor `dtor(payload_ptr)` to release child fields before freeing the allocation.
///
/// # Safety
/// `payload_ptr` must be null or a live Avocet payload pointer matching `(payload_size, payload_align)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_drop_with_dtor(
    payload_ptr: *mut u8,
    payload_size: usize,
    payload_align: usize,
    dtor: Option<DropFn>,
) -> bool {
    if payload_ptr.is_null() {
        return false;
    }
    let hdr = unsafe { &*header_ptr_const(payload_ptr) };
    match hdr.drop_ref() {
        DropAction::Alive => false,
        DropAction::Free => {
            if let Some(f) = dtor {
                unsafe { f(payload_ptr) };
            }
            unsafe { avocet_free(payload_ptr, payload_size, payload_align) };
            true
        }
    }
}

/// Perceus FBIP `drop_reuse(old)` primitive.
///
/// - If `payload_ptr` is uniquely owned (`rc == 0`), NOT `StaticConst`, and NOT pinned (`flags.pinned == 0`):
///   returns `payload_ptr` directly as a live reuse token (zero `free` / `malloc` calls!).
/// - Otherwise (shared `rc > 0`, pinned across FFI, or `StaticConst`):
///   decrements the reference count if shared and returns `null` so [`avocet_alloc_at`]
///   allocates a fresh copy (Copy-on-Write slow path).
///
/// Note: if a uniquely owned object is **pinned** (`rc == 0 && pinned == 1`), its memory cannot
/// be reused or freed while pinned; `avocet_drop_reuse` returns `null` (forcing CoW allocation)
/// while leaving the pinned buffer intact for the FFI callee!
///
/// # Safety
/// `payload_ptr` must be null or a live Avocet payload pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_drop_reuse(payload_ptr: *mut u8) -> *mut u8 {
    if payload_ptr.is_null() {
        return ptr::null_mut();
    }
    let hdr = unsafe { &*header_ptr_const(payload_ptr) };
    if hdr.is_reusable() {
        return payload_ptr;
    }
    // Shared object (not static, not uniquely owned): drop our reference and force CoW.
    if hdr.kind() != HeaderKind::StaticConst && hdr.ref_count() > 0 {
        let _ = hdr.drop_ref();
    }
    ptr::null_mut()
}

/// Perceus FBIP `alloc_at(token, size, align)` primitive.
///
/// - If `reuse_token` is non-null: resets its header to a fresh thread-local object (`0`)
///   and returns `reuse_token` in-place (**0 `malloc` / `free` calls**).
/// - If `reuse_token` is null: allocates a fresh object via [`avocet_alloc`] (CoW slow path).
///
/// # Safety
/// `reuse_token` must be null or a reuse token returned by [`avocet_drop_reuse`] for an object
/// of identical `(payload_size, payload_align)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_alloc_at(
    reuse_token: *mut u8,
    payload_size: usize,
    payload_align: usize,
) -> *mut u8 {
    if !reuse_token.is_null() {
        let hdr = unsafe { &*header_ptr_const(reuse_token) };
        hdr.reset_for_reuse();
        record_reuse_hit();
        reuse_token
    } else {
        record_cow_alloc();
        avocet_alloc(payload_size, payload_align)
    }
}

/// Promotes a thread-local (`kind = 00`) heap object to `SharedAtomic` (`kind = 01`).
///
/// # Safety
/// `payload_ptr` must be null or a live Avocet payload pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_promote_atomic(payload_ptr: *mut u8) {
    if payload_ptr.is_null() {
        return;
    }
    let hdr = unsafe { &*header_ptr_const(payload_ptr) };
    hdr.promote_to_atomic();
}

/// Sets the FFI pin flag (`flags.pinned = 1`, bit 62) on `payload_ptr`.
///
/// # Safety
/// `payload_ptr` must be null or a live Avocet payload pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_pin(payload_ptr: *mut u8) {
    if payload_ptr.is_null() {
        return;
    }
    let hdr = unsafe { &*header_ptr_const(payload_ptr) };
    hdr.set_pinned(true);
}

/// Clears the FFI pin flag (`flags.pinned = 0`, bit 62) on `payload_ptr`.
///
/// # Safety
/// `payload_ptr` must be null or a live Avocet payload pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_unpin(payload_ptr: *mut u8) {
    if payload_ptr.is_null() {
        return;
    }
    let hdr = unsafe { &*header_ptr_const(payload_ptr) };
    hdr.set_pinned(false);
}

/// Returns `true` if bit 62 (`FLAG_PINNED`) is set on `payload_ptr`.
///
/// # Safety
/// `payload_ptr` must be null or a live Avocet payload pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_is_pinned(payload_ptr: *const u8) -> bool {
    if payload_ptr.is_null() {
        return false;
    }
    let hdr = unsafe { &*header_ptr_const(payload_ptr) };
    hdr.is_pinned()
}

/// Returns `true` if `payload_ptr` is uniquely owned (`ref_count == 0` and not `StaticConst`).
///
/// # Safety
/// `payload_ptr` must be null or a live Avocet payload pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_is_unique(payload_ptr: *const u8) -> bool {
    if payload_ptr.is_null() {
        return false;
    }
    let hdr = unsafe { &*header_ptr_const(payload_ptr) };
    hdr.is_unique()
}

/// Returns the raw 64-bit header word for `payload_ptr` (or `0` if null).
///
/// # Safety
/// `payload_ptr` must be null or a live Avocet payload pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_header_raw(payload_ptr: *const u8) -> u64 {
    if payload_ptr.is_null() {
        return 0;
    }
    let hdr = unsafe { &*header_ptr_const(payload_ptr) };
    hdr.load_raw()
}

/// Immortal compile-time constant wrapper carrying an 8-byte `StaticConst` (`kind = 10`) header
/// immediately before `value`.
///
/// Can live in `static` (`.rodata`) memory and be passed safely to [`avocet_dup`], [`avocet_drop`],
/// and [`avocet_drop_reuse`] with zero memory writes.
///
/// Requires `align_of::<T>() <= 8` so `offset_of!(StaticBox<T>, value) == 8` (verified on access).
#[repr(C, align(8))]
pub struct StaticBox<T> {
    header: ObjHeader,
    value: T,
}

impl<T> StaticBox<T> {
    /// Creates a new compile-time immortal static box with `kind = 10` (`StaticConst`).
    pub const fn new(value: T) -> Self {
        assert!(
            align_of::<T>() <= align_of::<ObjHeader>(),
            "StaticBox<T> requires align_of::<T>() <= 8 so ObjHeader sits at payload_ptr - 8"
        );
        Self {
            header: ObjHeader::new_static_const(),
            value,
        }
    }

    /// Returns a reference to the immortal [`ObjHeader`].
    #[inline]
    pub const fn header(&self) -> &ObjHeader {
        &self.header
    }

    /// Returns a reference to the immutable constant payload.
    #[inline]
    pub const fn get(&self) -> &T {
        &self.value
    }

    /// Returns the raw payload pointer compatible with `avocet_dup`/`avocet_drop`/`avocet_drop_reuse`.
    ///
    /// Note: Because `header.kind == StaticConst`, runtime RC operations never write to this pointer.
    #[inline]
    pub const fn as_payload_ptr(&self) -> *const u8 {
        (&self.value as *const T) as *const u8
    }
}

// --- Ergonomic typed Rust wrappers for runtime internals and tests ---

/// Allocates a thread-local heap object containing `value` and returns its typed payload pointer.
pub fn alloc_typed<T>(value: T) -> NonNull<T> {
    let raw = avocet_alloc(size_of::<T>(), align_of::<T>()) as *mut T;
    unsafe {
        ptr::write(raw, value);
        NonNull::new_unchecked(raw)
    }
}

/// Increments RC on a typed heap payload pointer.
///
/// # Safety
/// `ptr` must point to a live Avocet object of type `T`.
pub unsafe fn dup_typed<T>(ptr: NonNull<T>) {
    unsafe { avocet_dup(ptr.as_ptr() as *mut u8) };
}

/// Decrements RC on a typed heap payload pointer, dropping `T` in place and freeing memory
/// when the last owner is released. Returns `true` if freed.
///
/// # Safety
/// `ptr` must point to a live Avocet object of type `T`.
pub unsafe fn drop_typed<T>(ptr: NonNull<T>) -> bool {
    unsafe extern "C" fn drop_in_place_trampoline<T>(raw: *mut u8) {
        unsafe { ptr::drop_in_place(raw as *mut T) };
    }
    unsafe {
        avocet_drop_with_dtor(
            ptr.as_ptr() as *mut u8,
            size_of::<T>(),
            align_of::<T>(),
            Some(drop_in_place_trampoline::<T>),
        )
    }
}

/// Perceus FBIP `drop_reuse` for a typed heap object.
///
/// If uniquely owned and unpinned, returns `Some(token)` ready for [`alloc_at_typed`] without
/// calling `free` or `malloc` (caller is responsible for overwriting the payload via `alloc_at_typed`).
/// Otherwise drops one reference and returns `None`.
///
/// # Safety
/// `ptr` must point to a live Avocet object of type `T`.
pub unsafe fn drop_reuse_typed<T>(ptr: NonNull<T>) -> Option<NonNull<T>> {
    let token = unsafe { avocet_drop_reuse(ptr.as_ptr() as *mut u8) } as *mut T;
    NonNull::new(token)
}

/// Perceus FBIP `alloc_at` for a typed heap object: overwrites `token` in-place when `Some`,
/// or allocates a new heap object (CoW) when `None`.
///
/// # Safety
/// If `token` is `Some(p)`, `p` must be a live reuse token from [`drop_reuse_typed::<T>`].
pub unsafe fn alloc_at_typed<T>(token: Option<NonNull<T>>, value: T) -> NonNull<T> {
    let raw_token = token.map_or(ptr::null_mut(), |p| p.as_ptr() as *mut u8);
    let dst = unsafe { avocet_alloc_at(raw_token, size_of::<T>(), align_of::<T>()) } as *mut T;
    unsafe {
        ptr::write(dst, value);
        NonNull::new_unchecked(dst)
    }
}
