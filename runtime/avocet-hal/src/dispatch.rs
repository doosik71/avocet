use crate::buffer::{Allocation, HalBuffer, SlabPool};
use crate::trace::Invocation;
use crate::{Backend, BlobRange, DeviceCaps, embedded_sections};
use serde::Deserialize;
use std::fmt;
use std::sync::{Mutex, OnceLock};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HalError {
    Unavailable,
    OutOfMemory,
    InvalidKernel,
    Driver(String),
}

impl fmt::Display for HalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => {
                f.write_str("GPU backend or required kernel capabilities unavailable")
            }
            Self::OutOfMemory => f.write_str("GPU out of memory"),
            Self::InvalidKernel => f.write_str("invalid embedded GPU kernel or argument layout"),
            Self::Driver(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for HalError {}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
pub enum Scalar {
    I32,
    I64,
    F32,
    F64,
}

impl Scalar {
    pub fn bytes(self) -> usize {
        match self {
            Self::I32 | Self::F32 => 4,
            Self::I64 | Self::F64 => 8,
        }
    }
}

#[derive(Deserialize)]
enum Parameter {
    Buffer { elem: Scalar, writable: bool },
    Len,
    Scalar { ty: Scalar },
}

pub struct KernelLayout {
    pub inputs: Vec<Scalar>,
    pub output: Scalar,
    pub captures: Vec<Scalar>,
}

pub(crate) struct Kernel {
    pub name: String,
    module: String,
    source_span: Option<[usize; 2]>,
    pub layout: KernelLayout,
    pub block_size: u32,
    bytes_per_element: usize,
    pub ptx: &'static [u8],
    pub spirv: &'static [u8],
    pub push_size: usize,
    pub msl: Option<&'static [u8]>,
}

impl Kernel {
    #[cfg(any(windows, target_os = "linux"))]
    pub(crate) fn cuda_builtin(
        name: &str,
        inputs: Vec<Scalar>,
        output: Scalar,
        captures: Vec<Scalar>,
        ptx: &'static [u8],
    ) -> Self {
        Self {
            name: name.into(),
            module: "std".into(),
            source_span: None,
            layout: KernelLayout {
                inputs,
                output,
                captures,
            },
            block_size: 256,
            bytes_per_element: 0,
            ptx,
            spirv: &[],
            push_size: 0,
            msl: None,
        }
    }

    fn supports(&self, backend: Backend) -> bool {
        match backend {
            Backend::Cuda => !self.ptx.is_empty(),
            Backend::Vulkan => !self.spirv.is_empty(),
            Backend::Metal => self.msl.is_some(),
            Backend::Cpu => false,
        }
    }
}

pub(crate) trait GpuDevice: Send {
    fn caps(&self) -> DeviceCaps;
    fn allocate(&mut self, size: usize) -> Result<Allocation, HalError>;
    fn free(&mut self, allocation: Allocation);
    fn upload(&mut self, allocation: Allocation, bytes: &[u8]) -> Result<(), HalError>;
    fn download(&mut self, allocation: Allocation, bytes: &mut [u8]) -> Result<(), HalError>;
    fn launch(
        &mut self,
        kernel: &Kernel,
        inputs: &[Allocation],
        output: Allocation,
        n: u32,
        captures: &[u64],
    ) -> Result<(), HalError>;
}

/// Vulkan push constants and MSL constant structs align scalars to their size.
pub(crate) fn scalar_block(
    n: u32,
    types: &[Scalar],
    values: &[u64],
    size: usize,
) -> Result<Vec<u8>, HalError> {
    let mut bytes = vec![0; size];
    bytes
        .get_mut(..4)
        .ok_or(HalError::InvalidKernel)?
        .copy_from_slice(&n.to_le_bytes());
    let mut offset = 4usize;
    for (ty, val) in types.iter().zip(values) {
        let width = ty.bytes();
        offset = offset.div_ceil(width) * width;
        bytes
            .get_mut(offset..offset + width)
            .ok_or(HalError::InvalidKernel)?
            .copy_from_slice(&val.to_le_bytes()[..width]);
        offset += width;
    }
    Ok(bytes)
}

struct Session {
    driver: Box<dyn GpuDevice>,
    pool: SlabPool,
    previous: Option<(Scalar, HalBuffer)>,
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some((_, mut buffer)) = self.previous.take() {
            buffer.release(self.driver.as_mut(), &mut self.pool, false);
        }
        self.pool.clear(self.driver.as_mut());
    }
}

