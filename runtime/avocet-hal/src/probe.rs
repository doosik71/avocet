use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Backend {
    Cpu,
    Cuda,
    Metal,
    Vulkan,
}

impl Backend {
    pub fn name(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Cuda => "cuda",
            Self::Metal => "metal",
            Self::Vulkan => "vulkan",
        }
    }
}

/// A zero capability denotes a value the probe did not report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DeviceCaps {
    pub backend: Backend,
    pub unified_memory: u32,
    pub memory_bytes: u64,
    pub max_threads_per_block: u32,
    pub compute_major: u32,
    pub compute_minor: u32,
}

impl DeviceCaps {
    pub(crate) const fn new(backend: Backend) -> Self {
        Self {
            backend,
            unified_memory: 0,
            memory_bytes: 0,
            max_threads_per_block: 0,
            compute_major: 0,
            compute_minor: 0,
        }
    }
}

/// Probes once per process. Drivers are loaded only for the duration of probing.
pub fn device() -> &'static DeviceCaps {
    static DEVICE: OnceLock<DeviceCaps> = OnceLock::new();
    DEVICE.get_or_init(|| select(std::env::var("AVOCET_BACKEND").ok().as_deref(), probe))
}

fn select(
    requested: Option<&str>,
    mut probe: impl FnMut(Backend) -> Option<DeviceCaps>,
) -> DeviceCaps {
    let candidates: &[Backend] = match requested {
        Some("cpu") => &[],
        Some("cuda") => &[Backend::Cuda],
        Some("metal") => &[Backend::Metal],
        Some("vulkan") => &[Backend::Vulkan],
        _ => &[Backend::Cuda, Backend::Metal, Backend::Vulkan],
    };
    candidates
        .iter()
        .find_map(|&backend| probe(backend))
        .unwrap_or_else(|| DeviceCaps::new(Backend::Cpu))
}

fn probe(backend: Backend) -> Option<DeviceCaps> {
    match backend {
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        Backend::Cuda => native::cuda(),
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        Backend::Vulkan => crate::vulkan::Vulkan::probe(),
        #[cfg(target_os = "macos")]
        Backend::Metal => native::metal(),
        _ => None,
    }
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
pub(crate) mod native {
    use super::{Backend, DeviceCaps};
    use libloading::Library;
    #[cfg(target_os = "macos")]
    use std::ffi::c_void;

    #[cfg(windows)]
    pub(crate) unsafe fn open_driver(name: &str) -> Result<Library, libloading::Error> {
        use libloading::os::windows::{LOAD_LIBRARY_SEARCH_SYSTEM32, Library as SystemLibrary};
        unsafe {
            SystemLibrary::load_with_flags(name, LOAD_LIBRARY_SEARCH_SYSTEM32).map(Into::into)
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) unsafe fn open_driver(name: &str) -> Result<Library, libloading::Error> {
        unsafe { Library::new(name) }
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    pub(super) fn cuda() -> Option<DeviceCaps> {
        let name = if cfg!(windows) {
            "nvcuda.dll"
        } else {
            "libcuda.so.1"
        };
        // SAFETY: CUDA's documented driver library and symbol signatures.
        unsafe {
            let driver = open_driver(name).ok()?;
            let init = driver
                .get::<unsafe extern "system" fn(u32) -> i32>(b"cuInit")
                .ok()?;
            let get = driver
                .get::<unsafe extern "system" fn(*mut i32, i32) -> i32>(b"cuDeviceGet")
                .ok()?;
            let attr = driver
                .get::<unsafe extern "system" fn(*mut i32, i32, i32) -> i32>(
                    b"cuDeviceGetAttribute",
                )
                .ok()?;
            let memory = driver
                .get::<unsafe extern "system" fn(*mut usize, i32) -> i32>(b"cuDeviceTotalMem_v2")
                .ok()?;
            let mut dev = 0;
            if init(0) != 0 || get(&mut dev, 0) != 0 {
                return None;
            }
            let attribute = |id| {
                let mut value = 0;
                if attr(&mut value, id, dev) == 0 {
                    value.max(0) as u32
                } else {
                    0
                }
            };
            let mut bytes = 0;
            let _ = memory(&mut bytes, dev);
            Some(DeviceCaps {
                backend: Backend::Cuda,
                unified_memory: attribute(18), // CU_DEVICE_ATTRIBUTE_INTEGRATED
                memory_bytes: bytes as u64,
                max_threads_per_block: attribute(1),
                compute_major: attribute(75),
                compute_minor: attribute(76),
            })
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) fn metal() -> Option<DeviceCaps> {
        // SAFETY: use the Metal framework's device constructor and release its
        // owning reference through the Objective-C runtime before unloading.
        unsafe {
            let metal = Library::new("/System/Library/Frameworks/Metal.framework/Metal").ok()?;
            let objc = Library::new("/usr/lib/libobjc.A.dylib").ok()?;
            let create = metal
                .get::<unsafe extern "C" fn() -> *mut c_void>(b"MTLCreateSystemDefaultDevice")
                .ok()?;
            let release = objc
                .get::<unsafe extern "C" fn(*mut c_void)>(b"objc_release")
                .ok()?;
            let dev = create();
            if dev.is_null() {
                return None;
            }
            release(dev);
            Some(DeviceCaps {
                unified_memory: u32::from(cfg!(target_arch = "aarch64")),
                ..DeviceCaps::new(Backend::Metal)
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probes_in_order_and_falls_back_when_requested_driver_is_missing() {
        let mut visited = Vec::new();
        let selected = select(None, |b| {
            visited.push(b);
            (b == Backend::Vulkan).then(|| DeviceCaps::new(b))
        });
        assert_eq!(selected.backend, Backend::Vulkan);
        assert_eq!(visited, [Backend::Cuda, Backend::Metal, Backend::Vulkan]);
        assert_eq!(select(Some("cuda"), |_| None).backend, Backend::Cpu);
        assert_eq!(
            select(Some("cpu"), |_| panic!("driver probe")).backend,
            Backend::Cpu
        );
    }
}
