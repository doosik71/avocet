//! Standalone AOT executable runtime entry points for `avocet-rt` (Week 23).
//!
//! Linked statically into native binaries produced by `avocet build` / `avocet run`
//! (Cranelift `cranelift-object` `.o`/`.obj` + `avocet-rt`).

use std::cell::Cell;
use std::hint::black_box;
use std::process;

use crate::alloc::{
    avocet_alloc, avocet_alloc_at, avocet_drop, avocet_drop_reuse, avocet_dup, avocet_free,
    avocet_pin, avocet_promote_atomic, avocet_unpin,
};
use crate::arena::{
    avocet_arena_clear, avocet_arena_contains, avocet_arena_drop, avocet_arena_get,
    avocet_arena_insert, avocet_arena_len, avocet_arena_new, avocet_arena_remove, avocet_arena_set,
};
use crate::collections::{
    avocet_c_strlen, avocet_list_drop, avocet_list_drop_boxed, avocet_list_drop_lists,
    avocet_list_drop_str, avocet_list_dup_elems, avocet_list_get, avocet_list_len, avocet_list_new,
    avocet_list_push, avocet_list_replace, avocet_list_set, avocet_par_alloc_list,
    avocet_str_as_c_str, avocet_str_bytes, avocet_str_concat, avocet_str_contains, avocet_str_drop,
    avocet_str_eq, avocet_str_from_bool, avocet_str_from_c, avocet_str_from_f64,
    avocet_str_from_i64, avocet_str_len, avocet_str_new, avocet_str_starts_with,
    avocet_tagged_alloc, avocet_tagged_drop, avocet_tagged_field, avocet_tagged_new1,
    avocet_tagged_tag,
};
use crate::deferred::{
    avocet_deferred_pending, avocet_drain_deferred, avocet_drain_deferred_all,
    avocet_drop_deferred, avocet_drop_deferred_budget, avocet_enqueue_deferred_child,
};
use crate::pin::{
    avocet_pin_enter, avocet_pin_exit, avocet_pin_guard_acquire, avocet_pin_guard_release,
};
use crate::promote::{
    avocet_promote_enqueue_child, avocet_promote_list, avocet_promote_list_shallow,
    avocet_promote_str, avocet_promote_tagged, avocet_promote_tree,
};
use crate::python::{
    avocet_py_arg, avocet_py_as_buffer, avocet_py_as_writable_buffer, avocet_py_available,
    avocet_py_call, avocet_py_convert, avocet_py_dlpack_to_list, avocet_py_err_message,
    avocet_py_err_type, avocet_py_free_threaded, avocet_py_from_dlpack, avocet_py_getattr,
    avocet_py_len, avocet_py_to_dlpack, avocet_py_version,
};
use crate::simd::{
    avocet_par_dot_f64, avocet_par_map_affine_f64, avocet_par_reduce_sum_f32,
    avocet_par_reduce_sum_f64, avocet_par_reduce_sum_i64, avocet_par_scale_add_f32,
    avocet_par_scale_add_f64, avocet_par_zip_binop_f64, avocet_rt_target_arch,
};
use crate::task::{
    avocet_task_is_cancelled, avocet_task_scope_cancel, avocet_task_scope_enter,
    avocet_task_scope_exit, avocet_task_sleep_ms,
};

thread_local! {
    static LAST_CALL_SITE: Cell<i64> = const { Cell::new(0) };
}

/// Records the active call-site ID before a function call in AOT binaries.
#[unsafe(no_mangle)]
pub extern "C" fn avocet_aot_set_call_site(call_site: i64) {
    LAST_CALL_SITE.with(|c| c.set(call_site));
}

/// A source-level check identified in the high bits of an AOT trap operand.
#[repr(u32)]
pub enum AotTrapKind {
    Invariant = 3014,
    DivisionByZero = 3020,
    IntegerOverflow = 3021,
}

impl AotTrapKind {
    pub const fn with_id(self, id: u32) -> i64 {
        ((self as i64) << 32) | id as i64
    }
}

/// Reports a failed runtime check and terminates the AOT process.
#[unsafe(no_mangle)]
pub extern "C" fn avocet_aot_trap(trap: i64) {
    let cs = LAST_CALL_SITE.with(Cell::get);
    let trap_id = trap as u32;
    let cause = match (trap >> 32) as u32 {
        code if code == AotTrapKind::Invariant as u32 => "E3014: struct invariant failed",
        code if code == AotTrapKind::DivisionByZero as u32 => "E3020: integer division by zero",
        code if code == AotTrapKind::IntegerOverflow as u32 => "E3021: integer overflow",
        _ => "contract or assertion failed",
    };
    eprintln!("avocet runtime error: {cause} (trap_id={trap_id}, call_site={cs})");
    process::exit(101);
}

/// Returns `0` in AOT binaries (`avocet_aot_trap` terminates immediately on trap).
#[unsafe(no_mangle)]
pub extern "C" fn avocet_aot_has_trap() -> i64 {
    0
}