impl Session {
    fn execute(
        &mut self,
        kernel: &Kernel,
        mut inputs: Vec<HalBuffer>,
        n: u32,
        captures: &[u64],
        reuse_first: bool,
        mut trace: Option<&mut Invocation>,
    ) -> Result<Vec<u8>, HalError> {
        let mut output = HalBuffer::output(n as usize * kernel.layout.output.bytes());
        let driver = self.driver.as_mut();
        if let Some((ty, mut previous)) = self.previous.take() {
            if let Some(input) =
                inputs
                    .iter_mut()
                    .zip(&kernel.layout.inputs)
                    .find_map(|(input, &expected)| {
                        (expected == ty && input.host_bytes() == previous.host_bytes())
                            .then_some(input)
                    })
            {
                std::mem::swap(&mut previous, input);
            }
            previous.release(driver, &mut self.pool, true);
        }
        let result = (|| {
            if let Some(trace) = trace.as_deref_mut() {
                trace.record_input_uploads();
            }
            let mut device_inputs = Vec::with_capacity(inputs.len());
            for (index, (input, elem)) in inputs.iter_mut().zip(&kernel.layout.inputs).enumerate() {
                let already_uploaded = input.is_uploaded();
                let uploaded = input.upload(driver, &mut self.pool)?;
                if let Some(trace) = trace
                    .as_deref_mut()
                    .filter(|_| !uploaded.shared && !already_uploaded)
                {
                    trace.upload_input(index, n as usize * elem.bytes());
                }
                device_inputs.push(uploaded);
            }
            let reuse = reuse_first && kernel.layout.inputs.first() == Some(&kernel.layout.output);
            let destination = if reuse {
                device_inputs[0]
            } else {
                output.allocate(driver, &mut self.pool)?
            };
            driver.launch(kernel, &device_inputs, destination, n, captures)?;
            output.device_wrote(destination);
            output.download(driver, destination)?;
            if let Some(trace) = trace.filter(|_| !destination.shared) {
                trace.transfer(0, n as usize * kernel.layout.output.bytes());
            }
            if reuse {
                let allocation = inputs[0]
                    .take_allocation()
                    .expect("reused input allocation");
                output.adopt_allocation(allocation);
            }
            Ok(())
        })();
        // A failed launch or transfer may invalidate device allocations. Never
        // return them to the pool, and leave the caller's input lists untouched.
        for input in &mut inputs {
            input.release(driver, &mut self.pool, result.is_ok());
        }
        if result.is_ok()
            && output
                .host_bytes()
                .is_some_and(|bytes| bytes.len() <= 64 * 1024 * 1024)
        {
            let bytes = output.host_bytes().expect("downloaded output").to_vec();
            self.previous = Some((kernel.layout.output, output));
            Ok(bytes)
        } else {
            output.release(driver, &mut self.pool, result.is_ok());
            result.map(|()| output.into_host())
        }
    }
}

#[derive(Deserialize)]
struct Manifest {
    version: u32,
    #[serde(default)]
    strict_gpu: bool,
    modules: Vec<Module>,
}

#[derive(Deserialize)]
struct Module {
    name: String,
    ptx: BlobRange,
    msl: Option<BlobRange>,
    kernels: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    name: String,
    parameters: Vec<Parameter>,
    block_size: u32,
    bytes_per_element: usize,
    spirv: BlobRange,
    spirv_push_constant_size: usize,
    metal: bool,
    #[serde(default)]
    source_span: Option<[usize; 2]>,
}

struct EmbeddedProgram {
    strict_gpu: bool,
    kernels: Vec<Kernel>,
}

fn program() -> Option<&'static EmbeddedProgram> {
    static PROGRAM: OnceLock<Option<EmbeddedProgram>> = OnceLock::new();
    let [manifest, ptx, spirv, msl] = *embedded_sections()?;
    PROGRAM
        .get_or_init(|| parse_manifest(manifest, [ptx, spirv, msl]))
        .as_ref()
}

