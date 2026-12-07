//! RFC-0001 §4.1 64-bit Perceus object header (`ObjHeader`).
//!
//! Every heap-allocated and static-const Avocet object carries a single 8-byte header
//! immediately preceding its payload (`payload_ptr - 8`):
//!
//! ```text
//!  63   62   61   60  59                                               0
//! +----+----+----+----+-------------------------------------------------+
//! |DBG |PIN |  kind   |                   ref_count                     |
//! | 1b | 1b |   2b    |                     60 bit                      |
//! +----+----+----+----+-------------------------------------------------+
//! ```
//!
//! - `ref_count` (`0..=59`): biased by `-1`, so **`0` means uniquely owned** (1 logical owner).
//!   This enables single-instruction uniqueness checks for Perceus FBIP fast paths.
//! - `kind` (`60..=61`):
//!   - `0b00`: `ThreadLocal` — non-atomic plain integer add/sub (zero `LOCK` prefix overhead).
//!   - `0b01`: `SharedAtomic` — atomic `fetch_add`/CAS when an object crosses a thread boundary.
//!   - `0b10`: `StaticConst` — immortal compile-time constant (`dup`/`drop` are complete no-ops).
//!   - `0b11`: `Reserved`.
//! - `flags` (`62..=63`):
//!   - Bit 62 (`FLAG_PINNED`): object is pinned across an FFI boundary (disallows FBIP move/reuse).
//!   - Bit 63 (`FLAG_DEBUG_INVARIANT`): debug invariant verification flag.

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicU64, Ordering, fence};

/// Bit mask covering the 60-bit `ref_count` field (bits `0..=59`).
pub const RC_MASK: u64 = (1u64 << 60) - 1;
/// Maximum representable stored `ref_count` value (`2^60 - 1`).
pub const RC_MAX: u64 = RC_MASK;

/// Bit shift of the 2-bit `kind` field (bits `60..=61`).
pub const KIND_SHIFT: u32 = 60;
/// Bit mask covering the 2-bit `kind` field.
pub const KIND_MASK: u64 = 0b11u64 << KIND_SHIFT;

/// Bit shift of the 2-bit `flags` field (bits `62..=63`).
pub const FLAGS_SHIFT: u32 = 62;
/// Bit mask covering the 2-bit `flags` field.
pub const FLAGS_MASK: u64 = 0b11u64 << FLAGS_SHIFT;

/// Bit 62: FFI pin bit (`flags.pinned = 1`).
pub const FLAG_PINNED: u64 = 1u64 << 62;
/// Bit 63: debug invariant check bit (`flags.debug_invariant = 1`).
pub const FLAG_DEBUG_INVARIANT: u64 = 1u64 << 63;

/// Two-bit ownership/threading kind encoded in bits `60..=61` of [`ObjHeader`].
#[repr(u8)]
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum HeaderKind {
    /// `00`: Thread-local heap object using plain non-atomic RC operations.
    ThreadLocal = 0b00,
    /// `01`: Thread-shared heap object promoted to atomic RC operations.
    SharedAtomic = 0b01,
    /// `10`: Immortal compile-time constant; RC operations are ignored without writing memory.
    StaticConst = 0b10,
    /// `11`: Reserved for future runtime extensions.
    Reserved = 0b11,
}

impl HeaderKind {
    #[inline]
    pub const fn from_bits(bits: u64) -> Self {
        match (bits & KIND_MASK) >> KIND_SHIFT {
            0b00 => Self::ThreadLocal,
            0b01 => Self::SharedAtomic,
            0b10 => Self::StaticConst,
            _ => Self::Reserved,
        }
    }

    #[inline]
    pub const fn to_bits(self) -> u64 {
        (self as u64) << KIND_SHIFT
    }
}

/// Outcome of a [`ObjHeader::drop_ref`] operation.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum DropAction {
    /// Object remains live (either `ref_count > 0` after decrement or `StaticConst`).
    Alive,
    /// Last owner dropped the object; caller must run child destructors and deallocate memory.
    Free,
}

/// Single 8-byte Perceus object header.
///
/// Uses `UnsafeCell<u64>` internally so `ThreadLocal` paths perform zero-cost plain loads/stores
/// while `SharedAtomic` paths safely view the same 8-byte aligned word as an `AtomicU64`.
#[repr(C, align(8))]
pub struct ObjHeader {
    raw: UnsafeCell<u64>,
}

