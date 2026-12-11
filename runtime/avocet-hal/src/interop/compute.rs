use super::{
    Allocation, Cuda, CudaBuffer, GpuDevice, HalError, MatrixInput, MatrixProblem, shared_cuda,
};
use crate::dispatch::{Kernel, Scalar};

// One thread computes one output in row-major order. The offset array contains
// one pair of element offsets per batch, including repeated offsets for
// broadcast inputs. This ABI never needs expanded input tensors.
macro_rules! matrix_ptx {
    ($name:literal, $ty:literal, $width:literal, $zero:literal) => {
        concat!(
            ".version 6.4\n.target sm_52\n.address_size 64\n",
            ".visible .entry ",
            $name,
            "(.param .u64 a, .param .u64 b, .param .u64 out, .param .u64 count,",
            " .param .u64 rows, .param .u64 inner, .param .u64 cols, .param .u64 offsets) {\n",
            ".reg .pred %p<2>; .reg .b32 %r<5>; .reg .b64 %d<24>; .reg .",
            $ty,
            " %x<5>;\n",
            "mov.u32 %r0, %ctaid.x; mov.u32 %r1, %ntid.x; mov.u32 %r2, %tid.x;\n",
            "mad.lo.u32 %r3, %r0, %r1, %r2; cvt.u64.u32 %d0, %r3;\n",
            "ld.param.u64 %d1, [count]; setp.ge.u64 %p0, %d0, %d1; @%p0 bra DONE;\n",
            "ld.param.u64 %d2, [a]; ld.param.u64 %d3, [b]; ld.param.u64 %d4, [out];\n",
            "ld.param.u64 %d5, [rows]; ld.param.u64 %d6, [inner]; ld.param.u64 %d7, [cols];\n",
            "ld.param.u64 %d8, [offsets]; mul.lo.u64 %d9, %d5, %d7;\n",
            "div.u64 %d10, %d0, %d9; rem.u64 %d11, %d0, %d9;\n",
            "div.u64 %d12, %d11, %d7; rem.u64 %d13, %d11, %d7;\n",
            "shl.b64 %d14, %d10, 4; add.u64 %d14, %d8, %d14;\n",
            "ld.global.u64 %d15, [%d14]; ld.global.u64 %d16, [%d14+8];\n",
            "mul.lo.u64 %d17, %d12, %d6; add.u64 %d15, %d15, %d17;\n",
            "add.u64 %d16, %d16, %d13; mov.u64 %d18, 0; mov.",
            $ty,
            " %x0, ",
            $zero,
            ";\n",
            "LOOP: setp.ge.u64 %p1, %d18, %d6; @%p1 bra STORE;\n",
            "mul.lo.u64 %d19, %d15, ",
            $width,
            "; add.u64 %d19, %d2, %d19;\n",
            "mul.lo.u64 %d20, %d16, ",
            $width,
            "; add.u64 %d20, %d3, %d20;\n",
            "ld.global.",
            $ty,
            " %x1, [%d19]; ld.global.",
            $ty,
            " %x2, [%d20];\n",
            "mul.rn.",
            $ty,
            " %x3, %x1, %x2; add.rn.",
            $ty,
            " %x0, %x0, %x3;\n",
            "add.u64 %d15, %d15, 1; add.u64 %d16, %d16, %d7; add.u64 %d18, %d18, 1; bra LOOP;\n",
            "STORE: mul.lo.u64 %d21, %d0, ",
            $width,
            "; add.u64 %d21, %d4, %d21;\n",
            "st.global.",
            $ty,
            " [%d21], %x0; DONE: ret; }\n\0"
        )
        .as_bytes()
    };
}

fn temporary(
    driver: &mut Cuda,
    allocations: &mut Vec<Allocation>,
    bytes: &[u8],
) -> Result<Allocation, HalError> {
    let alloc = driver.allocate(bytes.len().max(4))?;
    allocations.push(alloc);
    driver.upload(alloc, bytes)?;
    Ok(alloc)
}

