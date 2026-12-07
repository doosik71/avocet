//! Avocet minimal runtime (`avocet-rt`):
//!
//! - RFC-0001 §4.1 8-byte 64-bit Perceus object header (`ref_count` 60b, `kind` 2b, `flags` 2b)
//! - Thread-local non-atomic RC (`kind = 00`), promoted atomic RC (`kind = 01`), and immortal
//!   static constants (`kind = 10`)
//! - Heap allocator with `header_ptr == payload_ptr - 8` invariant and Perceus FBIP
//!   (`drop_reuse` + `alloc_at`) primitives
//! - FFI pinning bit (`flags.pinned`) and thread-local allocation telemetry

// `avocet-rt` is the low-level heap allocator, RC header, and C-ABI runtime crate.
#![allow(unsafe_code)]

pub mod alloc;
pub mod deferred;
pub mod header;

pub use alloc::{
    AllocStats, DropFn, StaticBox, alloc_at_typed, alloc_stats, alloc_typed, avocet_alloc,
    avocet_alloc_at, avocet_drop, avocet_drop_reuse, avocet_drop_with_dtor, avocet_dup,
    avocet_free, avocet_header_raw, avocet_is_pinned, avocet_is_unique, avocet_pin,
    avocet_promote_atomic, avocet_unpin, drop_reuse_typed, drop_typed, dup_typed, header_ptr_const,
    header_ptr_mut, object_layout, reset_alloc_stats,
};
pub use deferred::{
    ChildScanFn, DeferredDropStats, avocet_deferred_pending, avocet_drain_deferred,
    avocet_drain_deferred_all, avocet_drop_deferred, avocet_drop_deferred_budget,
    avocet_enqueue_deferred_child, deferred_drop_stats, reset_deferred_drop_stats,
};
pub use header::{
    DropAction, FLAG_DEBUG_INVARIANT, FLAG_PINNED, FLAGS_MASK, FLAGS_SHIFT, HeaderKind, KIND_MASK,
    KIND_SHIFT, ObjHeader, RC_MASK, RC_MAX,
};