/// Prints a Perceus heap string (`*const u8`) followed by a newline to stdout.
///
/// # Safety
/// `s` must be null or a valid Avocet string pointer returned by [`avocet_str_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_aot_print_str(s: *const u8) {
    let bytes = unsafe { avocet_str_bytes(s) };
    match std::str::from_utf8(bytes) {
        Ok(text) => println!("{text}"),
        Err(_) => println!("{}", String::from_utf8_lossy(bytes)),
    }
}

/// Prints a signed 64-bit integer followed by a newline to stdout.
#[unsafe(no_mangle)]
pub extern "C" fn avocet_aot_print_i64(val: i64) {
    println!("{val}");
}

/// Prints a 64-bit floating-point number followed by a newline to stdout.
#[unsafe(no_mangle)]
pub extern "C" fn avocet_aot_print_f64(val: f64) {
    println!("{val}");
}

/// Prints a boolean (`0` = false, non-zero = true) followed by a newline to stdout.
#[unsafe(no_mangle)]
pub extern "C" fn avocet_aot_print_bool(val: i64) {
    println!("{}", val != 0);
}

/// Initializes the HAL with the four read-only sections of an Avocet fat binary.
///
/// # Safety
/// Each nonempty range must be mapped and immutable for the lifetime of the process.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_aot_hal_init(
    manifest: *const u8,
    manifest_len: usize,
    ptx: *const u8,
    ptx_len: usize,
    spirv: *const u8,
    spirv_len: usize,
    msl: *const u8,
    msl_len: usize,
) {
    let sections = [
        (manifest, manifest_len),
        (ptx, ptx_len),
        (spirv, spirv_len),
        (msl, msl_len),
    ];
    avocet_hal::initialize(sections.map(|(ptr, len)| {
        if len == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(ptr, len) }
        }
    }));
}

/// Tries a compiled element-wise GPU kernel and returns a materialized Avocet list.
/// A null result asks the generated caller to execute its CPU fallback.
///
/// # Safety
/// Inputs must be live Avocet lists (or null for an absent second input). The
/// capture array must contain the boxed scalars recorded for the kernel ID.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_aot_gpu_dispatch(
    id: usize,
    a: *const u8,
    b: *const u8,
    captures: *const u64,
) -> *mut u8 {
    use crate::collections::{AvocetList, list_elems_raw, list_trace_id};
    use avocet_hal::{HalBuffer, HalError};
    use std::ptr::null_mut;

    let mut trace = avocet_hal::trace_dispatch(id);
    if let Some(trace) = &mut trace {
        trace.inputs(unsafe { [list_trace_id(a), list_trace_id(b)] });
    }
    let outcome = (|| {
        let layout = avocet_hal::kernel_layout(id).ok_or(HalError::InvalidKernel)?;
        let a_values = unsafe { list_elems_raw(a) };
        let b_values = if layout.inputs.len() == 2 {
            Some(unsafe { list_elems_raw(b) })
        } else {
            None
        };
        let n = b_values.map_or(a_values.len(), |b| a_values.len().min(b.len()));
        let captures = if layout.captures.is_empty() {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(captures, layout.captures.len()) }
        };
        let reuse = n != 0 && unsafe { crate::avocet_is_unique(a) && !crate::avocet_is_pinned(a) };
        let output =
            avocet_hal::dispatch_traced(id, n, captures, reuse, trace.as_mut(), |layout| {
                [Some(a_values), b_values]
                    .into_iter()
                    .flatten()
                    .zip(&layout.inputs)
                    .map(|(values, ty)| {
                        let width = ty.bytes();
                        let mut packed = Vec::with_capacity(n * width);
                        for value in &values[..n] {
                            packed.extend_from_slice(&value.to_le_bytes()[..width]);
                        }
                        HalBuffer::from_host(packed)
                    })
                    .collect()
            })?;
        Ok::<_, HalError>(output.map(|output| {
            let list = avocet_par_alloc_list(n);
            let data = unsafe { (*list.cast::<AvocetList>()).data };
            for (index, element) in output.chunks_exact(layout.output.bytes()).enumerate() {
                let mut boxed = [0; 8];
                boxed[..element.len()].copy_from_slice(element);
                unsafe { data.add(index).write(i64::from_le_bytes(boxed)) };
            }
            list
        }))
    })();
    if let Some(trace) = trace {
        let output = outcome.as_ref().ok().and_then(|list| *list);
        trace.finish(
            output.is_some(),
            output.map(|list| unsafe { list_trace_id(list) }),
            outcome.as_ref().err(),
            outcome.is_err() && avocet_hal::strict_gpu(),
        );
    }
    match outcome {
        Ok(Some(list)) => list,
        Err(err) if avocet_hal::strict_gpu() => {
            eprintln!("avocet GPU error: {err}");
            process::exit(102);
        }
        _ => null_mut(),
    }
}

