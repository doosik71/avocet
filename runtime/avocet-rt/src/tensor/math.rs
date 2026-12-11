use super::{Packed, Shape, Storage, Tensor, exported, invalid, upload};
use avocet_ffi::dlpack::CUDA;
use std::io;

struct Broadcast {
    output: Shape,
    left: Vec<usize>,
    right: Vec<usize>,
}

impl Broadcast {
    fn new(a: &[i64], b: &[i64]) -> io::Result<Self> {
        let mut dims = Vec::with_capacity(a.len().max(b.len()));
        for (&left, &right) in a
            .iter()
            .rev()
            .chain(std::iter::repeat(&1))
            .zip(b.iter().rev().chain(std::iter::repeat(&1)))
            .take(a.len().max(b.len()))
        {
            dims.push(match (left, right) {
                (1, n) | (n, 1) => n,
                (a, b) if a == b => a,
                _ => return Err(invalid("tensor dimensions cannot be broadcast")),
            });
        }
        dims.reverse();
        let output = Shape::new(&dims)?;
        let strides = |dims: &[i64]| -> io::Result<Vec<usize>> {
            let shape = Shape::new(dims)?;
            let mut steps = vec![0; output.dims.len() - dims.len()];
            steps.extend(dims.iter().zip(shape.strides).map(|(&size, stride)| {
                if size == 1 { 0 } else { stride as usize }
            }));
            Ok(steps)
        };
        let left = strides(a)?;
        let right = strides(b)?;
        Ok(Self {
            output,
            left,
            right,
        })
    }

    fn offsets(&self, mut index: usize) -> (usize, usize) {
        let mut left = 0;
        let mut right = 0;
        for ((&size, &a), &b) in self
            .output
            .dims
            .iter()
            .zip(&self.left)
            .zip(&self.right)
            .rev()
        {
            let size = size as usize;
            let position = index % size;
            left += position * a;
            right += position * b;
            index /= size;
        }
        (left, right)
    }
}

struct Matmul {
    batch: Broadcast,
    output: Shape,
    m: usize,
    k: usize,
    n: usize,
}

impl Matmul {
    fn plan(a: &[i64], b: &[i64]) -> io::Result<Self> {
        let (a_batch, m, k) = match a {
            [] => return Err(invalid("matmul requires operands of rank at least one")),
            &[k] => (&[][..], 1, k),
            [batch @ .., m, k] => (batch, *m, *k),
        };
        let (b_batch, b_k, n) = match b {
            [] => return Err(invalid("matmul requires operands of rank at least one")),
            &[k] => (&[][..], k, 1),
            [batch @ .., k, n] => (batch, *k, *n),
        };
        if k != b_k {
            return Err(invalid("matmul inner dimensions differ"));
        }
        let batch = Broadcast::new(a_batch, b_batch)?;
        let mut shape = batch.output.dims.clone();
        if a.len() != 1 {
            shape.push(m);
        }
        if b.len() != 1 {
            shape.push(n);
        }
        Ok(Self {
            batch,
            output: Shape::new(&shape)?,
            m: usize::try_from(m).map_err(io::Error::other)?,
            k: usize::try_from(k).map_err(io::Error::other)?,
            n: usize::try_from(n).map_err(io::Error::other)?,
        })
    }
}

fn with_inputs<T>(
    a: &Tensor,
    b: &Tensor,
    work: impl FnOnce(&Storage, &Storage) -> io::Result<T>,
) -> io::Result<T> {
    if a.dtype != b.dtype || a.device != b.device {
        return Err(invalid(
            "tensor operands must share element type and storage device",
        ));
    }
    if std::ptr::eq(a, b) {
        let guard = a.storage.lock().unwrap();
        let data = guard.as_ref().ok_or_else(exported)?;
        return work(data, data);
    }
    let (first, second) = if std::ptr::from_ref(a).addr() < std::ptr::from_ref(b).addr() {
        (a, b)
    } else {
        (b, a)
    };
    let first_lock = first.storage.lock().unwrap();
    let second_lock = second.storage.lock().unwrap();
    let first_data = first_lock.as_ref().ok_or_else(exported)?;
    let second_data = second_lock.as_ref().ok_or_else(exported)?;
    if std::ptr::eq(first, a) {
        work(first_data, second_data)
    } else {
        work(second_data, first_data)
    }
}

