use std::borrow::Cow;
use std::io;
use std::ptr::NonNull;
use std::sync::Mutex;

use avocet_ffi::dlpack::{CPU, CUDA, DataType, Device, ManagedTensor};

use crate::alloc::{alloc_typed, avocet_dup, drop_typed};
use crate::collections::list_elems_raw;
use crate::net::entry;
use crate::sys::result;

mod math;

const HOST: Device = Device { kind: CPU, id: 0 };

pub(crate) fn dtype(kind: i64) -> io::Result<DataType> {
    let (code, bits) = match kind {
        0 => (2, 32),
        1 => (2, 64),
        2 => (0, 32),
        3 => (0, 64),
        _ => return Err(invalid("tensor elements must be f32, f64, i32, or i64")),
    };
    Ok(DataType {
        code,
        bits,
        lanes: 1,
    })
}

#[derive(Clone)]
struct Shape {
    dims: Vec<i64>,
    strides: Vec<i64>,
    len: usize,
}

impl Shape {
    fn new(dims: &[i64]) -> io::Result<Self> {
        i32::try_from(dims.len()).map_err(|_| invalid("tensor rank overflow"))?;
        let mut stride = 1_i64;
        let mut strides = vec![0; dims.len()];
        for (&size, slot) in dims.iter().zip(&mut strides).rev() {
            if size < 0 {
                return Err(invalid("negative tensor dimension"));
            }
            *slot = stride;
            stride = stride
                .checked_mul(size)
                .ok_or_else(|| invalid("tensor shape overflow"))?;
        }
        let len = usize::try_from(stride).map_err(|_| invalid("tensor shape overflow"))?;
        Ok(Self {
            dims: dims.to_vec(),
            strides,
            len,
        })
    }

    fn bytes(&self, dtype: DataType) -> io::Result<usize> {
        self.len
            .checked_mul(usize::from(dtype.bits / 8))
            .filter(|&bytes| bytes <= isize::MAX as usize)
            .ok_or_else(|| invalid("tensor storage size overflow"))
    }
}

#[derive(Clone)]
struct Packed {
    words: Vec<u64>,
    bytes: usize,
}

impl Packed {
    fn zeroed(bytes: usize) -> io::Result<Self> {
        let len = bytes.div_ceil(8).max(1);
        let mut words = Vec::new();
        words.try_reserve_exact(len).map_err(io::Error::other)?;
        words.resize(len, 0);
        Ok(Self { words, bytes })
    }

    fn bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.words.as_ptr().cast(), self.bytes) }
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.words.as_mut_ptr().cast(), self.bytes) }
    }

    fn from_words(values: &[i64], dt: DataType, shape: &Shape) -> io::Result<Self> {
        let mut data = Self::zeroed(shape.bytes(dt)?)?;
        let width = usize::from(dt.bits / 8);
        for (slot, &value) in data.bytes_mut().chunks_exact_mut(width).zip(values) {
            if width == 4 {
                slot.copy_from_slice(&(value as u32).to_ne_bytes());
            } else {
                slot.copy_from_slice(&value.to_ne_bytes());
            }
        }
        Ok(data)
    }

    fn to_list(&self, dt: DataType) -> i64 {
        let width = usize::from(dt.bits / 8);
        let list = crate::collections::avocet_par_alloc_list(self.bytes / width);
        let data = unsafe { (*list.cast::<crate::collections::AvocetList>()).data };
        for (index, bytes) in self.bytes().chunks_exact(width).enumerate() {
            let value = if bytes.len() == 8 {
                i64::from_ne_bytes(bytes.try_into().unwrap())
            } else if dt.code == 0 {
                i64::from(i32::from_ne_bytes(bytes.try_into().unwrap()))
            } else {
                i64::from(u32::from_ne_bytes(bytes.try_into().unwrap()))
            };
            unsafe { data.add(index).write(value) };
        }
        list as i64
    }

    /// The caller chooses the native scalar type matching the packed layout.
    unsafe fn as_slice<T>(&self) -> &[T] {
        unsafe {
            std::slice::from_raw_parts(self.words.as_ptr().cast(), self.bytes / size_of::<T>())
        }
    }

    /// The caller chooses the native scalar type matching the packed layout.
    unsafe fn as_slice_mut<T>(&mut self) -> &mut [T] {
        unsafe {
            std::slice::from_raw_parts_mut(
                self.words.as_mut_ptr().cast(),
                self.bytes / size_of::<T>(),
            )
        }
    }
}

struct Foreign(Option<ManagedTensor>);

// SAFETY: The managed allocation was transferred to a single consumer. There
// are no concurrent Rust accesses to it, and the producer's deleter follows DLPack.
unsafe impl Send for Foreign {}

impl Foreign {
    fn managed(&self) -> &ManagedTensor {
        self.0.as_ref().expect("live managed tensor")
    }
}

