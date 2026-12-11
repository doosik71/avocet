//! Hardware-Accelerated SIMD Kernels for `std.par` (`map`, `zip_map`, `reduce`)
//! (Week 37, RFC-0003 §4.1 & §5).
//!
//! Dispatches dynamically to the widest SIMD instruction set available on the host CPU:
//! - **x86-64 AVX2 + FMA**: 256-bit `vfmadd213pd` / `vfmadd213ps` (4-wide `f64`, 8-wide `f32`),
//!   2×/4× unrolled to saturate memory bandwidth and hide FMA latency.
//! - **ARM64 NEON / ASIMD**: 128-bit `vfmaq_f64` / `vfmaq_f32` (2-wide `f64`, 4-wide `f32`).
//! - **Portable fallback**: unrolled auto-vectorized scalar loops with `mul_add`.
//!
//! Element-wise kernels (`scale_add`, `map_affine`) run their non-contracting variants: a
//! multiply and an add, each rounded, so results match the scalar code and the GPU kernels bit
//! for bit (spec: GPU parallelism). The `FUSED = true` paths of these kernels are not used by
//! default; reductions are vectorized adds whose summation order differs from a sequential loop.
//!
//! Every output list is allocated in one shot (`avocet_par_alloc_list`) with `len == cap`,
//! avoiding per-element bounds checks, capacity checks, and redundant zero-initialization.

use crate::collections::{AvocetList, avocet_par_alloc_list};

/// Returns a stable architecture code for the compiled `avocet-rt` binary:
/// `0 = x86_64`, `1 = aarch64`, `2 = riscv64`, `3 = wasm32`, `99 = other`.
#[unsafe(no_mangle)]
pub extern "C" fn avocet_rt_target_arch() -> i64 {
    #[cfg(target_arch = "x86_64")]
    {
        0
    }
    #[cfg(target_arch = "aarch64")]
    {
        1
    }
    #[cfg(target_arch = "riscv64")]
    {
        2
    }
    #[cfg(target_arch = "wasm32")]
    {
        3
    }
    #[cfg(not(any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "riscv64",
        target_arch = "wasm32"
    )))]
    {
        99
    }
}

/// Returns the canonical target architecture string for this `avocet-rt` build.
pub const fn avocet_rt_arch_name() -> &'static str {
    #[cfg(target_arch = "x86_64")]
    {
        "x86_64"
    }
    #[cfg(target_arch = "aarch64")]
    {
        "aarch64"
    }
    #[cfg(target_arch = "riscv64")]
    {
        "riscv64"
    }
    #[cfg(target_arch = "wasm32")]
    {
        "wasm32"
    }
    #[cfg(not(any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "riscv64",
        target_arch = "wasm32"
    )))]
    {
        "unknown"
    }
}

#[inline]
unsafe fn list_parts_f64(list: *const u8) -> (*const f64, usize) {
    if list.is_null() {
        return (std::ptr::null(), 0);
    }
    let l = unsafe { &*(list as *const AvocetList) };
    (l.data as *const f64, l.len)
}

#[inline]
unsafe fn list_parts_u64(list: *const u8) -> (*const u64, usize) {
    if list.is_null() {
        return (std::ptr::null(), 0);
    }
    let l = unsafe { &*(list as *const AvocetList) };
    (l.data as *const u64, l.len)
}

#[inline]
unsafe fn list_parts_i64(list: *const u8) -> (*const i64, usize) {
    if list.is_null() {
        return (std::ptr::null(), 0);
    }
    let l = unsafe { &*(list as *const AvocetList) };
    (l.data as *const i64, l.len)
}

// ============================================================================
// 1. `scale_add` (SAXPY / DAXPY): `std.par.zip_map(a, b, |x, y| alpha * x + y)`
// ============================================================================

/// Vectorized DAXPY (`out[i] = alpha * a[i] + b[i]` on `[f64]`).
///
/// Multiply and add round separately (no FMA contraction), so results are bit-identical to the
/// scalar code, the `--fat` CPU fallback and the GPU kernels (spec: GPU parallelism).
///
/// # Safety
/// `a` and `b` must be null or valid Avocet list pointers holding `f64` elements.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_par_scale_add_f64(
    a: *const u8,
    b: *const u8,
    alpha: f64,
) -> *mut u8 {
    unsafe { scale_add_f64::<false>(a, b, alpha) }
}

/// Non-contracting SIMD fallback for an outlined GPU kernel.
///
/// # Safety
/// The arguments follow the corresponding SIMD runtime function ABI.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_aot_par_scale_add_f64(
    a: *const u8,
    b: *const u8,
    alpha: f64,
) -> *mut u8 {
    unsafe { scale_add_f64::<false>(a, b, alpha) }
}