pub(super) fn add(a: &Tensor, b: &Tensor) -> io::Result<Tensor> {
    let plan = Broadcast::new(&a.shape.dims, &b.shape.dims)?;
    let dtype = a.dtype;
    let result = with_inputs(a, b, |left, right| {
        let mut output = Packed::zeroed(plan.output.bytes(dtype)?)?;
        if plan.output.len == 0 {
            return upload(output, a.device);
        }
        let lhs = left.snapshot(a.device, a.shape.bytes(dtype)?)?;
        let rhs = separate_snapshot(left, right, b)?;
        let rhs = rhs.as_deref().unwrap_or(&lhs);
        macro_rules! add {
            ($t:ty) => {{
                let left = unsafe { lhs.as_slice::<$t>() };
                let right = unsafe { rhs.as_slice::<$t>() };
                let output = unsafe { output.as_slice_mut::<$t>() };
                for (linear, slot) in output.iter_mut().enumerate() {
                    let (a, b) = plan.offsets(linear);
                    *slot = left[a].plus(right[b]);
                }
            }};
        }
        match (dtype.code, dtype.bits) {
            (2, 32) => add!(f32),
            (2, 64) => add!(f64),
            (0, 32) => add!(i32),
            (0, 64) => add!(i64),
            _ => unreachable!(),
        }
        upload(output, a.device)
    })?;
    Ok(Tensor::new(plan.output, dtype, a.device, result))
}

pub(super) fn matmul(a: &Tensor, b: &Tensor) -> io::Result<Tensor> {
    let plan = Matmul::plan(&a.shape.dims, &b.shape.dims)?;
    let dtype = a.dtype;
    let bytes = plan.output.bytes(dtype)?;
    let result = with_inputs(a, b, |left, right| {
        if bytes == 0 || plan.k == 0 {
            return upload(Packed::zeroed(bytes)?, a.device);
        }
        if dtype.code == 2
            && (a.device.kind == CUDA
                || plan.output.len.saturating_mul(plan.k) >= 1_048_576
                || std::env::var_os("AVOCET_BACKEND").is_some_and(|choice| choice == "cuda"))
            && avocet_hal::device().backend == avocet_hal::Backend::Cuda
            && let Some(storage) = gpu_matmul(a, b, left, right, &plan, bytes)?
        {
            return Ok(storage);
        }
        let lhs = left.snapshot(a.device, a.shape.bytes(dtype)?)?;
        let rhs = separate_snapshot(left, right, b)?;
        let rhs = rhs.as_deref().unwrap_or(&lhs);
        let mut output = Packed::zeroed(bytes)?;
        macro_rules! product {
            ($t:ty) => {
                cpu_product::<$t>(
                    &plan,
                    unsafe { lhs.as_slice() },
                    unsafe { rhs.as_slice() },
                    unsafe { output.as_slice_mut() },
                )
            };
        }
        match (dtype.code, dtype.bits) {
            (2, 32) => product!(f32),
            (2, 64) => product!(f64),
            (0, 32) => product!(i32),
            (0, 64) => product!(i64),
            _ => unreachable!(),
        }
        upload(output, a.device)
    })?;
    Ok(Tensor::new(plan.output, dtype, a.device, result))
}

fn separate_snapshot<'a>(
    left: &Storage,
    right: &'a Storage,
    b: &Tensor,
) -> io::Result<Option<std::borrow::Cow<'a, Packed>>> {
    if std::ptr::eq(left, right) {
        Ok(None)
    } else {
        right.snapshot(b.device, b.shape.bytes(b.dtype)?).map(Some)
    }
}

fn gpu_matmul(
    a: &Tensor,
    b: &Tensor,
    left: &Storage,
    right: &Storage,
    plan: &Matmul,
    bytes: usize,
) -> io::Result<Option<Storage>> {
    use avocet_hal::interop::{MatrixInput, MatrixProblem, matrix_product};
    if plan.output.len > u32::MAX as usize {
        return Ok(None);
    }
    let host_a;
    let host_b;
    let (ordinal, lhs, rhs, uploaded) = if a.device.kind == CUDA {
        (
            a.device.id,
            MatrixInput::Device(left.address()? as u64),
            MatrixInput::Device(right.address()? as u64),
            0,
        )
    } else {
        host_a = left.snapshot(a.device, a.shape.bytes(a.dtype)?)?;
        host_b = separate_snapshot(left, right, b)?;
        let lhs = host_a.bytes();
        let rhs = host_b.as_deref().unwrap_or(&host_a).bytes();
        let uploaded = if std::ptr::eq(lhs, rhs) {
            lhs.len()
        } else {
            lhs.len().saturating_add(rhs.len())
        };
        (0, MatrixInput::Host(lhs), MatrixInput::Host(rhs), uploaded)
    };
    let mut pairs = Vec::new();
    pairs
        .try_reserve_exact(plan.batch.output.len)
        .map_err(io::Error::other)?;
    for batch in 0..plan.batch.output.len {
        let (left, right) = plan.batch.offsets(batch);
        pairs.push((
            (left * plan.m * plan.k) as u64,
            (right * plan.k * plan.n) as u64,
        ));
    }
    let problem = MatrixProblem {
        m: plan.m,
        k: plan.k,
        n: plan.n,
        f64: a.dtype.bits == 64,
        offsets: &pairs,
    };
    let mut trace = avocet_hal::trace::Invocation::new("tensor_matmul", "", "", None);
    if let Some(trace) = &mut trace {
        trace.describe(avocet_hal::Backend::Cuda, plan.output.len);
        trace.transfer(uploaded.saturating_add(pairs.len() * 16), 0);
    }
    let mut buffer = match unsafe { matrix_product(ordinal, lhs, rhs, problem) } {
        Ok(buffer) => buffer,
        Err(error) => {
            if let Some(trace) = trace {
                trace.finish(false, None, Some(&error), false);
            }
            return Ok(None);
        }
    };
    let storage = if a.device.kind == CUDA {
        Storage::Cuda(buffer)
    } else {
        let mut result = Packed::zeroed(bytes)?;
        buffer.read(result.bytes_mut()).map_err(io::Error::other)?;
        if let Some(trace) = &mut trace {
            trace.transfer(0, bytes);
        }
        Storage::Host(result)
    };
    if let Some(trace) = trace {
        trace.finish(true, None, None, false);
    }
    Ok(Some(storage))
}