impl Drop for Foreign {
    fn drop(&mut self) {
        if let Some(managed) = self.0.take() {
            crate::python::drop_tensor_with_gil(managed);
        }
    }
}

enum Storage {
    Host(Packed),
    Cuda(avocet_hal::interop::CudaBuffer),
    Foreign(Foreign),
}

impl Storage {
    fn snapshot(&self, device: Device, bytes: usize) -> io::Result<Cow<'_, Packed>> {
        if let Self::Host(host) = self {
            return Ok(Cow::Borrowed(host));
        }
        let address = self.address()?;
        let mut host = Packed::zeroed(bytes)?;
        if device.kind == CUDA {
            unsafe { avocet_hal::interop::read_cuda(device.id, address as u64, host.bytes_mut()) }
                .map_err(io::Error::other)?;
        } else if bytes != 0 {
            // The DLPack consumer owns the lease. Foreign callers are responsible
            // for synchronizing access before handing it over.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    address as *const u8,
                    host.bytes_mut().as_mut_ptr(),
                    bytes,
                )
            };
        }
        Ok(Cow::Owned(host))
    }

    fn address(&self) -> io::Result<usize> {
        match self {
            Self::Host(host) => Ok(host.words.as_ptr() as usize),
            Self::Cuda(buffer) => usize::try_from(buffer.address()).map_err(io::Error::other),
            Self::Foreign(foreign) => {
                let tensor = foreign.managed().tensor().map_err(invalid)?;
                let offset = usize::try_from(tensor.byte_offset).map_err(io::Error::other)?;
                (tensor.data as usize)
                    .checked_add(offset)
                    .ok_or_else(|| invalid("DLPack address overflow"))
            }
        }
    }
}

pub(crate) struct Tensor {
    shape: Shape,
    dtype: DataType,
    device: Device,
    storage: Mutex<Option<Storage>>,
}

impl Tensor {
    fn new(shape: Shape, dtype: DataType, device: Device, storage: Storage) -> Self {
        Self {
            shape,
            dtype,
            device,
            storage: Mutex::new(Some(storage)),
        }
    }

    pub(crate) fn import(managed: ManagedTensor, kind: i64) -> io::Result<Self> {
        let tensor = managed.tensor().map_err(invalid)?;
        let rank = usize::try_from(tensor.ndim).map_err(|_| invalid("negative DLPack rank"))?;
        if rank != 0 && tensor.shape.is_null() {
            return Err(invalid("missing DLPack shape"));
        }
        let dims = if rank == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(tensor.shape, rank) }
        };
        let shape = Shape::new(dims)?;
        let dt = dtype(kind)?;
        if tensor.dtype != dt {
            return Err(invalid("DLPack element type does not match Tensor<T>"));
        }
        if rank != 0 && !tensor.strides.is_null() && shape.len != 0 {
            let strides = unsafe { std::slice::from_raw_parts(tensor.strides, rank) };
            if strides
                .iter()
                .zip(&shape.strides)
                .zip(dims)
                .any(|((&actual, &wanted), &dim)| dim > 1 && actual != wanted)
            {
                return Err(invalid("expected a dense row-major DLPack tensor"));
            }
        }
        let device = tensor.device;
        let bytes = shape.bytes(dt)?;
        let data = tensor.data;
        let offset = usize::try_from(tensor.byte_offset).map_err(io::Error::other)?;
        let address = (data as usize)
            .checked_add(offset)
            .ok_or_else(|| invalid("DLPack address overflow"))?;
        if bytes != 0
            && (data.is_null()
                || address % usize::from(dt.bits / 8) != 0
                || address.checked_add(bytes).is_none())
        {
            return Err(invalid("invalid DLPack storage"));
        }
        Ok(Self::new(
            shape,
            dt,
            device,
            Storage::Foreign(Foreign(Some(managed))),
        ))
    }

    pub(crate) fn export(&self) -> io::Result<ManagedTensor> {
        if self.device.kind == CUDA {
            avocet_hal::interop::synchronize_cuda(self.device.id).map_err(io::Error::other)?;
        }
        let storage = self.storage.lock().unwrap().take().ok_or_else(exported)?;
        let (device, dtype) = (self.device, self.dtype);
        let shape = self.shape.dims.clone();
        let strides = self.shape.strides.clone();
        match storage {
            Storage::Foreign(mut foreign) => Ok(foreign.0.take().expect("live managed tensor")),
            mut storage => {
                // Use the mutable pointer tied to the exclusively transferred owner.
                let ptr = match &mut storage {
                    Storage::Host(host) => host.words.as_mut_ptr().cast(),
                    Storage::Cuda(buffer) => buffer.address() as *mut std::ffi::c_void,
                    _ => unreachable!(),
                };
                Ok(unsafe { ManagedTensor::dense(ptr, device, dtype, shape, strides, storage) })
            }
        }
    }

    fn to_device(&self, device: Device) -> io::Result<Self> {
        let guard = self.storage.lock().unwrap();
        let input = guard.as_ref().ok_or_else(exported)?;
        let host = input.snapshot(self.device, self.shape.bytes(self.dtype)?)?;
        let storage = if device.kind == CUDA {
            Storage::Cuda(
                avocet_hal::interop::CudaBuffer::upload_on(device.id, host.bytes())
                    .map_err(io::Error::other)?,
            )
        } else {
            Storage::Host(host.into_owned())
        };
        Ok(Self::new(self.shape.clone(), self.dtype, device, storage))
    }
}