unsafe fn scale_add_f64<const FUSED: bool>(a: *const u8, b: *const u8, alpha: f64) -> *mut u8 {
    let (ap, alen) = unsafe { list_parts_f64(a) };
    let (bp, blen) = unsafe { list_parts_f64(b) };
    let n = alen.min(blen);
    let out_list = avocet_par_alloc_list(n);
    if n == 0 {
        return out_list;
    }
    let out_ptr = unsafe { (*(out_list as *const AvocetList)).data as *mut f64 };

    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma")
        {
            unsafe { scale_add_f64_avx2_fma::<FUSED>(ap, bp, out_ptr, n, alpha) };
            return out_list;
        }
    }

    #[cfg(target_arch = "aarch64")]
    {
        unsafe { scale_add_f64_neon::<FUSED>(ap, bp, out_ptr, n, alpha) };
        return out_list;
    }

    #[allow(unreachable_code)]
    {
        unsafe { scale_add_f64_scalar::<FUSED>(ap, bp, out_ptr, n, alpha) };
        out_list
    }
}

/// Vectorized SAXPY (`out[i] = alpha * a[i] + b[i]` on `[f32]` stored in 64-bit list slots).
///
/// Like [`avocet_par_scale_add_f64`], multiply and add round separately (no FMA contraction).
///
/// # Safety
/// `a` and `b` must be null or valid Avocet list pointers holding `f32` elements.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_par_scale_add_f32(
    a: *const u8,
    b: *const u8,
    alpha: f32,
) -> *mut u8 {
    unsafe { scale_add_f32::<false>(a, b, alpha) }
}

/// Non-contracting SIMD fallback for an outlined GPU kernel.
///
/// # Safety
/// The arguments follow the corresponding SIMD runtime function ABI.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_aot_par_scale_add_f32(
    a: *const u8,
    b: *const u8,
    alpha: f32,
) -> *mut u8 {
    unsafe { scale_add_f32::<false>(a, b, alpha) }
}