fn matrix_input(
    driver: &mut Cuda,
    allocations: &mut Vec<Allocation>,
    input: MatrixInput<'_>,
    len: usize,
) -> Result<Allocation, HalError> {
    match input {
        MatrixInput::Host(bytes) if bytes.len() >= len => temporary(driver, allocations, bytes),
        MatrixInput::Device(id) if id != 0 => Ok(Allocation {
            id,
            size: len,
            shared: false,
        }),
        _ => Err(HalError::InvalidKernel),
    }
}

pub(super) fn matrix_product(
    ordinal: i32,
    left: MatrixInput<'_>,
    right: MatrixInput<'_>,
    problem: MatrixProblem<'_>,
) -> Result<CudaBuffer, HalError> {
    let MatrixProblem {
        m,
        k,
        n,
        f64,
        offsets,
    } = problem;
    let (name, element, ptx) = if f64 {
        (
            "avocet_tensor_mm_f64",
            Scalar::F64,
            matrix_ptx!("avocet_tensor_mm_f64", "f64", "8", "0d0000000000000000"),
        )
    } else {
        (
            "avocet_tensor_mm_f32",
            Scalar::F32,
            matrix_ptx!("avocet_tensor_mm_f32", "f32", "4", "0f00000000"),
        )
    };
    let width = element.bytes();
    let count = m
        .checked_mul(n)
        .and_then(|len| len.checked_mul(offsets.len()))
        .and_then(|len| u32::try_from(len).ok())
        .filter(|&len| len != 0 && k != 0)
        .ok_or(HalError::InvalidKernel)?;
    let a_len = source_bytes(offsets.iter().map(|x| x.0), m, k, width)?;
    let b_len = source_bytes(offsets.iter().map(|x| x.1), k, n, width)?;
    let shared_input = match (&left, &right) {
        (MatrixInput::Host(a), MatrixInput::Host(b)) => std::ptr::eq(*a, *b),
        (MatrixInput::Device(a), MatrixInput::Device(b)) => a == b,
        _ => false,
    };
    let device = shared_cuda(ordinal)?;
    let mut driver = device.lock().map_err(|_| HalError::Unavailable)?;
    let kernel = Kernel::cuda_builtin(name, vec![element; 2], element, vec![Scalar::I64; 4], ptx);
    let mut allocations = Vec::new();
    let result = (|| {
        let a = matrix_input(
            &mut driver,
            &mut allocations,
            left,
            if shared_input {
                a_len.max(b_len)
            } else {
                a_len
            },
        )?;
        let b = if shared_input {
            a
        } else {
            matrix_input(&mut driver, &mut allocations, right, b_len)?
        };
        let offsets = offsets
            .iter()
            .flat_map(|(a, b)| a.to_le_bytes().into_iter().chain(b.to_le_bytes()))
            .collect::<Vec<_>>();
        let batch = temporary(&mut driver, &mut allocations, &offsets)?;
        let output = driver.allocate(count as usize * width)?;
        if let Err(error) = driver.launch(
            &kernel,
            &[a, b],
            output,
            count,
            &[m as u64, k as u64, n as u64, batch.id],
        ) {
            driver.free(output);
            return Err(error);
        }
        Ok(output)
    })();
    for allocation in allocations {
        driver.free(allocation);
    }
    drop(driver);
    result.map(|allocation| CudaBuffer {
        driver: device,
        allocation,
    })
}

fn source_bytes(
    offsets: impl Iterator<Item = u64>,
    rows: usize,
    cols: usize,
    width: usize,
) -> Result<usize, HalError> {
    usize::try_from(offsets.max().unwrap_or(0))
        .ok()
        .and_then(|offset| {
            rows.checked_mul(cols)?
                .checked_add(offset)?
                .checked_mul(width)
        })
        .ok_or(HalError::InvalidKernel)
}