// Compile-time layout assertions matching RFC-0001 §4.1.
const _: () = {
    assert!(std::mem::size_of::<ObjHeader>() == 8);
    assert!(std::mem::align_of::<ObjHeader>() == 8);
};

impl ObjHeader {
    /// Creates a new thread-local header with `ref_count = 0` (uniquely owned),
    /// `kind = 00`, and `flags = 00` (raw word `0`).
    #[inline]
    pub const fn new_thread_local() -> Self {
        Self {
            raw: UnsafeCell::new(0),
        }
    }

    /// Creates a new shared-atomic header with `ref_count = 0` (uniquely owned),
    /// `kind = 01`, and `flags = 00`.
    #[inline]
    pub const fn new_shared_atomic() -> Self {
        Self {
            raw: UnsafeCell::new(HeaderKind::SharedAtomic.to_bits()),
        }
    }

    /// Creates an immortal static-constant header (`kind = 10`, `ref_count = 0`, `flags = 00`).
    #[inline]
    pub const fn new_static_const() -> Self {
        Self {
            raw: UnsafeCell::new(HeaderKind::StaticConst.to_bits()),
        }
    }

    /// Constructs a header directly from explicit `(ref_count, kind, flags)` fields.
    ///
    /// `ref_count` is masked to 60 bits and `flags` is masked to 2 bits (`0..=3`).
    #[inline]
    pub const fn from_parts(ref_count: u64, kind: HeaderKind, flags_2bit: u8) -> Self {
        let word =
            (ref_count & RC_MASK) | kind.to_bits() | (((flags_2bit as u64) & 0b11) << FLAGS_SHIFT);
        Self {
            raw: UnsafeCell::new(word),
        }
    }

    /// Reads the raw 64-bit header word.
    #[inline]
    pub fn load_raw(&self) -> u64 {
        // SAFETY: `ObjHeader` is 8-byte aligned. Reading via `AtomicU64::load(Relaxed)`
        // has identical codegen to a plain load on x86_64/ARM64 while remaining race-free
        // if the object was promoted to `SharedAtomic`.
        self.as_atomic().load(Ordering::Relaxed)
    }

    #[inline]
    fn as_atomic(&self) -> &AtomicU64 {
        // SAFETY: `ObjHeader` is `#[repr(C, align(8))]` containing a single `UnsafeCell<u64>`,
        // which has identical size, alignment, and representation as `AtomicU64`.
        unsafe { &*(self.raw.get() as *const AtomicU64) }
    }

    /// Returns the stored 60-bit `ref_count` (`0` = uniquely owned).
    #[inline]
    pub fn ref_count(&self) -> u64 {
        self.load_raw() & RC_MASK
    }

    /// Returns the logical owner count (`stored_rc + 1`) for heap objects,
    /// or `None` for immortal `StaticConst` objects.
    #[inline]
    pub fn strong_count(&self) -> Option<u64> {
        let word = self.load_raw();
        if HeaderKind::from_bits(word) == HeaderKind::StaticConst {
            None
        } else {
            Some((word & RC_MASK).saturating_add(1))
        }
    }

    /// Returns the 2-bit [`HeaderKind`].
    #[inline]
    pub fn kind(&self) -> HeaderKind {
        HeaderKind::from_bits(self.load_raw())
    }

    /// Returns the raw 2-bit flags value (`0..=3`).
    #[inline]
    pub fn flags_bits(&self) -> u8 {
        ((self.load_raw() & FLAGS_MASK) >> FLAGS_SHIFT) as u8
    }

    /// Returns `true` if bit 62 (`FLAG_PINNED`) is set.
    #[inline]
    pub fn is_pinned(&self) -> bool {
        (self.load_raw() & FLAG_PINNED) != 0
    }

    /// Returns `true` if bit 63 (`FLAG_DEBUG_INVARIANT`) is set.
    #[inline]
    pub fn has_debug_invariant(&self) -> bool {
        (self.load_raw() & FLAG_DEBUG_INVARIANT) != 0
    }