unsafe fn scale_add_f32<const FUSED: bool>(a: *const u8, b: *const u8, alpha: f32) -> *mut u8 {
    let (ap, alen) = unsafe { list_parts_u64(a) };
    let (bp, blen) = unsafe { list_parts_u64(b) };
    let n = alen.min(blen);
    let out_list = avocet_par_alloc_list(n);
    if n == 0 {
        return out_list;
    }
    let out_ptr = unsafe { (*(out_list as *const AvocetList)).data as *mut u64 };

    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma")
        {
            unsafe { scale_add_f32_avx2_fma::<FUSED>(ap, bp, out_ptr, n, alpha) };
            return out_list;
        }
    }

    unsafe { scale_add_f32_scalar::<FUSED>(ap, bp, out_ptr, n, alpha) };
    out_list
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn scale_add_f64_avx2_fma<const FUSED: bool>(
    a: *const f64,
    b: *const f64,
    out: *mut f64,
    n: usize,
    alpha: f64,
) {
    use std::arch::x86_64::{
        _mm256_add_pd, _mm256_fmadd_pd, _mm256_loadu_pd, _mm256_mul_pd, _mm256_set1_pd,
        _mm256_storeu_pd,
    };
    let valpha = _mm256_set1_pd(alpha);
    let mut i = 0usize;
    while i + 16 <= n {
        let a0 = unsafe { _mm256_loadu_pd(a.add(i)) };
        let b0 = unsafe { _mm256_loadu_pd(b.add(i)) };
        let a1 = unsafe { _mm256_loadu_pd(a.add(i + 4)) };
        let b1 = unsafe { _mm256_loadu_pd(b.add(i + 4)) };
        let a2 = unsafe { _mm256_loadu_pd(a.add(i + 8)) };
        let b2 = unsafe { _mm256_loadu_pd(b.add(i + 8)) };
        let a3 = unsafe { _mm256_loadu_pd(a.add(i + 12)) };
        let b3 = unsafe { _mm256_loadu_pd(b.add(i + 12)) };
        unsafe {
            _mm256_storeu_pd(
                out.add(i),
                if FUSED {
                    _mm256_fmadd_pd(valpha, a0, b0)
                } else {
                    _mm256_add_pd(_mm256_mul_pd(valpha, a0), b0)
                },
            );
            _mm256_storeu_pd(
                out.add(i + 4),
                if FUSED {
                    _mm256_fmadd_pd(valpha, a1, b1)
                } else {
                    _mm256_add_pd(_mm256_mul_pd(valpha, a1), b1)
                },
            );
            _mm256_storeu_pd(
                out.add(i + 8),
                if FUSED {
                    _mm256_fmadd_pd(valpha, a2, b2)
                } else {
                    _mm256_add_pd(_mm256_mul_pd(valpha, a2), b2)
                },
            );
            _mm256_storeu_pd(
                out.add(i + 12),
                if FUSED {
                    _mm256_fmadd_pd(valpha, a3, b3)
                } else {
                    _mm256_add_pd(_mm256_mul_pd(valpha, a3), b3)
                },
            );
        }
        i += 16;
    }
    while i + 4 <= n {
        let va = unsafe { _mm256_loadu_pd(a.add(i)) };
        let vb = unsafe { _mm256_loadu_pd(b.add(i)) };
        unsafe {
            _mm256_storeu_pd(
                out.add(i),
                if FUSED {
                    _mm256_fmadd_pd(valpha, va, vb)
                } else {
                    _mm256_add_pd(_mm256_mul_pd(valpha, va), vb)
                },
            )
        };
        i += 4;
    }
    while i < n {
        unsafe {
            *out.add(i) = if FUSED {
                alpha.mul_add(*a.add(i), *b.add(i))
            } else {
                alpha * *a.add(i) + *b.add(i)
            }
        };
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn scale_add_f32_avx2_fma<const FUSED: bool>(
    a: *const u64,
    b: *const u64,
    out: *mut u64,
    n: usize,
    alpha: f32,
) {
    use std::arch::x86_64::{
        __m256i, _mm256_add_ps, _mm256_castps_si256, _mm256_castsi256_ps, _mm256_castsi256_si128,
        _mm256_cvtepu32_epi64, _mm256_extracti128_si256, _mm256_fmadd_ps, _mm256_loadu_si256,
        _mm256_mul_ps, _mm256_permute4x64_epi64, _mm256_set1_ps, _mm256_shuffle_ps,
        _mm256_storeu_si256,
    };
    let valpha = _mm256_set1_ps(alpha);
    let mut i = 0usize;
    while i + 8 <= n {
        // Pack 8 f32 values from 8×64-bit list slots into one 256-bit `__m256`.
        let a_lo = unsafe { _mm256_castsi256_ps(_mm256_loadu_si256(a.add(i) as *const __m256i)) };
        let a_hi =
            unsafe { _mm256_castsi256_ps(_mm256_loadu_si256(a.add(i + 4) as *const __m256i)) };
        // Each 128-bit lane has `[f0, 0, f1, 0]` and `[f4, 0, f5, 0]`: shuffle picks indices 0,2.
        let a_shuf = _mm256_shuffle_ps(a_lo, a_hi, 0x88);
        // Lanes are now `[f0, f1, f4, f5 | f2, f3, f6, f7]`; permute 64-bit blocks 0,2,1,3 (0xD8).
        let va = _mm256_castsi256_ps(_mm256_permute4x64_epi64(_mm256_castps_si256(a_shuf), 0xD8));

        let b_lo = unsafe { _mm256_castsi256_ps(_mm256_loadu_si256(b.add(i) as *const __m256i)) };
        let b_hi =
            unsafe { _mm256_castsi256_ps(_mm256_loadu_si256(b.add(i + 4) as *const __m256i)) };
        let b_shuf = _mm256_shuffle_ps(b_lo, b_hi, 0x88);
        let vb = _mm256_castsi256_ps(_mm256_permute4x64_epi64(_mm256_castps_si256(b_shuf), 0xD8));

        let vr = if FUSED {
            _mm256_fmadd_ps(valpha, va, vb)
        } else {
            _mm256_add_ps(_mm256_mul_ps(valpha, va), vb)
        };
        let vr_i = _mm256_castps_si256(vr);
        let out_lo = _mm256_cvtepu32_epi64(_mm256_castsi256_si128(vr_i));
        let out_hi = _mm256_cvtepu32_epi64(_mm256_extracti128_si256(vr_i, 1));
        unsafe {
            _mm256_storeu_si256(out.add(i) as *mut __m256i, out_lo);
            _mm256_storeu_si256(out.add(i + 4) as *mut __m256i, out_hi);
        }
        i += 8;
    }
    while i < n {
        let xa = f32::from_bits(unsafe { *a.add(i) } as u32);
        let yb = f32::from_bits(unsafe { *b.add(i) } as u32);
        unsafe {
            *out.add(i) = u64::from(
                (if FUSED {
                    alpha.mul_add(xa, yb)
                } else {
                    alpha * xa + yb
                })
                .to_bits(),
            )
        };
        i += 1;
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn scale_add_f64_neon<const FUSED: bool>(
    a: *const f64,
    b: *const f64,
    out: *mut f64,
    n: usize,
    alpha: f64,
) {
    use std::arch::aarch64::{vaddq_f64, vdupq_n_f64, vfmaq_f64, vld1q_f64, vmulq_f64, vst1q_f64};
    let valpha = vdupq_n_f64(alpha);
    let mut i = 0usize;
    while i + 4 <= n {
        let a0 = unsafe { vld1q_f64(a.add(i)) };
        let b0 = unsafe { vld1q_f64(b.add(i)) };
        let a1 = unsafe { vld1q_f64(a.add(i + 2)) };
        let b1 = unsafe { vld1q_f64(b.add(i + 2)) };
        unsafe {
            vst1q_f64(
                out.add(i),
                if FUSED {
                    vfmaq_f64(b0, a0, valpha)
                } else {
                    vaddq_f64(vmulq_f64(a0, valpha), b0)
                },
            );
            vst1q_f64(
                out.add(i + 2),
                if FUSED {
                    vfmaq_f64(b1, a1, valpha)
                } else {
                    vaddq_f64(vmulq_f64(a1, valpha), b1)
                },
            );
        }
        i += 4;
    }
    while i < n {
        unsafe {
            *out.add(i) = if FUSED {
                alpha.mul_add(*a.add(i), *b.add(i))
            } else {
                alpha * *a.add(i) + *b.add(i)
            }
        };
        i += 1;
    }
}

unsafe fn scale_add_f64_scalar<const FUSED: bool>(
    a: *const f64,
    b: *const f64,
    out: *mut f64,
    n: usize,
    alpha: f64,
) {
    for i in 0..n {
        unsafe {
            *out.add(i) = if FUSED {
                alpha.mul_add(*a.add(i), *b.add(i))
            } else {
                alpha * *a.add(i) + *b.add(i)
            }
        };
    }
}

unsafe fn scale_add_f32_scalar<const FUSED: bool>(
    a: *const u64,
    b: *const u64,
    out: *mut u64,
    n: usize,
    alpha: f32,
) {
    for i in 0..n {
        let xa = f32::from_bits(unsafe { *a.add(i) } as u32);
        let yb = f32::from_bits(unsafe { *b.add(i) } as u32);
        unsafe {
            *out.add(i) = u64::from(
                (if FUSED {
                    alpha.mul_add(xa, yb)
                } else {
                    alpha * xa + yb
                })
                .to_bits(),
            )
        };
    }
}

// ============================================================================
// 2. `std.par.map` Affine (`alpha * x + beta`) & `zip_map` Binary Ops
// ============================================================================

/// Vectorized affine map (`out[i] = alpha * xs[i] + beta` on `[f64]`).
///
/// Like [`avocet_par_scale_add_f64`], multiply and add round separately (no FMA contraction).
///
/// # Safety
/// `xs` must be null or a valid Avocet list pointer holding `f64` elements.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_par_map_affine_f64(
    xs: *const u8,
    alpha: f64,
    beta: f64,
) -> *mut u8 {
    unsafe { map_affine_f64::<false>(xs, alpha, beta) }
}

/// Non-contracting SIMD fallback for an outlined GPU kernel.
///
/// # Safety
/// The arguments follow the corresponding SIMD runtime function ABI.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_aot_par_map_affine_f64(
    xs: *const u8,
    alpha: f64,
    beta: f64,
) -> *mut u8 {
    unsafe { map_affine_f64::<false>(xs, alpha, beta) }
}

unsafe fn map_affine_f64<const FUSED: bool>(xs: *const u8, alpha: f64, beta: f64) -> *mut u8 {
    let (xp, n) = unsafe { list_parts_f64(xs) };
    let out_list = avocet_par_alloc_list(n);
    if n == 0 {
        return out_list;
    }
    let out_ptr = unsafe { (*(out_list as *const AvocetList)).data as *mut f64 };

    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma")
        {
            unsafe { map_affine_f64_avx2_fma::<FUSED>(xp, out_ptr, n, alpha, beta) };
            return out_list;
        }
    }

    #[cfg(target_arch = "aarch64")]
    {
        unsafe { map_affine_f64_neon::<FUSED>(xp, out_ptr, n, alpha, beta) };
        return out_list;
    }

    #[allow(unreachable_code)]
    {
        for i in 0..n {
            unsafe {
                *out_ptr.add(i) = if FUSED {
                    alpha.mul_add(*xp.add(i), beta)
                } else {
                    alpha * *xp.add(i) + beta
                }
            };
        }
        out_list
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn map_affine_f64_neon<const FUSED: bool>(
    xs: *const f64,
    out: *mut f64,
    n: usize,
    alpha: f64,
    beta: f64,
) {
    use std::arch::aarch64::{vaddq_f64, vdupq_n_f64, vfmaq_f64, vld1q_f64, vmulq_f64, vst1q_f64};
    let va = vdupq_n_f64(alpha);
    let vb = vdupq_n_f64(beta);
    let mut i = 0usize;
    while i + 4 <= n {
        let x0 = unsafe { vld1q_f64(xs.add(i)) };
        let x1 = unsafe { vld1q_f64(xs.add(i + 2)) };
        unsafe {
            vst1q_f64(
                out.add(i),
                if FUSED {
                    vfmaq_f64(vb, x0, va)
                } else {
                    vaddq_f64(vmulq_f64(x0, va), vb)
                },
            );
            vst1q_f64(
                out.add(i + 2),
                if FUSED {
                    vfmaq_f64(vb, x1, va)
                } else {
                    vaddq_f64(vmulq_f64(x1, va), vb)
                },
            );
        }
        i += 4;
    }
    while i < n {
        unsafe {
            *out.add(i) = if FUSED {
                alpha.mul_add(*xs.add(i), beta)
            } else {
                alpha * *xs.add(i) + beta
            }
        };
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn map_affine_f64_avx2_fma<const FUSED: bool>(
    xs: *const f64,
    out: *mut f64,
    n: usize,
    alpha: f64,
    beta: f64,
) {
    use std::arch::x86_64::{
        _mm256_add_pd, _mm256_fmadd_pd, _mm256_loadu_pd, _mm256_mul_pd, _mm256_set1_pd,
        _mm256_storeu_pd,
    };
    let va = _mm256_set1_pd(alpha);
    let vb = _mm256_set1_pd(beta);
    let mut i = 0usize;
    while i + 8 <= n {
        let x0 = unsafe { _mm256_loadu_pd(xs.add(i)) };
        let x1 = unsafe { _mm256_loadu_pd(xs.add(i + 4)) };
        unsafe {
            _mm256_storeu_pd(
                out.add(i),
                if FUSED {
                    _mm256_fmadd_pd(va, x0, vb)
                } else {
                    _mm256_add_pd(_mm256_mul_pd(va, x0), vb)
                },
            );
            _mm256_storeu_pd(
                out.add(i + 4),
                if FUSED {
                    _mm256_fmadd_pd(va, x1, vb)
                } else {
                    _mm256_add_pd(_mm256_mul_pd(va, x1), vb)
                },
            );
        }
        i += 8;
    }
    while i + 4 <= n {
        let x0 = unsafe { _mm256_loadu_pd(xs.add(i)) };
        unsafe {
            _mm256_storeu_pd(
                out.add(i),
                if FUSED {
                    _mm256_fmadd_pd(va, x0, vb)
                } else {
                    _mm256_add_pd(_mm256_mul_pd(va, x0), vb)
                },
            )
        };
        i += 4;
    }
    while i < n {
        unsafe {
            *out.add(i) = if FUSED {
                alpha.mul_add(*xs.add(i), beta)
            } else {
                alpha * *xs.add(i) + beta
            }
        };
        i += 1;
    }
}

/// Vectorized elementwise binary op on `[f64]`: `op = 0:add, 1:sub, 2:mul, 3:div`.
///
/// # Safety
/// `a` and `b` must be null or valid Avocet list pointers holding `f64` elements.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_par_zip_binop_f64(a: *const u8, b: *const u8, op: i64) -> *mut u8 {
    let (ap, alen) = unsafe { list_parts_f64(a) };
    let (bp, blen) = unsafe { list_parts_f64(b) };
    let n = alen.min(blen);
    let out_list = avocet_par_alloc_list(n);
    if n == 0 {
        return out_list;
    }
    let out_ptr = unsafe { (*(out_list as *const AvocetList)).data as *mut f64 };

    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            unsafe { zip_binop_f64_avx2(ap, bp, out_ptr, n, op) };
            return out_list;
        }
    }

    for i in 0..n {
        let x = unsafe { *ap.add(i) };
        let y = unsafe { *bp.add(i) };
        let r = match op {
            1 => x - y,
            2 => x * y,
            3 => x / y,
            _ => x + y,
        };
        unsafe { *out_ptr.add(i) = r };
    }
    out_list
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn zip_binop_f64_avx2(a: *const f64, b: *const f64, out: *mut f64, n: usize, op: i64) {
    use std::arch::x86_64::{
        _mm256_add_pd, _mm256_div_pd, _mm256_loadu_pd, _mm256_mul_pd, _mm256_storeu_pd,
        _mm256_sub_pd,
    };
    let mut i = 0usize;
    match op {
        0 => {
            while i + 8 <= n {
                let a0 = unsafe { _mm256_loadu_pd(a.add(i)) };
                let b0 = unsafe { _mm256_loadu_pd(b.add(i)) };
                let a1 = unsafe { _mm256_loadu_pd(a.add(i + 4)) };
                let b1 = unsafe { _mm256_loadu_pd(b.add(i + 4)) };
                unsafe {
                    _mm256_storeu_pd(out.add(i), _mm256_add_pd(a0, b0));
                    _mm256_storeu_pd(out.add(i + 4), _mm256_add_pd(a1, b1));
                }
                i += 8;
            }
            while i + 4 <= n {
                let a0 = unsafe { _mm256_loadu_pd(a.add(i)) };
                let b0 = unsafe { _mm256_loadu_pd(b.add(i)) };
                unsafe { _mm256_storeu_pd(out.add(i), _mm256_add_pd(a0, b0)) };
                i += 4;
            }
            while i < n {
                unsafe { *out.add(i) = *a.add(i) + *b.add(i) };
                i += 1;
            }
        }
        1 => {
            while i + 4 <= n {
                let a0 = unsafe { _mm256_loadu_pd(a.add(i)) };
                let b0 = unsafe { _mm256_loadu_pd(b.add(i)) };
                unsafe { _mm256_storeu_pd(out.add(i), _mm256_sub_pd(a0, b0)) };
                i += 4;
            }
            while i < n {
                unsafe { *out.add(i) = *a.add(i) - *b.add(i) };
                i += 1;
            }
        }
        2 => {
            while i + 8 <= n {
                let a0 = unsafe { _mm256_loadu_pd(a.add(i)) };
                let b0 = unsafe { _mm256_loadu_pd(b.add(i)) };
                let a1 = unsafe { _mm256_loadu_pd(a.add(i + 4)) };
                let b1 = unsafe { _mm256_loadu_pd(b.add(i + 4)) };
                unsafe {
                    _mm256_storeu_pd(out.add(i), _mm256_mul_pd(a0, b0));
                    _mm256_storeu_pd(out.add(i + 4), _mm256_mul_pd(a1, b1));
                }
                i += 8;
            }
            while i + 4 <= n {
                let a0 = unsafe { _mm256_loadu_pd(a.add(i)) };
                let b0 = unsafe { _mm256_loadu_pd(b.add(i)) };
                unsafe { _mm256_storeu_pd(out.add(i), _mm256_mul_pd(a0, b0)) };
                i += 4;
            }
            while i < n {
                unsafe { *out.add(i) = *a.add(i) * *b.add(i) };
                i += 1;
            }
        }
        _ => {
            while i + 4 <= n {
                let a0 = unsafe { _mm256_loadu_pd(a.add(i)) };
                let b0 = unsafe { _mm256_loadu_pd(b.add(i)) };
                unsafe { _mm256_storeu_pd(out.add(i), _mm256_div_pd(a0, b0)) };
                i += 4;
            }
            while i < n {
                unsafe { *out.add(i) = *a.add(i) / *b.add(i) };
                i += 1;
            }
        }
    }
}

// ============================================================================
// 3. `std.par.reduce` Sum Reductions (`f64`, `f32`, `i64`)
// ============================================================================

fn gpu_sum(xs: *const u8, n: usize, scalar: avocet_hal::Scalar) -> Option<u64> {
    use avocet_hal::{Backend, trace::Invocation};
    let explicit = std::env::var_os("AVOCET_BACKEND").is_some_and(|value| value == "cuda");
    let packaged = avocet_hal::embedded_sections().is_some();
    if n < 2 || (!explicit && !packaged) || avocet_hal::device().backend != Backend::Cuda {
        return None;
    }
    if n < 16_384 && !avocet_hal::strict_gpu() && !explicit {
        return None;
    }
    let mut trace = Invocation::new("par_reduce_sum", "", "", None);
    if let Some(trace) = &mut trace {
        trace.describe(Backend::Cuda, n);
        trace.inputs([unsafe { crate::collections::list_trace_id(xs) }]);
    }
    let values = unsafe { crate::collections::list_elems_raw(xs) };
    let mut packed = Vec::new();
    let width = scalar.bytes();
    packed.try_reserve_exact(n.checked_mul(width)?).ok()?;
    for value in values {
        packed.extend_from_slice(&value.to_le_bytes()[..width]);
    }
    let sum = avocet_hal::interop::cuda_reduce_sum(&packed, n, scalar);
    if let Some(mut trace) = trace {
        if sum.is_ok() {
            trace.transfer(packed.len(), width);
        }
        trace.finish(sum.is_ok(), None, sum.as_ref().err(), false);
    }
    sum.ok()
}

/// Vectorized sum reduction on `[f64]` with 4× AVX2 accumulators to hide FP latency.
///
/// # Safety
/// `xs` must be null or a valid Avocet list pointer holding `f64` elements.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_par_reduce_sum_f64(xs: *const u8, init: f64) -> f64 {
    let (xp, n) = unsafe { list_parts_f64(xs) };
    if n == 0 {
        return init;
    }
    if let Some(sum) = gpu_sum(xs, n, avocet_hal::Scalar::F64) {
        return init + f64::from_bits(sum);
    }

    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            return init + unsafe { reduce_sum_f64_avx2(xp, n) };
        }
    }

    #[cfg(target_arch = "aarch64")]
    {
        return init + unsafe { reduce_sum_f64_neon(xp, n) };
    }

    #[allow(unreachable_code)]
    {
        // 4-way unrolled accumulator for RISC-V RVV & portable auto-vectorization.
        let (mut a0, mut a1, mut a2, mut a3) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
        let mut i = 0usize;
        while i + 4 <= n {
            a0 += unsafe { *xp.add(i) };
            a1 += unsafe { *xp.add(i + 1) };
            a2 += unsafe { *xp.add(i + 2) };
            a3 += unsafe { *xp.add(i + 3) };
            i += 4;
        }
        let mut acc = init + (a0 + a1) + (a2 + a3);
        while i < n {
            acc += unsafe { *xp.add(i) };
            i += 1;
        }
        acc
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn reduce_sum_f64_neon(xs: *const f64, n: usize) -> f64 {
    use std::arch::aarch64::{vaddq_f64, vaddvq_f64, vdupq_n_f64, vld1q_f64};
    let mut acc0 = vdupq_n_f64(0.0);
    let mut acc1 = vdupq_n_f64(0.0);
    let mut i = 0usize;
    while i + 4 <= n {
        acc0 = vaddq_f64(acc0, unsafe { vld1q_f64(xs.add(i)) });
        acc1 = vaddq_f64(acc1, unsafe { vld1q_f64(xs.add(i + 2)) });
        i += 4;
    }
    let mut total = vaddvq_f64(vaddq_f64(acc0, acc1));
    while i < n {
        total += unsafe { *xs.add(i) };
        i += 1;
    }
    total
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn reduce_sum_f64_avx2(xs: *const f64, n: usize) -> f64 {
    use std::arch::x86_64::{
        _mm_add_pd, _mm_cvtsd_f64, _mm_hadd_pd, _mm256_add_pd, _mm256_castpd256_pd128,
        _mm256_extractf128_pd, _mm256_loadu_pd, _mm256_setzero_pd,
    };
    let mut acc0 = _mm256_setzero_pd();
    let mut acc1 = _mm256_setzero_pd();
    let mut acc2 = _mm256_setzero_pd();
    let mut acc3 = _mm256_setzero_pd();
    let mut i = 0usize;
    while i + 16 <= n {
        acc0 = _mm256_add_pd(acc0, unsafe { _mm256_loadu_pd(xs.add(i)) });
        acc1 = _mm256_add_pd(acc1, unsafe { _mm256_loadu_pd(xs.add(i + 4)) });
        acc2 = _mm256_add_pd(acc2, unsafe { _mm256_loadu_pd(xs.add(i + 8)) });
        acc3 = _mm256_add_pd(acc3, unsafe { _mm256_loadu_pd(xs.add(i + 12)) });
        i += 16;
    }
    let mut acc = _mm256_add_pd(_mm256_add_pd(acc0, acc1), _mm256_add_pd(acc2, acc3));
    while i + 4 <= n {
        acc = _mm256_add_pd(acc, unsafe { _mm256_loadu_pd(xs.add(i)) });
        i += 4;
    }
    let lo = _mm256_castpd256_pd128(acc);
    let hi = _mm256_extractf128_pd(acc, 1);
    let sum2 = _mm_add_pd(lo, hi);
    let mut total = _mm_cvtsd_f64(_mm_hadd_pd(sum2, sum2));
    while i < n {
        total += unsafe { *xs.add(i) };
        i += 1;
    }
    total
}

/// Vectorized sum reduction on `[f32]` stored in 64-bit list slots.
///
/// # Safety
/// `xs` must be null or a valid Avocet list pointer holding `f32` elements.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_par_reduce_sum_f32(xs: *const u8, init: f32) -> f32 {
    let (xp, n) = unsafe { list_parts_u64(xs) };
    if n == 0 {
        return init;
    }
    if let Some(sum) = gpu_sum(xs, n, avocet_hal::Scalar::F32) {
        return init + f32::from_bits(sum as u32);
    }

    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            return init + unsafe { reduce_sum_f32_avx2(xp, n) };
        }
    }

    let mut acc = init;
    for i in 0..n {
        acc += f32::from_bits(unsafe { *xp.add(i) } as u32);
    }
    acc
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn reduce_sum_f32_avx2(xs: *const u64, n: usize) -> f32 {
    use std::arch::x86_64::{
        __m256i, _mm_add_ps, _mm_cvtss_f32, _mm_hadd_ps, _mm256_add_ps, _mm256_castps_si256,
        _mm256_castps256_ps128, _mm256_castsi256_ps, _mm256_extractf128_ps, _mm256_loadu_si256,
        _mm256_permute4x64_epi64, _mm256_setzero_ps, _mm256_shuffle_ps,
    };
    let mut acc = _mm256_setzero_ps();
    let mut i = 0usize;
    while i + 8 <= n {
        let lo = unsafe { _mm256_castsi256_ps(_mm256_loadu_si256(xs.add(i) as *const __m256i)) };
        let hi =
            unsafe { _mm256_castsi256_ps(_mm256_loadu_si256(xs.add(i + 4) as *const __m256i)) };
        let shuf = _mm256_shuffle_ps(lo, hi, 0x88);
        let v = _mm256_castsi256_ps(_mm256_permute4x64_epi64(_mm256_castps_si256(shuf), 0xD8));
        acc = _mm256_add_ps(acc, v);
        i += 8;
    }
    let lo128 = _mm256_castps256_ps128(acc);
    let hi128 = _mm256_extractf128_ps(acc, 1);
    let s4 = _mm_add_ps(lo128, hi128);
    let s2 = _mm_hadd_ps(s4, s4);
    let mut total = _mm_cvtss_f32(_mm_hadd_ps(s2, s2));
    while i < n {
        total += f32::from_bits(unsafe { *xs.add(i) } as u32);
        i += 1;
    }
    total
}

/// Vectorized sum reduction on `[i64]` using AVX2 `_mm256_add_epi64`.
///
/// # Safety
/// `xs` must be null or a valid Avocet list pointer holding `i64` elements.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_par_reduce_sum_i64(xs: *const u8, init: i64) -> i64 {
    let (xp, n) = unsafe { list_parts_i64(xs) };
    if n == 0 {
        return init;
    }
    if let Some(sum) = gpu_sum(xs, n, avocet_hal::Scalar::I64) {
        return init.wrapping_add(sum as i64);
    }

    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            return init.wrapping_add(unsafe { reduce_sum_i64_avx2(xp, n) });
        }
    }

    let mut acc = init;
    for i in 0..n {
        acc = acc.wrapping_add(unsafe { *xp.add(i) });
    }
    acc
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn reduce_sum_i64_avx2(xs: *const i64, n: usize) -> i64 {
    use std::arch::x86_64::{
        __m256i, _mm256_add_epi64, _mm256_loadu_si256, _mm256_setzero_si256, _mm256_storeu_si256,
    };
    let mut acc0 = _mm256_setzero_si256();
    let mut acc1 = _mm256_setzero_si256();
    let mut i = 0usize;
    while i + 8 <= n {
        acc0 = _mm256_add_epi64(acc0, unsafe {
            _mm256_loadu_si256(xs.add(i) as *const __m256i)
        });
        acc1 = _mm256_add_epi64(acc1, unsafe {
            _mm256_loadu_si256(xs.add(i + 4) as *const __m256i)
        });
        i += 8;
    }
    let acc = _mm256_add_epi64(acc0, acc1);
    let mut lanes = [0i64; 4];
    unsafe { _mm256_storeu_si256(lanes.as_mut_ptr() as *mut __m256i, acc) };
    let mut total = lanes[0]
        .wrapping_add(lanes[1])
        .wrapping_add(lanes[2])
        .wrapping_add(lanes[3]);
    while i < n {
        total = total.wrapping_add(unsafe { *xs.add(i) });
        i += 1;
    }
    total
}

