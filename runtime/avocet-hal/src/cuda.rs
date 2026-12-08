use crate::buffer::Allocation;
use crate::dispatch::{GpuDevice, HalError, Kernel};
use crate::probe::native::open_driver;
use crate::{Backend, DeviceCaps};
use libloading::Library;
use std::collections::HashMap;
use std::ffi::{CString, c_char, c_void};
use std::ptr::null_mut;

type Raw = *mut c_void;

struct Api {
    retain: unsafe extern "system" fn(*mut Raw, i32) -> i32,
    release: unsafe extern "system" fn(i32) -> i32,
    push: unsafe extern "system" fn(Raw) -> i32,
    pop: unsafe extern "system" fn(*mut Raw) -> i32,
    alloc: unsafe extern "system" fn(*mut u64, usize) -> i32,
    free: unsafe extern "system" fn(u64) -> i32,
    h2d: unsafe extern "system" fn(u64, *const u8, usize) -> i32,
    d2h: unsafe extern "system" fn(*mut u8, u64, usize) -> i32,
    load: unsafe extern "system" fn(*mut Raw, *const u8, u32, *mut u32, *mut Raw) -> i32,
    unload: unsafe extern "system" fn(Raw) -> i32,
    lookup: unsafe extern "system" fn(*mut Raw, Raw, *const c_char) -> i32,
    launch: unsafe extern "system" fn(
        Raw,
        u32,
        u32,
        u32,
        u32,
        u32,
        u32,
        u32,
        Raw,
        *mut Raw,
        *mut Raw,
    ) -> i32,
    sync: unsafe extern "system" fn() -> i32,
}

pub(crate) struct Cuda {
    context: usize,
    device: i32,
    modules: HashMap<usize, usize>,
    functions: HashMap<(usize, String), usize>,
    api: Api,
    _library: Library,
}

impl Cuda {
    pub(crate) fn open() -> Result<Self, HalError> {
        Self::open_on(0)
    }

    pub(crate) fn open_on(ordinal: i32) -> Result<Self, HalError> {
        let name = if cfg!(windows) {
            "nvcuda.dll"
        } else {
            "libcuda.so.1"
        };
        // Driver functions and their signatures are the CUDA Driver ABI.
        unsafe {
            let library = open_driver(name).map_err(|_| HalError::Unavailable)?;
            macro_rules! load {
                ($name:literal) => {
                    *library
                        .get(concat!($name, "\0").as_bytes())
                        .map_err(|_| HalError::Unavailable)?
                };
            }
            let init: unsafe extern "system" fn(u32) -> i32 = load!("cuInit");
            let get_device: unsafe extern "system" fn(*mut i32, i32) -> i32 = load!("cuDeviceGet");
            let api = Api {
                retain: load!("cuDevicePrimaryCtxRetain"),
                release: load!("cuDevicePrimaryCtxRelease_v2"),
                push: load!("cuCtxPushCurrent_v2"),
                pop: load!("cuCtxPopCurrent_v2"),
                alloc: load!("cuMemAlloc_v2"),
                free: load!("cuMemFree_v2"),
                h2d: load!("cuMemcpyHtoD_v2"),
                d2h: load!("cuMemcpyDtoH_v2"),
                load: load!("cuModuleLoadDataEx"),
                unload: load!("cuModuleUnload"),
                lookup: load!("cuModuleGetFunction"),
                launch: load!("cuLaunchKernel"),
                sync: load!("cuCtxSynchronize"),
            };
            check(init(0))?;
            let mut device = 0;
            check(get_device(&mut device, ordinal))?;
            let mut context = null_mut();
            check((api.retain)(&mut context, device))?;
            Ok(Self {
                context: context as usize,
                device,
                modules: HashMap::new(),
                functions: HashMap::new(),
                api,
                _library: library,
            })
        }
    }

    fn current(&self) -> Result<Current, HalError> {
        unsafe { check((self.api.push)(self.context as Raw))? };
        Ok(Current(self.api.pop))
    }

