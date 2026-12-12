//! Avocet minimal runtime (`avocet-rt`):
//!
//! - RFC-0001 §4.1 8-byte 64-bit Perceus object header (`ref_count` 60b, `kind` 2b, `flags` 2b)
//! - Thread-local non-atomic RC (`kind = 00`), promoted atomic RC (`kind = 01`), and immortal
//!   static constants (`kind = 10`)
//! - Heap allocator with `header_ptr == payload_ptr - 8` invariant and Perceus FBIP
//!   (`drop_reuse` + `alloc_at`) primitives
//! - FFI pinning bit (`flags.pinned`) and thread-local allocation telemetry
//! - RFC-0004 pinning runtime: nested scope pins, parked frees / CoW of pinned buffers, and
//!   `ffi.PinGuard` acquire/release (Week 41)

// `avocet-rt` is the low-level heap allocator, RC header, and C-ABI runtime crate.
#![allow(unsafe_code)]

pub mod alloc;
pub mod aot;
pub mod arena;
pub mod collections;
pub mod core;
#[cfg(not(target_family = "wasm"))]
mod db;
pub mod deferred;
pub mod header;
pub mod json;
#[cfg(not(target_family = "wasm"))]
pub mod net;
pub mod pin;
pub mod promote;
pub mod python;
pub mod simd;
pub mod sys;
pub mod task;
#[cfg(not(target_family = "wasm"))]
mod tensor;

pub use self::core::{CORE_FNS, CoreAbi, CoreFnDesc, core_fn_index};
pub use alloc::{
    AllocStats, AuditReport, AuditScope, DropFn, JitAllocScope, StaticBox, alloc_at_typed,
    alloc_stats, alloc_typed, avocet_alloc, avocet_alloc_at, avocet_cow_record, avocet_drop,
    avocet_drop_reuse, avocet_drop_with_dtor, avocet_dup, avocet_free, avocet_header_raw,
    avocet_is_pinned, avocet_is_unique, avocet_pin, avocet_promote_atomic, avocet_unpin,
    drop_reuse_typed, drop_typed, dup_typed, header_ptr_const, header_ptr_mut, object_layout,
    reset_alloc_stats,
};
pub use aot::{
    avocet_aot_has_trap, avocet_aot_print_bool, avocet_aot_print_f64, avocet_aot_print_i64,
    avocet_aot_print_str, avocet_aot_set_call_site, avocet_aot_trap, force_link,
};
pub use arena::{
    Id, Pool, avocet_arena_clear, avocet_arena_clone, avocet_arena_contains, avocet_arena_drop,
    avocet_arena_get, avocet_arena_insert, avocet_arena_len, avocet_arena_new, avocet_arena_remove,
    avocet_arena_set, avocet_cow_pool,
};
pub use collections::{
    avocet_c_strlen, avocet_cow_list, avocet_list_copy, avocet_list_drop, avocet_list_drop_boxed,
    avocet_list_drop_lists, avocet_list_drop_str, avocet_list_dup_elems, avocet_list_get,
    avocet_list_len, avocet_list_new, avocet_list_push, avocet_list_replace, avocet_list_set,
    avocet_par_alloc_list, avocet_str_as_c_str, avocet_str_bytes, avocet_str_concat,
    avocet_str_contains, avocet_str_drop, avocet_str_eq, avocet_str_from_bool, avocet_str_from_c,
    avocet_str_from_f64, avocet_str_from_i64, avocet_str_len, avocet_str_new,
    avocet_str_starts_with, avocet_tagged_alloc, avocet_tagged_drop, avocet_tagged_field,
    avocet_tagged_new1, avocet_tagged_tag,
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
pub use pin::{
    PinGuard, PinStats, avocet_pin_depth, avocet_pin_enter, avocet_pin_exit,
    avocet_pin_guard_acquire, avocet_pin_guard_release, pin_stats, reset_pin_stats,
};
pub use promote::{
    PromoteScanFn, PromoteStats, avocet_promote_enqueue_child, avocet_promote_list,
    avocet_promote_list_shallow, avocet_promote_str, avocet_promote_tagged, avocet_promote_tree,
    promote_stats, reset_promote_stats,
};
pub use python::{
    PY_KIND_BOOL, PY_KIND_F32, PY_KIND_F64, PY_KIND_I8, PY_KIND_I16, PY_KIND_I32, PY_KIND_I64,
    PY_KIND_LIST, PY_KIND_OBJECT, PY_KIND_STR, PY_KIND_STRINGIFY, PY_KIND_U8, PY_KIND_U16,
    PY_KIND_U32, PY_KIND_U64, PY_KIND_UNIT, PyBufferStats, PyErrorData, avocet_py_arg,
    avocet_py_as_buffer, avocet_py_as_writable_buffer, avocet_py_available, avocet_py_call,
    avocet_py_convert, avocet_py_dlpack_to_list, avocet_py_err_message, avocet_py_err_type,
    avocet_py_free_threaded, avocet_py_from_dlpack, avocet_py_getattr, avocet_py_len,
    avocet_py_to_dlpack, avocet_py_version, py_buffer_stats,
};
pub use simd::{
    avocet_par_dot_f64, avocet_par_map_affine_f64, avocet_par_reduce_sum_f32,
    avocet_par_reduce_sum_f64, avocet_par_reduce_sum_i64, avocet_par_scale_add_f32,
    avocet_par_scale_add_f64, avocet_par_zip_binop_f64, avocet_rt_arch_name, avocet_rt_target_arch,
};
pub use task::{
    CancelToken, Coroutine, Poll, ScopedHandle, TaskContext, TaskError, TaskPoll, TaskScope,
    avocet_task_await, avocet_task_is_cancelled, avocet_task_join, avocet_task_scope_cancel,
    avocet_task_scope_enter, avocet_task_scope_exit, avocet_task_sleep_ms, avocet_task_spawn,
    block_on, task_scope, task_scope_with_token, task_timeout,
};
mod values;
pub use values::ValueKind;