/// Fused AVX2+FMA `f64` dot product (`sum(a[i] * b[i]) + init`), zero intermediate allocation.
///
/// # Safety
/// `a` and `b` must be null or valid Avocet list pointers holding `f64` elements.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_par_dot_f64(a: *const u8, b: *const u8, init: f64) -> f64 {
    let (ap, alen) = unsafe { list_parts_f64(a) };
    let (bp, blen) = unsafe { list_parts_f64(b) };
    let n = alen.min(blen);
    if n == 0 {
        return init;
    }

    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma")
        {
            return init + unsafe { dot_f64_avx2_fma(ap, bp, n) };
        }
    }

    #[cfg(target_arch = "aarch64")]
    {
        return init + unsafe { dot_f64_neon(ap, bp, n) };
    }

    #[allow(unreachable_code)]
    {
        // 4-way unrolled FMA accumulator for RISC-V RVV & portable auto-vectorization.
        let (mut a0, mut a1, mut a2, mut a3) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
        let mut i = 0usize;
        while i + 4 <= n {
            a0 = unsafe { (*ap.add(i)).mul_add(*bp.add(i), a0) };
            a1 = unsafe { (*ap.add(i + 1)).mul_add(*bp.add(i + 1), a1) };
            a2 = unsafe { (*ap.add(i + 2)).mul_add(*bp.add(i + 2), a2) };
            a3 = unsafe { (*ap.add(i + 3)).mul_add(*bp.add(i + 3), a3) };
            i += 4;
        }
        let mut acc = init + (a0 + a1) + (a2 + a3);
        while i < n {
            acc = unsafe { (*ap.add(i)).mul_add(*bp.add(i), acc) };
            i += 1;
        }
        acc
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn dot_f64_neon(a: *const f64, b: *const f64, n: usize) -> f64 {
    use std::arch::aarch64::{vaddq_f64, vaddvq_f64, vdupq_n_f64, vfmaq_f64, vld1q_f64};
    let mut acc0 = vdupq_n_f64(0.0);
    let mut acc1 = vdupq_n_f64(0.0);
    let mut i = 0usize;
    while i + 4 <= n {
        acc0 = vfmaq_f64(acc0, unsafe { vld1q_f64(a.add(i)) }, unsafe {
            vld1q_f64(b.add(i))
        });
        acc1 = vfmaq_f64(acc1, unsafe { vld1q_f64(a.add(i + 2)) }, unsafe {
            vld1q_f64(b.add(i + 2))
        });
        i += 4;
    }
    let mut total = vaddvq_f64(vaddq_f64(acc0, acc1));
    while i < n {
        total = unsafe { (*a.add(i)).mul_add(*b.add(i), total) };
        i += 1;
    }
    total
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_f64_avx2_fma(a: *const f64, b: *const f64, n: usize) -> f64 {
    use std::arch::x86_64::{
        _mm_add_pd, _mm_cvtsd_f64, _mm_hadd_pd, _mm256_add_pd, _mm256_castpd256_pd128,
        _mm256_extractf128_pd, _mm256_fmadd_pd, _mm256_loadu_pd, _mm256_setzero_pd,
    };
    let mut acc0 = _mm256_setzero_pd();
    let mut acc1 = _mm256_setzero_pd();
    let mut acc2 = _mm256_setzero_pd();
    let mut acc3 = _mm256_setzero_pd();
    let mut i = 0usize;
    while i + 16 <= n {
        acc0 = _mm256_fmadd_pd(
            unsafe { _mm256_loadu_pd(a.add(i)) },
            unsafe { _mm256_loadu_pd(b.add(i)) },
            acc0,
        );
        acc1 = _mm256_fmadd_pd(
            unsafe { _mm256_loadu_pd(a.add(i + 4)) },
            unsafe { _mm256_loadu_pd(b.add(i + 4)) },
            acc1,
        );
        acc2 = _mm256_fmadd_pd(
            unsafe { _mm256_loadu_pd(a.add(i + 8)) },
            unsafe { _mm256_loadu_pd(b.add(i + 8)) },
            acc2,
        );
        acc3 = _mm256_fmadd_pd(
            unsafe { _mm256_loadu_pd(a.add(i + 12)) },
            unsafe { _mm256_loadu_pd(b.add(i + 12)) },
            acc3,
        );
        i += 16;
    }
    let mut acc = _mm256_add_pd(_mm256_add_pd(acc0, acc1), _mm256_add_pd(acc2, acc3));
    while i + 4 <= n {
        acc = _mm256_fmadd_pd(
            unsafe { _mm256_loadu_pd(a.add(i)) },
            unsafe { _mm256_loadu_pd(b.add(i)) },
            acc,
        );
        i += 4;
    }
    let lo = _mm256_castpd256_pd128(acc);
    let hi = _mm256_extractf128_pd(acc, 1);
    let sum2 = _mm_add_pd(lo, hi);
    let mut total = _mm_cvtsd_f64(_mm_hadd_pd(sum2, sum2));
    while i < n {
        total = unsafe { (*a.add(i)).mul_add(*b.add(i), total) };
        i += 1;
    }
    total
}