macro_rules! reduction_ptx {
    ($name:literal, $ty:literal, $reg:literal, $width:literal, $add:literal) => {
        concat!(
            ".version 6.4\n.target sm_52\n.address_size 64\n",
            ".visible .entry ",
            $name,
            "(.param .u64 src, .param .u64 out, .param .u64 count, .param .u64 input_count) {\n",
            ".reg .pred %p<3>; .reg .b32 %r<5>; .reg .b64 %d<13>; .reg .",
            $reg,
            " %x<3>;\n",
            "mov.u32 %r0, %ctaid.x; mov.u32 %r1, %ntid.x; mov.u32 %r2, %tid.x;\n",
            "mad.lo.u32 %r3, %r0, %r1, %r2; cvt.u64.u32 %d0, %r3;\n",
            "ld.param.u64 %d1, [count]; setp.ge.u64 %p0, %d0, %d1; @%p0 bra DONE;\n",
            "ld.param.u64 %d2, [src]; ld.param.u64 %d3, [out]; ld.param.u64 %d4, [input_count];\n",
            "shl.b64 %d5, %d0, 1; add.u64 %d6, %d5, 1;\n",
            "mul.lo.u64 %d7, %d5, ",
            $width,
            "; add.u64 %d7, %d2, %d7;\n",
            "ld.global.",
            $ty,
            " %x0, [%d7]; setp.ge.u64 %p1, %d6, %d4; @%p1 bra STORE;\n",
            "ld.global.",
            $ty,
            " %x1, [%d7+",
            $width,
            "]; ",
            $add,
            " %x0, %x0, %x1;\n",
            "STORE: mul.lo.u64 %d8, %d0, ",
            $width,
            "; add.u64 %d8, %d3, %d8;\n",
            "st.global.",
            $ty,
            " [%d8], %x0; DONE: ret; }\n\0"
        )
        .as_bytes()
    };
}

pub(super) fn sum(input: &[u8], count: usize, scalar: Scalar) -> Result<u64, HalError> {
    let (name, ptx) = match scalar {
        Scalar::F32 => (
            "avocet_reduce_f32",
            reduction_ptx!("avocet_reduce_f32", "f32", "f32", "4", "add.rn.f32"),
        ),
        Scalar::F64 => (
            "avocet_reduce_f64",
            reduction_ptx!("avocet_reduce_f64", "f64", "f64", "8", "add.rn.f64"),
        ),
        Scalar::I64 => (
            "avocet_reduce_i64",
            reduction_ptx!("avocet_reduce_i64", "s64", "b64", "8", "add.s64"),
        ),
        Scalar::I32 => return Err(HalError::InvalidKernel),
    };
    let width = scalar.bytes();
    if count == 0 || count > u32::MAX as usize || count.checked_mul(width) != Some(input.len()) {
        return Err(HalError::InvalidKernel);
    }
    let kernel = Kernel::cuda_builtin(name, vec![scalar], scalar, vec![Scalar::I64], ptx);
    let device = shared_cuda(0)?;
    let mut driver = device.lock().map_err(|_| HalError::Unavailable)?;
    let mut allocations = Vec::with_capacity(2);
    let result = (|| {
        let mut src = temporary(&mut driver, &mut allocations, input)?;
        let mut dst = driver.allocate(count.div_ceil(2) * width)?;
        allocations.push(dst);
        let mut remaining = count as u32;
        while remaining > 1 {
            let next = remaining.div_ceil(2);
            driver.launch(&kernel, &[src], dst, next, &[u64::from(remaining)])?;
            std::mem::swap(&mut src, &mut dst);
            remaining = next;
        }
        let mut value = [0; 8];
        driver.download(src, &mut value[..width])?;
        Ok(u64::from_le_bytes(value))
    })();
    for allocation in allocations {
        driver.free(allocation);
    }
    result
}