    /// Returns `true` if this object is uniquely owned (`ref_count == 0`) and mutable
    /// (not `StaticConst`).
    ///
    /// For `SharedAtomic` objects, issues an `Acquire` fence on uniqueness so prior writes
    /// from dropped sibling owners are visible before in-place mutation or reuse.
    #[inline]
    pub fn is_unique(&self) -> bool {
        let word = self.load_raw();
        let kind = HeaderKind::from_bits(word);
        match kind {
            HeaderKind::ThreadLocal => (word & RC_MASK) == 0,
            HeaderKind::SharedAtomic => {
                if (word & RC_MASK) == 0 {
                    // Acquire load on the header word creates a direct Release->Acquire
                    // synchronizes-with edge visible to ThreadSanitizer (TSAN) and hardware.
                    let _ = self.as_atomic().load(Ordering::Acquire);
                    fence(Ordering::Acquire);
                    true
                } else {
                    false
                }
            }
            HeaderKind::StaticConst | HeaderKind::Reserved => false,
        }
    }

    /// Returns `true` if this object is eligible for Perceus FBIP in-place reuse
    /// (uniquely owned, non-static, and NOT pinned across FFI).
    #[inline]
    pub fn is_reusable(&self) -> bool {
        let word = self.load_raw();
        if (word & FLAG_PINNED) != 0 {
            return false;
        }
        match HeaderKind::from_bits(word) {
            HeaderKind::ThreadLocal => (word & RC_MASK) == 0,
            HeaderKind::SharedAtomic => {
                if (word & RC_MASK) == 0 {
                    // Acquire load on the header word creates a direct Release->Acquire
                    // synchronizes-with edge visible to ThreadSanitizer (TSAN) and hardware.
                    let _ = self.as_atomic().load(Ordering::Acquire);
                    fence(Ordering::Acquire);
                    true
                } else {
                    false
                }
            }
            HeaderKind::StaticConst | HeaderKind::Reserved => false,
        }
    }

    /// Increments the reference count (`Perceus dup`).
    ///
    /// - `ThreadLocal` (`00`): plain non-atomic integer add (no `LOCK` instruction).
    /// - `SharedAtomic` (`01`): atomic `fetch_add(1, Relaxed)`.
    /// - `StaticConst` (`10`): complete no-op (never writes memory; safe for `.rodata`).
    #[inline]
    pub fn dup(&self) {
        let word = self.load_raw();
        match HeaderKind::from_bits(word) {
            HeaderKind::ThreadLocal => {
                let rc = word & RC_MASK;
                if rc == RC_MAX {
                    // Saturate to immortal StaticConst on 2^60 overflow rather than wrapping into `kind`.
                    let immortal = (word & !KIND_MASK) | HeaderKind::StaticConst.to_bits();
                    // SAFETY: Thread-local object is accessed exclusively on its owning thread.
                    unsafe {
                        *self.raw.get() = immortal;
                    }
                } else {
                    // SAFETY: Thread-local object is accessed exclusively on its owning thread.
                    unsafe {
                        *self.raw.get() = word + 1;
                    }
                }
            }
            HeaderKind::SharedAtomic => {
                let atomic = self.as_atomic();
                let mut cur = word;
                loop {
                    if HeaderKind::from_bits(cur) == HeaderKind::StaticConst {
                        return;
                    }
                    let next = if (cur & RC_MASK) == RC_MAX {
                        (cur & !KIND_MASK) | HeaderKind::StaticConst.to_bits()
                    } else {
                        cur + 1
                    };
                    match atomic.compare_exchange_weak(
                        cur,
                        next,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => return,
                        Err(actual) => cur = actual,
                    }
                }
            }
            HeaderKind::StaticConst | HeaderKind::Reserved => {}
        }
    }

    /// Decrements the reference count (`Perceus drop`).
    ///
    /// - `ThreadLocal` (`00`): plain non-atomic check/sub; returns [`DropAction::Free`] when `rc == 0`.
    /// - `SharedAtomic` (`01`): atomic Release decrement (without ever underflowing `kind`/`flags`),
    ///   plus Acquire fence when transitioning to [`DropAction::Free`].
    /// - `StaticConst` (`10`): complete no-op; always returns [`DropAction::Alive`].
    #[inline]
    pub fn drop_ref(&self) -> DropAction {
        let word = self.load_raw();
        match HeaderKind::from_bits(word) {
            HeaderKind::ThreadLocal => {
                if (word & RC_MASK) == 0 {
                    DropAction::Free
                } else {
                    // SAFETY: Thread-local object is accessed exclusively on its owning thread.
                    unsafe {
                        *self.raw.get() = word - 1;
                    }
                    DropAction::Alive
                }
            }
            HeaderKind::SharedAtomic => {
                let atomic = self.as_atomic();
                let mut cur = word;
                loop {
                    if HeaderKind::from_bits(cur) == HeaderKind::StaticConst {
                        return DropAction::Alive;
                    }
                    if (cur & RC_MASK) == 0 {
                        let _ = atomic.load(Ordering::Acquire);
                        fence(Ordering::Acquire);
                        return DropAction::Free;
                    }
                    let next = cur - 1;
                    match atomic.compare_exchange_weak(
                        cur,
                        next,
                        Ordering::Release,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => return DropAction::Alive,
                        Err(actual) => cur = actual,
                    }
                }
            }
            HeaderKind::StaticConst | HeaderKind::Reserved => DropAction::Alive,
        }
    }