/// Retains every C-ABI runtime symbol in the link unit so object files linked alongside
/// `avocet-rt` (`rlib` or `staticlib`) resolve all `avocet_*` references reliably.
#[inline(never)]
pub fn force_link() {
    let syms: [*const u8; 40] = [
        avocet_alloc as *const u8,
        avocet_free as *const u8,
        avocet_dup as *const u8,
        avocet_drop as *const u8,
        avocet_drop_reuse as *const u8,
        avocet_alloc_at as *const u8,
        avocet_promote_atomic as *const u8,
        avocet_pin as *const u8,
        avocet_unpin as *const u8,
        avocet_str_new as *const u8,
        avocet_str_len as *const u8,
        avocet_str_eq as *const u8,
        avocet_str_concat as *const u8,
        avocet_str_from_i64 as *const u8,
        avocet_str_from_f64 as *const u8,
        avocet_str_from_bool as *const u8,
        avocet_str_contains as *const u8,
        avocet_str_starts_with as *const u8,
        avocet_str_drop as *const u8,
        avocet_list_new as *const u8,
        avocet_list_push as *const u8,
        avocet_list_len as *const u8,
        avocet_list_get as *const u8,
        avocet_list_set as *const u8,
        avocet_list_drop as *const u8,
        avocet_list_drop_str as *const u8,
        avocet_list_drop_lists as *const u8,
        avocet_list_drop_boxed as *const u8,
        avocet_list_dup_elems as *const u8,
        avocet_list_replace as *const u8,
        avocet_tagged_alloc as *const u8,
        avocet_tagged_new1 as *const u8,
        avocet_tagged_tag as *const u8,
        avocet_tagged_field as *const u8,
        avocet_tagged_drop as *const u8,
        avocet_deferred_pending as *const u8,
        avocet_drain_deferred as *const u8,
        avocet_drain_deferred_all as *const u8,
        avocet_drop_deferred as *const u8,
        avocet_enqueue_deferred_child as *const u8,
    ];
    let aot_syms: [*const u8; 28] = [
        avocet_aot_set_call_site as *const u8,
        avocet_aot_trap as *const u8,
        avocet_aot_has_trap as *const u8,
        avocet_aot_print_str as *const u8,
        avocet_aot_print_i64 as *const u8,
        avocet_aot_print_f64 as *const u8,
        avocet_aot_print_bool as *const u8,
        avocet_drop_deferred_budget as *const u8,
        avocet_task_scope_enter as *const u8,
        avocet_task_scope_cancel as *const u8,
        avocet_task_is_cancelled as *const u8,
        avocet_task_sleep_ms as *const u8,
        avocet_task_scope_exit as *const u8,
        avocet_promote_enqueue_child as *const u8,
        avocet_promote_tree as *const u8,
        avocet_promote_str as *const u8,
        avocet_promote_list_shallow as *const u8,
        avocet_promote_list as *const u8,
        avocet_promote_tagged as *const u8,
        avocet_arena_new as *const u8,
        avocet_arena_insert as *const u8,
        avocet_arena_contains as *const u8,
        avocet_arena_get as *const u8,
        avocet_arena_set as *const u8,
        avocet_arena_remove as *const u8,
        avocet_arena_len as *const u8,
        avocet_arena_clear as *const u8,
        avocet_arena_drop as *const u8,
    ];
    let simd_syms: [*const u8; 10] = [
        avocet_par_alloc_list as *const u8,
        avocet_par_scale_add_f64 as *const u8,
        avocet_par_scale_add_f32 as *const u8,
        avocet_par_map_affine_f64 as *const u8,
        avocet_par_zip_binop_f64 as *const u8,
        avocet_par_reduce_sum_f64 as *const u8,
        avocet_par_reduce_sum_f32 as *const u8,
        avocet_par_reduce_sum_i64 as *const u8,
        avocet_par_dot_f64 as *const u8,
        avocet_rt_target_arch as *const u8,
    ];
    // RFC-0004 C FFI support (Week 42): C-string views and scope / guard pinning.
    let ffi_syms: [*const u8; 7] = [
        avocet_str_as_c_str as *const u8,
        avocet_str_from_c as *const u8,
        avocet_c_strlen as *const u8,
        avocet_pin_enter as *const u8,
        avocet_pin_exit as *const u8,
        avocet_pin_guard_acquire as *const u8,
        avocet_pin_guard_release as *const u8,
    ];
    // RFC-0004 §3 Python FFI (Week 43): CPython is loaded at run time, never linked.
    let py_syms = [
        avocet_py_arg as *const u8,
        avocet_py_call as *const u8,
        avocet_py_getattr as *const u8,
        avocet_py_convert as *const u8,
        avocet_py_len as *const u8,
        avocet_py_as_buffer as *const u8,
        avocet_py_as_writable_buffer as *const u8,
        avocet_py_to_dlpack as *const u8,
        avocet_py_from_dlpack as *const u8,
        avocet_py_dlpack_to_list as *const u8,
        avocet_py_available as *const u8,
        avocet_py_free_threaded as *const u8,
        avocet_py_version as *const u8,
        avocet_py_err_message as *const u8,
        avocet_py_err_type as *const u8,
    ];
    // `std.core` / `std.collections` (Week 49): one table shared with the code generators.
    let core_syms: Vec<*const u8> = crate::core::CORE_FNS.iter().map(|f| f.addr).collect();
    black_box((syms, aot_syms, simd_syms, ffi_syms, py_syms, core_syms));
}