fn upload(host: Packed, device: Device) -> io::Result<Storage> {
    if device.kind == CUDA {
        avocet_hal::interop::CudaBuffer::upload_on(device.id, host.bytes())
            .map(Storage::Cuda)
            .map_err(io::Error::other)
    } else {
        Ok(Storage::Host(host))
    }
}

fn invalid(reason: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason.into())
}

fn exported() -> io::Error {
    invalid("tensor storage was transferred to DLPack")
}

pub(crate) fn handle(tensor: Tensor) -> i64 {
    alloc_typed(tensor).as_ptr() as i64
}

/// # Safety
/// `word` must be a live typed Tensor handle borrowed for the runtime call.
pub(crate) unsafe fn borrow<'a>(word: i64) -> &'a Tensor {
    unsafe { &*(word as *const Tensor) }
}

/// # Safety
/// `ptr` must be null or an owned reference to a live Tensor allocation.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_tensor_drop(ptr: *mut u8) {
    if let Some(ptr) = NonNull::new(ptr.cast::<Tensor>()) {
        unsafe { drop_typed(ptr) };
    }
}

entry!(avocet_tensor_from_list(values: *const u8, dims: *const u8, kind: i64) {
    let value = (|| {
        let dims = unsafe { list_elems_raw(dims) };
        let values = unsafe { list_elems_raw(values) };
        let shape = Shape::new(dims)?;
        if shape.len != values.len() {
            return Err(invalid("list length does not match tensor shape"));
        }
        let dtype = dtype(kind)?;
        let host = Packed::from_words(values, dtype, &shape)?;
        Ok(Tensor::new(shape, dtype, HOST, Storage::Host(host)))
    })();
    result("from_list", value, handle) as i64
});

entry!(avocet_tensor_shape(value: i64) {
    crate::core::new_list(&unsafe { borrow(value) }.shape.dims) as i64
});

entry!(avocet_tensor_device_type(value: i64) {
    i64::from(unsafe { borrow(value) }.device.kind)
});

entry!(avocet_tensor_device_id(value: i64) {
    i64::from(unsafe { borrow(value) }.device.id)
});

entry!(avocet_tensor_to_list(value: i64) {
    let tensor = unsafe { borrow(value) };
    let list = (|| {
        let guard = tensor.storage.lock().unwrap();
        let storage = guard.as_ref().ok_or_else(exported)?;
        let host = storage.snapshot(tensor.device, tensor.shape.bytes(tensor.dtype)?)?;
        Ok(host.to_list(tensor.dtype))
    })();
    result("to_list", list, |list| list) as i64
});

entry!(avocet_tensor_to_cuda(value: i64, ordinal: i64) {
    let tensor = unsafe { borrow(value) };
    let converted = (|| {
        let id = i32::try_from(ordinal).ok().filter(|&id| id >= 0).ok_or_else(|| invalid("invalid CUDA device ordinal"))?;
        let device = Device { kind: CUDA, id };
        if device == tensor.device {
            if tensor.storage.lock().unwrap().is_none() {
                return Err(exported());
            }
            unsafe { avocet_dup(value as *mut u8) };
            Ok(value)
        } else {
            tensor.to_device(device).map(handle)
        }
    })();
    result("to_cuda", converted, |tensor| tensor) as i64
});

entry!(avocet_tensor_to_cpu(value: i64) {
    let tensor = unsafe { borrow(value) };
    let converted = if tensor.device == HOST {
        if tensor.storage.lock().unwrap().is_none() {
            Err(exported())
        } else {
            unsafe { avocet_dup(value as *mut u8) };
            Ok(value)
        }
    } else {
        tensor.to_device(HOST).map(handle)
    };
    result("to_cpu", converted, |tensor| tensor) as i64
});

entry!(avocet_tensor_add(a: i64, b: i64) {
    result("tensor.add", unsafe { math::add(borrow(a), borrow(b)) }, handle) as i64
});

entry!(avocet_tensor_matmul(a: i64, b: i64) {
    result("tensor.matmul", unsafe { math::matmul(borrow(a), borrow(b)) }, handle) as i64
});