trait Number: Copy {
    fn plus(self, other: Self) -> Self;
    fn times(self, other: Self) -> Self;
    fn row_kernel() -> fn(&mut [Self], &[Self], Self) {
        scalar_row::<Self>
    }
}

macro_rules! impl_number {
    ($t:ty, $a:expr, $b:expr $(, $avx:ident)?) => {
        impl Number for $t {
            fn plus(self, other: Self) -> Self { $a(self, other) }
            fn times(self, other: Self) -> Self { $b(self, other) }
            $(
                #[cfg(target_arch = "x86_64")]
                fn row_kernel() -> fn(&mut [Self], &[Self], Self) {
                    if is_x86_feature_detected!("avx") { $avx } else { scalar_row::<Self> }
                }
            )?
        }
    };
}
impl_number!(f32, |a, b| a + b, |a, b| a * b, row_f32);
impl_number!(f64, |a, b| a + b, |a, b| a * b, row_f64);
impl_number!(i32, i32::wrapping_add, i32::wrapping_mul);
impl_number!(i64, i64::wrapping_add, i64::wrapping_mul);

fn cpu_product<T: Number>(plan: &Matmul, a: &[T], b: &[T], output: &mut [T]) {
    let (m, k, n) = (plan.m, plan.k, plan.n);
    let a_size = m * k;
    let b_size = k * n;
    let update_row = T::row_kernel();
    for (batch_index, tile) in output.chunks_exact_mut(m * n).enumerate() {
        let (a_index, b_index) = plan.batch.offsets(batch_index);
        let a = &a[a_index * a_size..(a_index + 1) * a_size];
        let b = &b[b_index * b_size..(b_index + 1) * b_size];
        for (row, output) in a.chunks_exact(k).zip(tile.chunks_exact_mut(n)) {
            for (&scale, rhs) in row.iter().zip(b.chunks_exact(n)) {
                update_row(output, rhs, scale);
            }
        }
    }
}

fn scalar_row<T: Number>(output: &mut [T], rhs: &[T], factor: T) {
    for (out, &rhs) in output.iter_mut().zip(rhs) {
        *out = out.plus(factor.times(rhs));
    }
}

#[cfg(target_arch = "x86_64")]
macro_rules! avx_row {
    ($wrapper:ident, $kernel:ident, $ty:ty, $lanes:literal, $splat:ident, $load:ident, $mul:ident, $add:ident, $store:ident) => {
        fn $wrapper(output: &mut [$ty], rhs: &[$ty], factor: $ty) {
            // SAFETY: row_kernel selects this wrapper only on AVX hosts.
            unsafe { $kernel(output, rhs, factor) };
        }

        #[target_feature(enable = "avx")]
        unsafe fn $kernel(output: &mut [$ty], rhs: &[$ty], factor: $ty) {
            use std::arch::x86_64::*;
            let width = output.len().min(rhs.len()) / $lanes * $lanes;
            let scale = $splat(factor);
            for idx in (0..width).step_by($lanes) {
                // Full vectors fit in both slices. Preserve separate multiply
                // and add rounding to match the scalar and CUDA implementations.
                unsafe {
                    let a = $load(output.as_ptr().add(idx));
                    let b = $load(rhs.as_ptr().add(idx));
                    $store(output.as_mut_ptr().add(idx), $add(a, $mul(scale, b)));
                }
            }
            scalar_row(&mut output[width..], &rhs[width..], factor);
        }
    };
}

#[cfg(target_arch = "x86_64")]
avx_row!(
    row_f32,
    row_f32_avx,
    f32,
    8,
    _mm256_set1_ps,
    _mm256_loadu_ps,
    _mm256_mul_ps,
    _mm256_add_ps,
    _mm256_storeu_ps
);
#[cfg(target_arch = "x86_64")]
avx_row!(
    row_f64,
    row_f64_avx,
    f64,
    4,
    _mm256_set1_pd,
    _mm256_loadu_pd,
    _mm256_mul_pd,
    _mm256_add_pd,
    _mm256_storeu_pd
);