fn parse_manifest(
    manifest: &[u8],
    [ptx, spirv, msl]: [&'static [u8]; 3],
) -> Option<EmbeddedProgram> {
    let manifest: Manifest = serde_json::from_slice(manifest).ok()?;
    if manifest.version != 1 {
        return None;
    }
    let mut output = Vec::new();
    for module in manifest.modules {
        let ptx = module.ptx.get(ptx)?;
        let msl = module.msl.and_then(|range| range.get(msl));
        for entry in module.kernels {
            let mut params = entry.parameters.into_iter().peekable();
            let mut inputs = Vec::new();
            while let Some(Parameter::Buffer {
                elem,
                writable: false,
            }) = params.peek()
            {
                inputs.push(*elem);
                params.next();
            }
            let Some(Parameter::Buffer {
                elem,
                writable: true,
            }) = params.next()
            else {
                return None;
            };
            if !(1..=2).contains(&inputs.len())
                || !matches!(params.next(), Some(Parameter::Len))
                || entry.block_size == 0
            {
                return None;
            }
            let captures = params
                .map(|param| match param {
                    Parameter::Scalar { ty } => Some(ty),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()?;
            output.push(Kernel {
                name: entry.name,
                module: module.name.clone(),
                source_span: entry.source_span,
                layout: KernelLayout {
                    inputs,
                    output: elem,
                    captures,
                },
                block_size: entry.block_size,
                bytes_per_element: entry.bytes_per_element,
                ptx,
                spirv: entry.spirv.get(spirv)?,
                push_size: entry.spirv_push_constant_size,
                msl: if entry.metal { msl } else { None },
            });
        }
    }
    Some(EmbeddedProgram {
        strict_gpu: manifest.strict_gpu,
        kernels: output,
    })
}

pub fn kernel_layout(id: usize) -> Option<&'static KernelLayout> {
    Some(&program()?.kernels.get(id)?.layout)
}

pub fn strict_gpu() -> bool {
    program().is_some_and(|program| program.strict_gpu)
}

pub fn trace_dispatch(id: usize) -> Option<Invocation> {
    if !crate::trace::enabled() {
        return None;
    }
    let kernel = program()?.kernels.get(id)?;
    Invocation::new("dispatch", &kernel.module, &kernel.name, kernel.source_span)
}

/// Returns `Ok(None)` when the policy selects the CPU. A caller may fall back
/// on errors because dispatch never mutates the original host lists.
pub fn dispatch(
    id: usize,
    n: usize,
    captures: &[u64],
    reuse_first: bool,
    pack_inputs: impl FnOnce(&KernelLayout) -> Vec<HalBuffer>,
) -> Result<Option<Vec<u8>>, HalError> {
    dispatch_traced(id, n, captures, reuse_first, None, pack_inputs)
}

pub fn dispatch_traced(
    id: usize,
    n: usize,
    captures: &[u64],
    reuse_first: bool,
    mut trace: Option<&mut Invocation>,
    pack_inputs: impl FnOnce(&KernelLayout) -> Vec<HalBuffer>,
) -> Result<Option<Vec<u8>>, HalError> {
    if n == 0 {
        if let Some(trace) = trace {
            trace.cpu("empty_input");
        }
        return Ok(None);
    }
    let kernel = program()
        .and_then(|program| program.kernels.get(id))
        .ok_or(HalError::InvalidKernel)?;
    let caps = crate::device();
    if let Some(trace) = trace.as_deref_mut() {
        trace.describe(caps.backend, n);
    }
    if !strict_gpu() && (caps.backend == Backend::Cpu || !profitable(caps, kernel, n)) {
        if let Some(trace) = trace {
            trace.cpu(if caps.backend == Backend::Cpu {
                "no_selected_gpu"
            } else {
                "below_transfer_threshold"
            });
        }
        return Ok(None);
    }
    let n = u32::try_from(n).map_err(|_| HalError::InvalidKernel)?;
    if kernel.layout.captures.len() != captures.len() {
        return Err(HalError::InvalidKernel);
    }
    static SESSION: OnceLock<Mutex<Option<Session>>> = OnceLock::new();
    let mut session = SESSION
        .get_or_init(|| Mutex::new(None))
        .lock()
        .map_err(|_| HalError::Unavailable)?;
    if session.is_none() {
        let driver = open(caps.backend)?;
        *session = Some(Session {
            driver,
            pool: SlabPool::default(),
            previous: None,
        });
    }
    let active = session.as_mut().expect("session initialized");
    let actual_caps = active.driver.caps();
    if (actual_caps.max_threads_per_block != 0
        && actual_caps.max_threads_per_block < kernel.block_size)
        || !kernel.supports(actual_caps.backend)
    {
        return Err(HalError::Unavailable);
    }
    if !strict_gpu() && !profitable(&actual_caps, kernel, n as usize) {
        if let Some(trace) = trace {
            trace.cpu("below_transfer_threshold");
        }
        return Ok(None);
    }
    let inputs = pack_inputs(&kernel.layout);
    if inputs.len() != kernel.layout.inputs.len()
        || inputs.iter().zip(&kernel.layout.inputs).any(|(buf, elem)| {
            buf.host_bytes()
                .is_none_or(|bytes| bytes.len() != n as usize * elem.bytes())
        })
    {
        return Err(HalError::InvalidKernel);
    }
    let result = active.execute(kernel, inputs, n, captures, reuse_first, trace);
    if matches!(result, Err(HalError::Driver(_))) {
        *session = None;
    }
    result.map(Some)
}

fn profitable(caps: &DeviceCaps, kernel: &Kernel, n: usize) -> bool {
    let threshold = if caps.unified_memory != 0 {
        16 * 1024
    } else {
        64 * 1024
    };
    n.saturating_mul(kernel.bytes_per_element) >= threshold
}

fn open(backend: Backend) -> Result<Box<dyn GpuDevice>, HalError> {
    match backend {
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        Backend::Cuda => Ok(Box::new(crate::cuda::Cuda::open()?)),
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        Backend::Vulkan => Ok(Box::new(crate::vulkan::Vulkan::open()?)),
        #[cfg(target_os = "macos")]
        Backend::Metal => Ok(Box::new(crate::metal::Metal::open()?)),
        _ => Err(HalError::Unavailable),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        #[test]
        fn embedded_kernel_ranges_are_validated(
            offset in prop_oneof![0usize..24, Just(usize::MAX)],
            size in prop_oneof![0usize..24, Just(usize::MAX)],
            block_size in 0u32..4,
            version in 0u32..3,
        ) {
            static SPIRV: [u8; 16] = [0; 16];
            let manifest = serde_json::json!({
                "version": version,
                "modules": [{
                    "name": "test",
                    "ptx": {"offset": 0, "size": 0},
                    "msl": null,
                    "kernels": [{
                        "name": "map",
                        "parameters": [{"Buffer": {"elem": "F32", "writable": false}},
                                       {"Buffer": {"elem": "F32", "writable": true}},
                                       "Len"],
                        "block_size": block_size,
                        "bytes_per_element": 8,
                        "spirv": {"offset": offset, "size": size},
                        "spirv_push_constant_size": 4,
                        "metal": false
                    }]
                }]
            });
            let parsed = parse_manifest(&serde_json::to_vec(&manifest).unwrap(), [&[], &SPIRV, &[]]);
            let in_bounds = offset.checked_add(size).is_some_and(|end| end <= SPIRV.len());
            prop_assert_eq!(parsed.is_some(), version == 1 && block_size != 0 && in_bounds);
        }
    }
    use crate::Residency;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct Counters {
        allocated: AtomicUsize,
        freed: AtomicUsize,
        reused: AtomicUsize,
        uploads: AtomicUsize,
    }

    struct Fake {
        buffers: HashMap<u64, Vec<u8>>,
        counters: Arc<Counters>,
        limit: usize,
        shared: bool,
    }

    impl GpuDevice for Fake {
        fn caps(&self) -> DeviceCaps {
            DeviceCaps::new(Backend::Vulkan)
        }
        fn allocate(&mut self, size: usize) -> Result<Allocation, HalError> {
            if self.buffers.len() == self.limit {
                return Err(HalError::OutOfMemory);
            }
            let id = self.counters.allocated.fetch_add(1, Ordering::Relaxed) as u64 + 1;
            self.buffers.insert(id, vec![0; size]);
            Ok(Allocation {
                id,
                shared: self.shared,
                size,
            })
        }
        fn free(&mut self, allocation: Allocation) {
            assert!(self.buffers.remove(&allocation.id).is_some());
            self.counters.freed.fetch_add(1, Ordering::Relaxed);
        }
        fn upload(&mut self, allocation: Allocation, bytes: &[u8]) -> Result<(), HalError> {
            self.counters.uploads.fetch_add(1, Ordering::Relaxed);
            self.buffers.get_mut(&allocation.id).unwrap()[..bytes.len()].copy_from_slice(bytes);
            Ok(())
        }
        fn download(&mut self, allocation: Allocation, bytes: &mut [u8]) -> Result<(), HalError> {
            bytes.copy_from_slice(&self.buffers[&allocation.id][..bytes.len()]);
            Ok(())
        }
        fn launch(
            &mut self,
            _kernel: &Kernel,
            inputs: &[Allocation],
            output: Allocation,
            _: u32,
            _: &[u64],
        ) -> Result<(), HalError> {
            if inputs[0].id == output.id {
                self.counters.reused.fetch_add(1, Ordering::Relaxed);
            }
            let value = self.buffers[&inputs[0].id][0];
            self.buffers.get_mut(&output.id).unwrap()[0] = value * 2;
            Ok(())
        }
    }

    fn kernel() -> Kernel {
        Kernel {
            name: "double".into(),
            module: "test".into(),
            source_span: None,
            layout: KernelLayout {
                inputs: vec![Scalar::F32],
                output: Scalar::F32,
                captures: Vec::new(),
            },
            block_size: 256,
            bytes_per_element: 8,
            ptx: &[],
            spirv: &[],
            push_size: 8,
            msl: None,
        }
    }

    #[test]
    fn route_changes_at_discrete_and_unified_thresholds() {
        let kernel = kernel();
        let caps = DeviceCaps::new(Backend::Vulkan);
        let unified = DeviceCaps {
            unified_memory: 1,
            ..caps
        };
        assert!(!profitable(&caps, &kernel, 8_191));
        assert!(profitable(&caps, &kernel, 8_192));
        assert!(!profitable(&unified, &kernel, 2_047));
        assert!(profitable(&unified, &kernel, 2_048));
    }

    #[test]
    fn unique_input_reuses_device_storage_and_oom_preserves_host_input() {
        let counters = Arc::new(Counters::default());
        let mut session = Session {
            driver: Box::new(Fake {
                buffers: HashMap::new(),
                counters: counters.clone(),
                limit: 1,
                shared: false,
            }),
            pool: SlabPool::default(),
            previous: None,
        };
        let original = vec![21, 0, 0, 0];
        let inputs = || vec![HalBuffer::from_host(original.clone())];
        assert_eq!(
            session.execute(&kernel(), inputs(), 1, &[], false, None),
            Err(HalError::OutOfMemory)
        );
        assert_eq!(counters.freed.load(Ordering::Relaxed), 1);
        for _ in 0..2 {
            assert_eq!(
                session
                    .execute(&kernel(), inputs(), 1, &[], true, None)
                    .unwrap(),
                [42, 0, 0, 0]
            );
        }
        assert_eq!(original, [21, 0, 0, 0]);
        assert_eq!(counters.allocated.load(Ordering::Relaxed), 2);
        assert_eq!(counters.reused.load(Ordering::Relaxed), 2);
        drop(session);
        assert_eq!(counters.freed.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn residency_transitions_track_latest_copy() {
        for shared in [false, true] {
            let mut driver = Fake {
                buffers: HashMap::new(),
                counters: Arc::new(Counters::default()),
                limit: 1,
                shared,
            };
            let mut pool = SlabPool::default();
            let mut buf = HalBuffer::from_host(vec![4]);
            assert_eq!(buf.residency(), Residency::HostOnly);
            let allocation = buf.upload(&mut driver, &mut pool).unwrap();
            assert_eq!(
                buf.residency(),
                if shared {
                    Residency::Unified
                } else {
                    Residency::Synced
                }
            );
            if !shared {
                buf.host_bytes_mut().unwrap()[0] = 5;
                assert_eq!(buf.residency(), Residency::HostOnly);
                buf.upload(&mut driver, &mut pool).unwrap();
                assert_eq!(driver.buffers[&allocation.id][0], 5);
            }
            driver.buffers.get_mut(&allocation.id).unwrap()[0] = 6;
            buf.device_wrote(allocation);
            assert_eq!(
                buf.residency(),
                if shared {
                    Residency::Unified
                } else {
                    Residency::DeviceOnly
                }
            );
            assert!(buf.host_bytes().is_none());
            buf.download(&mut driver, allocation).unwrap();
            buf.release(&mut driver, &mut pool, false);
            assert_eq!(buf.into_host(), [6]);
        }
    }

    #[test]
    fn consecutive_kernels_reuse_living_device_output_only_for_matching_input() {
        let counters = Arc::new(Counters::default());
        let mut session = Session {
            driver: Box::new(Fake {
                buffers: HashMap::new(),
                counters: counters.clone(),
                limit: 2,
                shared: false,
            }),
            pool: SlabPool::default(),
            previous: None,
        };
        for (input, output, uploads) in [(7, 14, 1), (14, 28, 1), (3, 6, 2)] {
            assert_eq!(
                session
                    .execute(
                        &kernel(),
                        vec![HalBuffer::from_host(vec![input, 0, 0, 0])],
                        1,
                        &[],
                        true,
                        None
                    )
                    .unwrap(),
                [output, 0, 0, 0],
            );
            assert_eq!(counters.uploads.load(Ordering::Relaxed), uploads);
        }
        drop(session);
        assert_eq!(
            counters.allocated.load(Ordering::Relaxed),
            counters.freed.load(Ordering::Relaxed)
        );
    }
}