    pub(crate) fn synchronize(&self) -> Result<(), HalError> {
        let _current = self.current()?;
        unsafe { check((self.api.sync)()) }
    }

    fn function(&mut self, kernel: &Kernel) -> Result<Raw, HalError> {
        let key = kernel.ptx.as_ptr() as usize;
        let function_key = (key, kernel.name.clone());
        if let Some(&function) = self.functions.get(&function_key) {
            return Ok(function as Raw);
        }
        if kernel.ptx.last() != Some(&0) {
            return Err(HalError::InvalidKernel);
        }
        let module = match self.modules.entry(key) {
            std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let mut module = null_mut();
                unsafe {
                    check((self.api.load)(
                        &mut module,
                        kernel.ptx.as_ptr(),
                        0,
                        null_mut(),
                        null_mut(),
                    ))?
                };
                *entry.insert(module as usize)
            }
        };
        let name = CString::new(kernel.name.as_str()).map_err(|_| HalError::InvalidKernel)?;
        let mut function = null_mut();
        unsafe {
            check((self.api.lookup)(
                &mut function,
                module as Raw,
                name.as_ptr(),
            ))?
        };
        self.functions.insert(function_key, function as usize);
        Ok(function)
    }
}

struct Current(unsafe extern "system" fn(*mut Raw) -> i32);

impl Drop for Current {
    fn drop(&mut self) {
        let mut context = null_mut();
        unsafe { (self.0)(&mut context) };
    }
}

fn check(status: i32) -> Result<(), HalError> {
    match status {
        0 => Ok(()),
        2 => Err(HalError::OutOfMemory),
        _ => Err(HalError::Driver(format!("CUDA driver error {status}"))),
    }
}

impl GpuDevice for Cuda {
    fn caps(&self) -> DeviceCaps {
        debug_assert_eq!(crate::device().backend, Backend::Cuda);
        *crate::device()
    }

    fn allocate(&mut self, size: usize) -> Result<Allocation, HalError> {
        let _current = self.current()?;
        let mut id = 0;
        unsafe { check((self.api.alloc)(&mut id, size))? };
        Ok(Allocation {
            id,
            shared: false,
            size,
        })
    }

    fn free(&mut self, allocation: Allocation) {
        if let Ok(_current) = self.current() {
            unsafe { (self.api.free)(allocation.id) };
        }
    }

    fn upload(&mut self, allocation: Allocation, bytes: &[u8]) -> Result<(), HalError> {
        let _current = self.current()?;
        unsafe { check((self.api.h2d)(allocation.id, bytes.as_ptr(), bytes.len())) }
    }

    fn download(&mut self, allocation: Allocation, bytes: &mut [u8]) -> Result<(), HalError> {
        let _current = self.current()?;
        unsafe {
            check((self.api.d2h)(
                bytes.as_mut_ptr(),
                allocation.id,
                bytes.len(),
            ))
        }
    }

    fn launch(
        &mut self,
        kernel: &Kernel,
        inputs: &[Allocation],
        output: Allocation,
        n: u32,
        captures: &[u64],
    ) -> Result<(), HalError> {
        let _current = self.current()?;
        let function = self.function(kernel)?;
        let mut values: Vec<_> = inputs.iter().map(|input| input.id).collect();
        values.extend([output.id, u64::from(n)]);
        values.extend_from_slice(captures);
        let mut params: Vec<_> = values
            .iter_mut()
            .map(|arg| (arg as *mut u64).cast())
            .collect();
        unsafe {
            check((self.api.launch)(
                function,
                n.div_ceil(kernel.block_size),
                1,
                1,
                kernel.block_size,
                1,
                1,
                0,
                null_mut(),
                params.as_mut_ptr(),
                null_mut(),
            ))?;
            check((self.api.sync)())
        }
    }
}

impl Drop for Cuda {
    fn drop(&mut self) {
        if let Ok(_current) = self.current() {
            for &module in self.modules.values() {
                unsafe { (self.api.unload)(module as Raw) };
            }
        }
        unsafe { (self.api.release)(self.device) };
    }
}
