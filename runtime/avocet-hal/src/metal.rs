use crate::buffer::Allocation;
use crate::dispatch::{GpuDevice, HalError, Kernel, scalar_block};
use crate::{Backend, DeviceCaps};
use libloading::Library;
use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_void};
use std::ptr::null_mut;

type Id = *mut c_void;

#[repr(C)]
struct Size {
    width: usize,
    height: usize,
    depth: usize,
}

macro_rules! send {
    ($objc:expr, $receiver:expr, $name:literal, $ret:ty $(; $value:expr, $ty:ty)*) => {{
        // Objective-C messages use the ABI of the method's declared signature.
        let send: unsafe extern "C" fn(Id, Id $(, $ty)*) -> $ret =
            std::mem::transmute($objc.message);
        let selector = ($objc.selector)(concat!($name, "\0").as_ptr().cast());
        send($receiver, selector $(, $value)*)
    }};
}

struct Objc {
    message: unsafe extern "C" fn(),
    class: unsafe extern "C" fn(*const c_char) -> Id,
    selector: unsafe extern "C" fn(*const c_char) -> Id,
    release: unsafe extern "C" fn(Id),
    pool_push: unsafe extern "C" fn() -> Id,
    pool_pop: unsafe extern "C" fn(Id),
    _library: Library,
}

impl Objc {
    fn load() -> Result<Self, HalError> {
        unsafe {
            let library =
                Library::new("/usr/lib/libobjc.A.dylib").map_err(|_| HalError::Unavailable)?;
            macro_rules! load {
                ($name:literal) => {
                    *library
                        .get(concat!($name, "\0").as_bytes())
                        .map_err(|_| HalError::Unavailable)?
                };
            }
            Ok(Self {
                message: load!("objc_msgSend"),
                class: load!("objc_getClass"),
                selector: load!("sel_registerName"),
                release: load!("objc_release"),
                pool_push: load!("objc_autoreleasePoolPush"),
                pool_pop: load!("objc_autoreleasePoolPop"),
                _library: library,
            })
        }
    }

    fn pool(&self) -> Release {
        Release(unsafe { (self.pool_push)() } as usize, self.pool_pop)
    }

    fn owned(&self, ptr: Id) -> Release {
        Release(ptr as usize, self.release)
    }

    fn string(&self, bytes: &[u8]) -> Result<Id, HalError> {
        let text = CString::new(bytes).map_err(|_| HalError::InvalidKernel)?;
        unsafe {
            let class = (self.class)(c"NSString".as_ptr());
            let value =
                send!(self, class, "stringWithUTF8String:", Id; text.as_ptr(), *const c_char);
            if value.is_null() {
                Err(HalError::InvalidKernel)
            } else {
                Ok(value)
            }
        }
    }

    fn error(&self, err: Id, fallback: &str) -> HalError {
        unsafe {
            if err.is_null() {
                return HalError::Driver(fallback.into());
            }
            let domain = send!(self, err, "domain", Id);
            let domain = send!(self, domain, "UTF8String", *const c_char);
            let code = send!(self, err, "code", isize);
            if !domain.is_null()
                && CStr::from_ptr(domain) == c"MTLCommandBufferErrorDomain"
                && code == 8
            {
                return HalError::OutOfMemory;
            }
            let description = send!(self, err, "localizedDescription", Id);
            let message = send!(self, description, "UTF8String", *const c_char);
            if message.is_null() {
                HalError::Driver(fallback.into())
            } else {
                HalError::Driver(format!(
                    "Metal: {}",
                    CStr::from_ptr(message).to_string_lossy()
                ))
            }
        }
    }
}

struct Release(usize, unsafe extern "C" fn(Id));

impl Release {
    fn get(&self) -> Id {
        self.0 as Id
    }
}

impl Drop for Release {
    fn drop(&mut self) {
        if self.0 != 0 {
            unsafe { (self.1)(self.get()) };
        }
    }
}

pub(crate) struct Metal {
    buffers: HashMap<u64, Release>,
    pipelines: HashMap<(usize, String), Release>,
    libraries: HashMap<usize, Release>,
    queue: Release,
    device: Release,
    objc: Objc,
    _framework: Library,
}

impl Metal {
    pub(crate) fn open() -> Result<Self, HalError> {
        unsafe {
            let framework = Library::new("/System/Library/Frameworks/Metal.framework/Metal")
                .map_err(|_| HalError::Unavailable)?;
            let objc = Objc::load()?;
            let _pool = objc.pool();
            let create = framework
                .get::<unsafe extern "C" fn() -> Id>(b"MTLCreateSystemDefaultDevice")
                .map_err(|_| HalError::Unavailable)?;
            let device = objc.owned(create());
            if device.get().is_null() {
                return Err(HalError::Unavailable);
            }
            let queue = objc.owned(send!(objc, device.get(), "newCommandQueue", Id));
            if queue.get().is_null() {
                return Err(HalError::Unavailable);
            }
            Ok(Self {
                buffers: HashMap::new(),
                pipelines: HashMap::new(),
                libraries: HashMap::new(),
                queue,
                device,
                objc,
                _framework: framework,
            })
        }
    }