    /// Promotes a `ThreadLocal` (`00`) object to `SharedAtomic` (`01`) when crossing a thread boundary.
    ///
    /// Preserves `ref_count` and `flags`. Returns `true` if this call transitioned the header
    /// from `ThreadLocal` (`00`) to `SharedAtomic` (`01`), or `false` if it was already
    /// `SharedAtomic` or `StaticConst` (enabling O(1) short-circuiting during tree promotion).
    #[inline]
    pub fn promote_to_atomic(&self) -> bool {
        let atomic = self.as_atomic();
        let mut cur = atomic.load(Ordering::Relaxed);
        loop {
            if HeaderKind::from_bits(cur) != HeaderKind::ThreadLocal {
                return false;
            }
            let promoted = (cur & !KIND_MASK) | HeaderKind::SharedAtomic.to_bits();
            match atomic.compare_exchange_weak(cur, promoted, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Sets bit 62 (`FLAG_PINNED`) to prevent memory movement or FBIP reuse across FFI calls.
    /// No-op for `StaticConst` (static constants are already immobile in memory).
    #[inline]
    pub fn set_pinned(&self, pinned: bool) {
        let word = self.load_raw();
        match HeaderKind::from_bits(word) {
            HeaderKind::ThreadLocal => {
                let next = if pinned {
                    word | FLAG_PINNED
                } else {
                    word & !FLAG_PINNED
                };
                // SAFETY: Thread-local access on owning thread.
                unsafe {
                    *self.raw.get() = next;
                }
            }
            HeaderKind::SharedAtomic => {
                if pinned {
                    self.as_atomic().fetch_or(FLAG_PINNED, Ordering::AcqRel);
                } else {
                    self.as_atomic().fetch_and(!FLAG_PINNED, Ordering::AcqRel);
                }
            }
            HeaderKind::StaticConst | HeaderKind::Reserved => {}
        }
    }

    /// Sets bit 63 (`FLAG_DEBUG_INVARIANT`). No-op for `StaticConst`.
    #[inline]
    pub fn set_debug_invariant(&self, enabled: bool) {
        let word = self.load_raw();
        match HeaderKind::from_bits(word) {
            HeaderKind::ThreadLocal => {
                let next = if enabled {
                    word | FLAG_DEBUG_INVARIANT
                } else {
                    word & !FLAG_DEBUG_INVARIANT
                };
                // SAFETY: Thread-local access on owning thread.
                unsafe {
                    *self.raw.get() = next;
                }
            }
            HeaderKind::SharedAtomic => {
                if enabled {
                    self.as_atomic()
                        .fetch_or(FLAG_DEBUG_INVARIANT, Ordering::AcqRel);
                } else {
                    self.as_atomic()
                        .fetch_and(!FLAG_DEBUG_INVARIANT, Ordering::AcqRel);
                }
            }
            HeaderKind::StaticConst | HeaderKind::Reserved => {}
        }
    }

    /// Resets a uniquely-owned, non-pinned header for Perceus FBIP in-place reuse.
    #[inline]
    pub fn reset_for_reuse(&self) {
        // Store atomically (Relaxed) so ThreadSanitizer never flags a mixed atomic/non-atomic
        // write when a previously `SharedAtomic` object becomes uniquely owned and is reused.
        self.as_atomic().store(0, Ordering::Relaxed);
    }
}

// SAFETY: `StaticConst` headers are never mutated, and `SharedAtomic` headers synchronize via
// `AtomicU64`. Sharing a `ThreadLocal` header across threads requires calling `promote_to_atomic`
// first (enforced by Avocet's `task.scope` spawn boundary).
unsafe impl Sync for ObjHeader {}
