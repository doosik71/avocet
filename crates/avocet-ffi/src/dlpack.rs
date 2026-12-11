//! DLPack C descriptors and ownership of a consumed managed tensor.

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::ptr::NonNull;

pub const CPU: i32 = 1;
pub const CUDA: i32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct Device {
    pub kind: i32,
    pub id: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DataType {
    pub code: u8,
    pub bits: u8,
    pub lanes: u16,
}

#[repr(C)]
pub struct Tensor {
    pub data: *mut c_void,
    pub device: Device,
    pub ndim: i32,
    pub dtype: DataType,
    pub shape: *mut i64,
    pub strides: *mut i64,
    pub byte_offset: u64,
}

#[repr(C)]
struct Legacy {
    tensor: Tensor,
    manager: *mut c_void,
    deleter: Option<unsafe extern "C" fn(*mut Legacy)>,
}

#[repr(C)]
struct Versioned {
    major: u32,
    minor: u32,
    manager: *mut c_void,
    deleter: Option<unsafe extern "C" fn(*mut Versioned)>,
    flags: u64,
    tensor: Tensor,
}

pub struct ManagedTensor {
    raw: NonNull<c_void>,
    versioned: bool,
}

impl ManagedTensor {
    /// # Safety
    /// The pointer must be exclusively transferred from the producer, name the
    /// indicated DLPack ABI, and remain valid until its deleter is called.
    pub unsafe fn from_raw(raw: NonNull<c_void>, versioned: bool) -> Self {
        Self { raw, versioned }
    }

    /// # Safety
    /// `data` must be owned or kept live by `owner` and describe a dense
    /// one-dimensional array of the indicated device, shape, and element type.
    pub unsafe fn vector<T: Send + 'static>(
        data: *mut c_void,
        device: Device,
        dtype: DataType,
        len: i64,
        owner: T,
    ) -> Self {
        unsafe { Self::dense(data, device, dtype, vec![len], vec![1], owner) }
    }

    /// # Safety
    /// The device pointer must remain valid through `owner`. The shape and
    /// element strides must be the actual dense layout, with a rank fitting i32.
    pub unsafe fn dense<T: Send + 'static>(
        data: *mut c_void,
        device: Device,
        dtype: DataType,
        shape: Vec<i64>,
        strides: Vec<i64>,
        owner: T,
    ) -> Self {
        struct Storage<T> {
            shape: Vec<i64>,
            strides: Vec<i64>,
            _owner: T,
        }
        unsafe extern "C" fn delete<T>(managed: *mut Legacy) {
            let managed = unsafe { Box::from_raw(managed) };
            drop(unsafe { Box::from_raw(managed.manager.cast::<Storage<T>>()) });
        }
        let storage = Box::leak(Box::new(Storage {
            shape,
            strides,
            _owner: owner,
        }));
        let legacy = Box::new(Legacy {
            tensor: Tensor {
                data,
                device,
                ndim: storage.shape.len() as i32,
                dtype,
                shape: if storage.shape.is_empty() {
                    std::ptr::null_mut()
                } else {
                    storage.shape.as_mut_ptr()
                },
                strides: if storage.strides.is_empty() {
                    std::ptr::null_mut()
                } else {
                    storage.strides.as_mut_ptr()
                },
                byte_offset: 0,
            },
            manager: (storage as *mut Storage<T>).cast(),
            deleter: Some(delete::<T>),
        });
        Self {
            raw: NonNull::from(Box::leak(legacy)).cast(),
            versioned: false,
        }
    }

    pub fn raw(&self) -> NonNull<c_void> {
        self.raw
    }

    pub fn versioned(&self) -> bool {
        self.versioned
    }

    pub fn into_raw(self) -> NonNull<c_void> {
        let raw = self.raw;
        std::mem::forget(self);
        raw
    }

    pub fn tensor(&self) -> Result<&Tensor, &'static str> {
        unsafe {
            if self.versioned {
                let ptr = self.raw.cast::<Versioned>().as_ptr();
                if (*ptr).major != 1 {
                    return Err("unsupported DLPack major version");
                }
                Ok(&(*ptr).tensor)
            } else {
                Ok(&self.raw.cast::<Legacy>().as_ref().tensor)
            }
        }
    }
}

impl Drop for ManagedTensor {
    fn drop(&mut self) {
        unsafe {
            if self.versioned {
                let ptr = self.raw.cast::<Versioned>().as_ptr();
                if let Some(delete) = (*ptr).deleter {
                    delete(ptr);
                }
            } else {
                let ptr = self.raw.cast::<Legacy>().as_ptr();
                if let Some(delete) = (*ptr).deleter {
                    delete(ptr);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    };

    #[test]
    fn transfers_the_original_pointer_and_deletes_once() {
        struct Count(Arc<AtomicUsize>);
        impl Drop for Count {
            fn drop(&mut self) {
                self.0.fetch_add(1, Relaxed);
            }
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let owner = (Box::new([7i64]), Count(calls.clone()));
        let address = owner.0.as_ptr().cast_mut().cast();
        let managed = unsafe {
            ManagedTensor::vector(
                address,
                Device { kind: CPU, id: 0 },
                DataType {
                    code: 0,
                    bits: 64,
                    lanes: 1,
                },
                1,
                owner,
            )
        };
        let raw = managed.into_raw();
        assert_eq!(calls.load(Relaxed), 0);
        let imported = unsafe { ManagedTensor::from_raw(raw, false) };
        assert_eq!(imported.tensor().unwrap().data, address);
        drop(imported);
        assert_eq!(calls.load(Relaxed), 1);
    }
}