    fn pipeline(&mut self, kernel: &Kernel) -> Result<Id, HalError> {
        let msl = kernel.msl.ok_or(HalError::Unavailable)?;
        let key = msl.as_ptr() as usize;
        let name_key = (key, kernel.name.clone());
        if let Some(pipeline) = self.pipelines.get(&name_key) {
            return Ok(pipeline.get());
        }
        let objc = &self.objc;
        unsafe {
            let mut err: Id = null_mut();
            let library = match self.libraries.entry(key) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let class = (objc.class)(c"MTLCompileOptions".as_ptr());
                    let options = objc.owned(send!(objc, class, "new", Id));
                    send!(objc, options.get(), "setFastMathEnabled:", (); 0, i8);
                    let source = objc.string(msl)?;
                    let library = send!(objc, self.device.get(), "newLibraryWithSource:options:error:", Id;
                        source, Id; options.get(), Id; &mut err, *mut Id);
                    if library.is_null() {
                        return Err(objc.error(err, "Metal shader compilation failed"));
                    }
                    entry.insert(objc.owned(library))
                }
            };
            let name = objc.string(kernel.name.as_bytes())?;
            let function =
                objc.owned(send!(objc, library.get(), "newFunctionWithName:", Id; name, Id));
            if function.get().is_null() {
                return Err(HalError::InvalidKernel);
            }
            let pipeline = send!(objc, self.device.get(), "newComputePipelineStateWithFunction:error:", Id;
                function.get(), Id; &mut err, *mut Id);
            if pipeline.is_null() {
                return Err(objc.error(err, "Metal pipeline creation failed"));
            }
            Ok(self
                .pipelines
                .entry(name_key)
                .or_insert_with(|| objc.owned(pipeline))
                .get())
        }
    }

    fn contents(&self, allocation: Allocation) -> Result<*mut u8, HalError> {
        let ptr = unsafe {
            send!(
                self.objc,
                self.buffers[&allocation.id].get(),
                "contents",
                *mut u8
            )
        };
        if ptr.is_null() {
            Err(HalError::Unavailable)
        } else {
            Ok(ptr)
        }
    }
}

impl GpuDevice for Metal {
    fn caps(&self) -> DeviceCaps {
        DeviceCaps {
            unified_memory: u32::from(cfg!(target_arch = "aarch64")),
            ..DeviceCaps::new(Backend::Metal)
        }
    }

    fn allocate(&mut self, size: usize) -> Result<Allocation, HalError> {
        let objc = &self.objc;
        let _pool = objc.pool();
        let ptr = unsafe {
            send!(objc, self.device.get(), "newBufferWithLength:options:", Id; size, usize; 0, usize)
        };
        if ptr.is_null() {
            return Err(HalError::OutOfMemory);
        }
        let id = ptr as u64;
        self.buffers.insert(id, objc.owned(ptr));
        Ok(Allocation {
            id,
            shared: self.caps().unified_memory != 0,
            size,
        })
    }

    fn free(&mut self, allocation: Allocation) {
        self.buffers.remove(&allocation.id);
    }

    fn upload(&mut self, allocation: Allocation, bytes: &[u8]) -> Result<(), HalError> {
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.contents(allocation)?, bytes.len())
        };
        Ok(())
    }

    fn download(&mut self, allocation: Allocation, bytes: &mut [u8]) -> Result<(), HalError> {
        unsafe {
            std::ptr::copy_nonoverlapping(
                self.contents(allocation)?,
                bytes.as_mut_ptr(),
                bytes.len(),
            )
        };
        Ok(())
    }

    fn launch(
        &mut self,
        kernel: &Kernel,
        inputs: &[Allocation],
        output: Allocation,
        n: u32,
        captures: &[u64],
    ) -> Result<(), HalError> {
        let _pool = self.objc.pool();
        let pipeline = self.pipeline(kernel)?;
        let objc = &self.objc;
        let params = scalar_block(n, &kernel.layout.captures, captures, kernel.push_size)?;
        unsafe {
            let max_threads = send!(objc, pipeline, "maxTotalThreadsPerThreadgroup", usize);
            if kernel.block_size as usize > max_threads {
                return Err(HalError::Unavailable);
            }
            let cmd = send!(objc, self.queue.get(), "commandBuffer", Id);
            let encoder = send!(objc, cmd, "computeCommandEncoder", Id);
            if encoder.is_null() {
                return Err(HalError::Unavailable);
            }
            send!(objc, encoder, "setComputePipelineState:", (); pipeline, Id);
            for (i, allocation) in inputs.iter().chain([&output]).enumerate() {
                let buffer = self.buffers[&allocation.id].get();
                send!(objc, encoder, "setBuffer:offset:atIndex:", (); buffer, Id; 0, usize; i, usize);
            }
            send!(objc, encoder, "setBytes:length:atIndex:", (); params.as_ptr(), *const u8;
                params.len(), usize; inputs.len() + 1, usize);
            let groups = Size {
                width: n.div_ceil(kernel.block_size) as usize,
                height: 1,
                depth: 1,
            };
            let block = Size {
                width: kernel.block_size as usize,
                height: 1,
                depth: 1,
            };
            send!(objc, encoder, "dispatchThreadgroups:threadsPerThreadgroup:", (); groups, Size; block, Size);
            send!(objc, encoder, "endEncoding", ());
            send!(objc, cmd, "commit", ());
            send!(objc, cmd, "waitUntilCompleted", ());
            if send!(objc, cmd, "status", usize) == 4 {
                Ok(())
            } else {
                Err(objc.error(send!(objc, cmd, "error", Id), "Metal dispatch failed"))
            }
        }
    }
}
