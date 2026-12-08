//! C ABI for backend operations. CPU kernels are registered as native callbacks.

use crate::{Backend, DeviceCaps};
use std::alloc::{Layout, alloc, dealloc};
use std::ffi::{c_char, c_void};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum HalStatus {
    Ok = 0,
    InvalidArgument = 1,
    OutOfMemory = 2,
    KernelNotFound = 3,
    DriverError = 4,
}

#[derive(Clone, Copy)]
#[repr(u32)]
pub enum CopyKind {
    HostToDevice,
    DeviceToHost,
    DeviceToDevice,
}

type Handle = u64;
pub type CpuKernel = unsafe extern "C" fn(*const *const c_void, usize) -> HalStatus;

/// A module's native callbacks, indexed by the same ordinal as its manifest.
#[repr(C)]
pub struct CpuModule {
    pub kernels: *const CpuKernel,
    pub count: usize,
}

/// Backend C ABI. Raw pointers and handles must be valid for the operation and
/// belong to the backend that produced them. Callers own host buffers and keep
/// them alive until the stream is synchronized.
#[repr(C)]
pub struct HalBackendVTable {
    pub name: *const c_char,
    pub probe: unsafe extern "C" fn(*mut DeviceCaps) -> HalStatus,
    pub alloc_dev: unsafe extern "C" fn(usize, usize, *mut Handle) -> HalStatus,
    pub free_dev: unsafe extern "C" fn(Handle, usize, usize) -> HalStatus,
    pub memcpy_async: unsafe extern "C" fn(Handle, Handle, usize, CopyKind, Handle) -> HalStatus,
    pub load_module: unsafe extern "C" fn(*const u8, usize, *mut Handle) -> HalStatus,
    pub get_kernel: unsafe extern "C" fn(Handle, usize, *mut Handle) -> HalStatus,
    pub launch_kernel: unsafe extern "C" fn(
        Handle,
        *const u32,
        *const u32,
        *const *const c_void,
        usize,
        Handle,
    ) -> HalStatus,
    pub sync_stream: extern "C" fn(Handle) -> HalStatus,
}

pub const CPU_BACKEND: HalBackendVTable = HalBackendVTable {
    name: c"cpu_simd".as_ptr(),
    probe,
    alloc_dev,
    free_dev,
    memcpy_async,
    load_module,
    get_kernel,
    launch_kernel,
    sync_stream,
};

unsafe extern "C" fn probe(out: *mut DeviceCaps) -> HalStatus {
    if out.is_null() {
        return HalStatus::InvalidArgument;
    }
    unsafe { out.write(DeviceCaps::new(Backend::Cpu)) };
    HalStatus::Ok
}

unsafe extern "C" fn alloc_dev(bytes: usize, align: usize, out: *mut Handle) -> HalStatus {
    let Ok(layout) = Layout::from_size_align(bytes.max(1), align) else {
        return HalStatus::InvalidArgument;
    };
    if out.is_null() {
        return HalStatus::InvalidArgument;
    }
    let ptr = unsafe { alloc(layout) };
    if ptr.is_null() {
        return HalStatus::OutOfMemory;
    }
    unsafe { out.write(ptr as Handle) };
    HalStatus::Ok
}

unsafe extern "C" fn free_dev(ptr: Handle, bytes: usize, align: usize) -> HalStatus {
    let Ok(layout) = Layout::from_size_align(bytes.max(1), align) else {
        return HalStatus::InvalidArgument;
    };
    if ptr == 0 {
        return HalStatus::InvalidArgument;
    }
    unsafe { dealloc(ptr as *mut u8, layout) };
    HalStatus::Ok
}

unsafe extern "C" fn memcpy_async(
    dst: Handle,
    src: Handle,
    bytes: usize,
    _kind: CopyKind,
    _stream: Handle,
) -> HalStatus {
    if bytes == 0 {
        return HalStatus::Ok;
    }
    if dst == 0 || src == 0 {
        return HalStatus::InvalidArgument;
    }
    unsafe { std::ptr::copy(src as *const u8, dst as *mut u8, bytes) };
    HalStatus::Ok
}

// The CPU descriptor and its callback array must outlive the module handle.
unsafe extern "C" fn load_module(blob: *const u8, size: usize, out: *mut Handle) -> HalStatus {
    if blob.is_null()
        || !blob.cast::<CpuModule>().is_aligned()
        || size != size_of::<CpuModule>()
        || out.is_null()
    {
        return HalStatus::InvalidArgument;
    }
    unsafe { out.write(blob as Handle) };
    HalStatus::Ok
}

unsafe extern "C" fn get_kernel(module: Handle, index: usize, out: *mut Handle) -> HalStatus {
    if module == 0 || out.is_null() {
        return HalStatus::InvalidArgument;
    }
    let module = unsafe { &*(module as *const CpuModule) };
    if index >= module.count {
        return HalStatus::KernelNotFound;
    }
    unsafe { out.write(*module.kernels.add(index) as usize as Handle) };
    HalStatus::Ok
}

unsafe extern "C" fn launch_kernel(
    kernel: Handle,
    _grid: *const u32,
    _block: *const u32,
    args: *const *const c_void,
    argc: usize,
    _stream: Handle,
) -> HalStatus {
    if kernel == 0 || (argc != 0 && args.is_null()) {
        return HalStatus::InvalidArgument;
    }
    let kernel: CpuKernel = unsafe { std::mem::transmute(kernel as usize) };
    unsafe { kernel(args, argc) }
}

extern "C" fn sync_stream(_stream: Handle) -> HalStatus {
    HalStatus::Ok
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr::null;

    #[test]
    fn cpu_vtable_runs_registered_native_kernel() {
        unsafe extern "C" fn double(args: *const *const c_void, argc: usize) -> HalStatus {
            if argc != 1 {
                return HalStatus::InvalidArgument;
            }
            let value = unsafe { (*args).cast_mut().cast::<u32>() };
            unsafe { *value *= 2 };
            HalStatus::Ok
        }

        let table = CPU_BACKEND;
        let callbacks: [CpuKernel; 1] = [double];
        let module = CpuModule {
            kernels: callbacks.as_ptr(),
            count: callbacks.len(),
        };
        let mut module_handle = 0;
        let mut kernel = 0;
        let mut dev = 0;
        let mut caps = DeviceCaps::new(Backend::Cuda);
        let input = 21u32;
        let mut output = 0u32;
        unsafe {
            assert_eq!((table.probe)(&mut caps), HalStatus::Ok);
            assert_eq!(caps.backend, Backend::Cpu);
            assert_eq!((table.alloc_dev)(4, 4, &mut dev), HalStatus::Ok);
            assert_eq!(
                (table.memcpy_async)(
                    dev,
                    (&raw const input) as Handle,
                    4,
                    CopyKind::HostToDevice,
                    0
                ),
                HalStatus::Ok
            );
            assert_eq!(
                (table.load_module)(
                    (&raw const module).cast(),
                    size_of::<CpuModule>(),
                    &mut module_handle
                ),
                HalStatus::Ok
            );
            assert_eq!(
                (table.get_kernel)(module_handle, 1, &mut kernel),
                HalStatus::KernelNotFound
            );
            assert_eq!(
                (table.get_kernel)(module_handle, 0, &mut kernel),
                HalStatus::Ok
            );
            assert_eq!(
                (table.launch_kernel)(
                    kernel,
                    null(),
                    null(),
                    [dev as *const c_void].as_ptr(),
                    1,
                    0
                ),
                HalStatus::Ok
            );
            assert_eq!(
                (table.memcpy_async)(
                    (&raw mut output) as Handle,
                    dev,
                    4,
                    CopyKind::DeviceToHost,
                    0
                ),
                HalStatus::Ok
            );
            assert_eq!((table.sync_stream)(0), HalStatus::Ok);
            assert_eq!((table.free_dev)(dev, 4, 4), HalStatus::Ok);
        }
        assert_eq!(output, 42);
    }
}
