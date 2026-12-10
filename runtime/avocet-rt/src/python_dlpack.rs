//! CPython capsule transport for DLPack, with CUDA primary-context ownership.

use super::*;
use avocet_ffi::dlpack::{CPU, CUDA, DataType, Device, ManagedTensor};
use avocet_hal::{Backend, HalError, interop, trace::Invocation};
use std::ptr::NonNull;

const LEGACY: &CStr = c"dltensor";
const VERSIONED: &CStr = c"dltensor_versioned";
const LEGACY_USED: &CStr = c"used_dltensor";
const VERSIONED_USED: &CStr = c"used_dltensor_versioned";

struct Owned<'a>(&'a Api, Obj);

impl<'a> Owned<'a> {
    unsafe fn new(api: &'a Api, obj: Obj) -> Result<Self, PyErrorData> {
        if obj.is_null() {
            Err(unsafe { fetch_error(api) })
        } else {
            Ok(Self(api, obj))
        }
    }
}

impl Drop for Owned<'_> {
    fn drop(&mut self) {
        unsafe { (self.0.Py_DecRef)(self.1) };
    }
}

fn buffer_error(message: impl Into<String>) -> PyErrorData {
    PyErrorData::new("BufferError", message)
}

fn hal_error(error: HalError) -> PyErrorData {
    PyErrorData::new(
        if error == HalError::OutOfMemory {
            "MemoryError"
        } else {
            "RuntimeError"
        },
        error.to_string(),
    )
}

fn dtype(kind: i64) -> Result<DataType, PyErrorData> {
    let (code, bits) = match kind {
        PY_KIND_F32 => (2, 32),
        PY_KIND_F64 => (2, 64),
        PY_KIND_I32 => (0, 32),
        PY_KIND_I64 => (0, 64),
        _ => return Err(buffer_error("DLPack supports f32, f64, i32, and i64 lists")),
    };
    Ok(DataType {
        code,
        bits,
        lanes: 1,
    })
}

unsafe extern "C" fn capsule_delete(capsule: Obj) {
    let Ok(api) = api() else { return };
    for (name, versioned) in [(LEGACY, false), (VERSIONED, true)] {
        if unsafe { (api.PyCapsule_IsValid)(capsule, name.as_ptr()) } != 0
            && let Some(raw) =
                NonNull::new(unsafe { (api.PyCapsule_GetPointer)(capsule, name.as_ptr()) })
        {
            drop(unsafe { ManagedTensor::from_raw(raw, versioned) });
            break;
        }
    }
}

fn provider_class(api: &Api) -> Result<Obj, PyErrorData> {
    static CLASS: OnceLock<usize> = OnceLock::new();
    if let Some(&class) = CLASS.get() {
        return Ok(class as Obj);
    }
    const SOURCE: &CStr = c"
from threading import Lock

class _AvocetDLPack:
    __slots__ = ('_capsule', '_device', '_versioned', '_lock')

    def __init__(self, capsule, kind, device_id, versioned):
        self._capsule = capsule
        self._device = (kind, device_id)
        self._versioned = versioned
        self._lock = Lock()

    def __dlpack_device__(self):
        return self._device

    def __dlpack__(self, *, stream=None, max_version=None, dl_device=None, copy=None):
        if copy is True or (dl_device is not None and dl_device != self._device):
            raise BufferError('Avocet DLPack only supports sharing on the original device')
        if self._versioned and (max_version is None or max_version[0] < 1):
            raise BufferError('consumer must support versioned DLPack')
        with self._lock:
            if self._capsule is None:
                raise BufferError('Avocet DLPack tensor was already consumed')
            capsule, self._capsule = self._capsule, None
            return capsule
";
    unsafe {
        let globals = Owned::new(api, (api.PyDict_New)())?;
        let _result = Owned::new(
            api,
            (api.PyRun_StringFlags)(SOURCE.as_ptr(), 257, globals.1, globals.1, ptr::null_mut()),
        )?;
        let class = (api.PyDict_GetItemString)(globals.1, c"_AvocetDLPack".as_ptr());
        if class.is_null() {
            return Err(buffer_error("DLPack provider class is missing"));
        }
        (api.Py_IncRef)(class);
        if CLASS.set(class as usize).is_err() {
            (api.Py_DecRef)(class);
        }
        Ok(*CLASS.get().expect("provider class installed") as Obj)
    }
}

fn wrap(api: &Api, managed: ManagedTensor) -> Result<i64, PyErrorData> {
    let device = managed.tensor().map_err(buffer_error)?.device;
    let versioned = managed.versioned();
    let name = if versioned { VERSIONED } else { LEGACY };
    let class = provider_class(api)?;
    unsafe {
        let capsule = Owned::new(
            api,
            (api.PyCapsule_New)(managed.raw().as_ptr(), name.as_ptr(), Some(capsule_delete)),
        )?;
        managed.into_raw();
        let kind = Owned::new(api, (api.PyLong_FromLongLong)(i64::from(device.kind)))?;
        let id = Owned::new(api, (api.PyLong_FromLongLong)(i64::from(device.id)))?;
        let ver = Owned::new(api, (api.PyBool_FromLong)(versioned.into()))?;
        let provider = call_obj(api, class, &[capsule.1, kind.1, id.1, ver.1]);
        if provider.is_null() {
            Err(fetch_error(api))
        } else {
            Ok(provider as i64)
        }
    }
}

unsafe fn capsule_kind(api: &Api, obj: Obj) -> Option<bool> {
    if unsafe { (api.PyCapsule_IsValid)(obj, LEGACY.as_ptr()) } != 0 {
        Some(false)
    } else if unsafe { (api.PyCapsule_IsValid)(obj, VERSIONED.as_ptr()) } != 0 {
        Some(true)
    } else {
        None
    }
}

unsafe fn consume_capsule(api: &Api, capsule: Obj) -> Result<ManagedTensor, PyErrorData> {
    let versioned = unsafe { capsule_kind(api, capsule) }
        .ok_or_else(|| buffer_error("expected an unconsumed DLPack capsule"))?;
    let (name, used) = if versioned {
        (VERSIONED, VERSIONED_USED)
    } else {
        (LEGACY, LEGACY_USED)
    };
    unsafe {
        let raw = NonNull::new((api.PyCapsule_GetPointer)(capsule, name.as_ptr()))
            .ok_or_else(|| fetch_error(api))?;
        if (api.PyCapsule_SetName)(capsule, used.as_ptr()) != 0 {
            return Err(fetch_error(api));
        }
        Ok(ManagedTensor::from_raw(raw, versioned))
    }
}

unsafe fn invoke_provider<'a>(
    api: &'a Api,
    value: Obj,
) -> Result<(Owned<'a>, Device), PyErrorData> {
    unsafe {
        let device_method = Owned::new(
            api,
            (api.PyObject_GetAttrString)(value, c"__dlpack_device__".as_ptr()),
        )?;
        let device = Owned::new(api, call_obj(api, device_method.1, &[]))?;
        let kind = Owned::new(api, (api.PySequence_GetItem)(device.1, 0))?;
        let id = Owned::new(api, (api.PySequence_GetItem)(device.1, 1))?;
        let kind = (api.PyLong_AsLongLong)(kind.1);
        if !(api.PyErr_Occurred)().is_null() {
            return Err(fetch_error(api));
        }
        let kind = i32::try_from(kind).map_err(|_| buffer_error("invalid DLPack device kind"))?;
        let id = (api.PyLong_AsLongLong)(id.1);
        if !(api.PyErr_Occurred)().is_null() {
            return Err(fetch_error(api));
        }
        let id = i32::try_from(id).map_err(|_| buffer_error("invalid DLPack device ordinal"))?;
        let method = Owned::new(
            api,
            (api.PyObject_GetAttrString)(value, c"__dlpack__".as_ptr()),
        )?;
        let args = Owned::new(api, (api.PyTuple_New)(0))?;
        let kwargs = Owned::new(api, (api.PyDict_New)())?;
        // Legacy stream 1 is the consumer stream for CUDA. We synchronize the
        // shared primary context before passing the lease to a different consumer.
        if kind == CUDA {
            let stream = Owned::new(api, (api.PyLong_FromLongLong)(1))?;
            if (api.PyDict_SetItemString)(kwargs.1, c"stream".as_ptr(), stream.1) != 0 {
                return Err(fetch_error(api));
            }
        } else if kind != CPU {
            return Err(buffer_error("Avocet DLPack supports CUDA and CPU devices"));
        }
        if (api.PyDict_SetItemString)(kwargs.1, c"max_version".as_ptr(), version_tuple(api)?.1) != 0
        {
            return Err(fetch_error(api));
        }
        let mut out = (api.PyObject_Call)(method.1, args.1, kwargs.1);
        if out.is_null() {
            // Legacy protocol implementations may reject the optional version keyword.
            let error = fetch_error(api);
            if error.type_name != "TypeError" || !error.message.contains("max_version") {
                return Err(error);
            }
            let legacy = Owned::new(api, (api.PyDict_New)())?;
            if kind == CUDA {
                let stream = Owned::new(api, (api.PyLong_FromLongLong)(1))?;
                if (api.PyDict_SetItemString)(legacy.1, c"stream".as_ptr(), stream.1) != 0 {
                    return Err(fetch_error(api));
                }
            }
            out = (api.PyObject_Call)(method.1, args.1, legacy.1);
        }
        Ok((Owned::new(api, out)?, Device { kind, id }))
    }
}

fn version_tuple(api: &Api) -> Result<Owned<'_>, PyErrorData> {
    unsafe {
        let tuple = Owned::new(api, (api.PyTuple_New)(2))?;
        for (idx, value) in [1, 2].into_iter().enumerate() {
            let item = (api.PyLong_FromLongLong)(value);
            if item.is_null() || (api.PyTuple_SetItem)(tuple.1, idx as isize, item) != 0 {
                return Err(fetch_error(api));
            }
        }
        Ok(tuple)
    }
}

unsafe fn import(api: &Api, value: Obj, sync: bool) -> Result<ManagedTensor, PyErrorData> {
    let value = if value.is_null() { api.none } else { value };
    let (managed, offered_device) = unsafe {
        if capsule_kind(api, value).is_some() {
            (consume_capsule(api, value)?, None)
        } else if (api.PyCapsule_IsValid)(value, LEGACY_USED.as_ptr()) != 0
            || (api.PyCapsule_IsValid)(value, VERSIONED_USED.as_ptr()) != 0
        {
            return Err(buffer_error("DLPack capsule was already consumed"));
        } else {
            let (capsule, device) = invoke_provider(api, value)?;
            (consume_capsule(api, capsule.1)?, Some(device))
        }
    };
    let device = managed.tensor().map_err(buffer_error)?.device;
    if offered_device.is_some_and(|offered| offered != device) || device.id < 0 {
        return Err(buffer_error("inconsistent DLPack device metadata"));
    }
    match device.kind {
        CPU => {}
        CUDA if sync => interop::synchronize_cuda(device.id).map_err(hal_error)?,
        CUDA => {}
        _ => return Err(buffer_error("Avocet DLPack supports CUDA and CPU devices")),
    }
    Ok(managed)
}

/// Uploads one Avocet list to CUDA, or creates an independent host tensor
/// when the CPU backend is selected. DLPack handoff then shares that allocation.
///
/// # Safety
/// `list` is a live Avocet list of the declared element kind.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_py_to_dlpack(list: *mut u8, kind: i64) -> *mut u8 {
    result_box(with_gil(|api| {
        let dtype = dtype(kind)?;
        let width = usize::from(dtype.bits / 8);
        let values = unsafe { crate::collections::list_elems_raw(list) };
        let len =
            i64::try_from(values.len()).map_err(|_| buffer_error("DLPack shape exceeds i64"))?;
        let mut packed = Vec::with_capacity(values.len() * width);
        for value in values {
            packed.extend_from_slice(&value.to_ne_bytes()[..width]);
        }
        let backend = avocet_hal::device().backend;
        let mut trace = Invocation::new("dlpack_export", "", "", None);
        if let Some(trace) = &mut trace {
            trace.describe(backend, values.len());
            trace.inputs([unsafe { crate::collections::list_trace_id(list) }]);
        }
        let managed = match backend {
            Backend::Cpu => {
                let mut memory = vec![0u64; packed.len().div_ceil(8).max(1)];
                let data = memory.as_mut_ptr().cast::<u8>();
                unsafe { ptr::copy_nonoverlapping(packed.as_ptr(), data, packed.len()) };
                unsafe {
                    ManagedTensor::vector(
                        data.cast(),
                        Device { kind: CPU, id: 0 },
                        dtype,
                        len,
                        memory,
                    )
                }
            }
            Backend::Cuda => {
                let bytes = packed.len();
                let result = interop::CudaBuffer::upload(packed);
                let allocation = match result {
                    Ok(allocation) => allocation,
                    Err(error) => {
                        if let Some(trace) = trace {
                            trace.finish(false, None, Some(&error), true);
                        }
                        return Err(hal_error(error));
                    }
                };
                if let Some(trace) = &mut trace {
                    trace.transfer(bytes, 0);
                }
                let address = allocation.address() as *mut c_void;
                unsafe {
                    ManagedTensor::vector(
                        address,
                        Device { kind: CUDA, id: 0 },
                        dtype,
                        len,
                        allocation,
                    )
                }
            }
            _ => {
                return Err(buffer_error(
                    "DLPack creation requires the CUDA or CPU backend",
                ));
            }
        };
        if let Some(trace) = trace {
            trace.finish(backend == Backend::Cuda, None, None, false);
        }
        wrap(api, managed).map(|raw| into_object_handle(raw as Obj))
    }))
}

/// Imports a DLPack producer or capsule and re-exports its original allocation.
///
/// # Safety
/// `value` must be a live PyObject from this interpreter.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_py_from_dlpack(value: Obj) -> *mut u8 {
    result_box(with_gil(|api| {
        let trace = Invocation::new("dlpack_import", "", "", None);
        let managed = unsafe { import(api, raw_object(value, api), true) }?;
        if let Some(mut trace) = trace {
            let gpu = managed.tensor().map_err(buffer_error)?.device.kind == CUDA;
            trace.describe(if gpu { Backend::Cuda } else { Backend::Cpu }, 0);
            trace.finish(gpu, None, None, false);
        }
        wrap(api, managed).map(|raw| into_object_handle(raw as Obj))
    }))
}

/// Materializes one dense vector with the expected type as an Avocet host list.
///
/// # Safety
/// `value` must be a live PyObject from this interpreter.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_py_dlpack_to_list(value: Obj, kind: i64) -> *mut u8 {
    result_box(with_gil(|api| {
        let wanted = dtype(kind)?;
        let managed = unsafe { import(api, raw_object(value, api), false) }?;
        let tensor = managed.tensor().map_err(buffer_error)?;
        if tensor.ndim != 1
            || tensor.shape.is_null()
            || tensor.dtype != wanted
            || (!tensor.strides.is_null() && unsafe { *tensor.strides } != 1)
        {
            return Err(buffer_error(
                "expected a dense rank-one DLPack tensor of the requested list type",
            ));
        }
        let len = usize::try_from(unsafe { *tensor.shape })
            .map_err(|_| buffer_error("invalid DLPack dimension"))?;
        let width = usize::from(wanted.bits / 8);
        let bytes = len
            .checked_mul(width)
            .filter(|&size| size <= isize::MAX as usize)
            .ok_or_else(|| buffer_error("DLPack buffer size overflow"))?;
        let offset = usize::try_from(tensor.byte_offset)
            .map_err(|_| buffer_error("DLPack byte offset overflow"))?;
        let address = (tensor.data as usize)
            .checked_add(offset)
            .and_then(|address| address.checked_add(bytes).map(|_| address))
            .ok_or_else(|| buffer_error("DLPack buffer address overflow"))?;
        if bytes != 0 && (tensor.data.is_null() || address % width != 0) {
            return Err(buffer_error("invalid DLPack buffer address"));
        }
        let mut storage = Vec::new();
        storage
            .try_reserve_exact(bytes)
            .map_err(|_| PyErrorData::new("MemoryError", "DLPack host allocation failed"))?;
        storage.resize(bytes, 0);
        let gpu = tensor.device.kind == CUDA;
        let mut trace = Invocation::new("dlpack_to_list", "", "", None);
        if let Some(trace) = &mut trace {
            trace.describe(if gpu { Backend::Cuda } else { Backend::Cpu }, len);
        }
        if gpu {
            if let Err(error) =
                unsafe { interop::read_cuda(tensor.device.id, address as u64, &mut storage) }
            {
                if let Some(trace) = trace {
                    trace.finish(false, None, Some(&error), true);
                }
                return Err(hal_error(error));
            }
            if let Some(trace) = &mut trace {
                trace.transfer(0, bytes);
            }
        } else if bytes != 0 {
            unsafe { ptr::copy_nonoverlapping(address as *const u8, storage.as_mut_ptr(), bytes) };
        }
        let list = crate::collections::avocet_par_alloc_list(len);
        let data = unsafe { (*list.cast::<AvocetList>()).data };
        for (idx, value) in storage.chunks_exact(width).enumerate() {
            let bits = if width == 8 {
                i64::from_ne_bytes(value.try_into().expect("eight byte element"))
            } else {
                let bits = i32::from_ne_bytes(value.try_into().expect("four byte element"));
                if kind == PY_KIND_I32 {
                    i64::from(bits)
                } else {
                    i64::from(bits as u32)
                }
            };
            unsafe { data.add(idx).write(bits) };
        }
        if let Some(trace) = trace {
            trace.finish(
                gpu,
                Some(unsafe { crate::collections::list_trace_id(list) }),
                None,
                false,
            );
        }
        Ok(list as i64)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    };

    #[test]
    fn python_capsule_transfer_is_one_shot_and_keeps_owner_alive() {
        if !avocet_py_available() {
            return;
        }
        struct Owner(Arc<AtomicUsize>);
        impl Drop for Owner {
            fn drop(&mut self) {
                self.0.fetch_add(1, Relaxed);
            }
        }
        let drops = Arc::new(AtomicUsize::new(0));
        with_gil(|api| unsafe {
            let data = Box::new([42i64]);
            let ptr = data.as_ptr().cast_mut().cast();
            let exported = ManagedTensor::vector(
                ptr,
                Device { kind: CPU, id: 0 },
                dtype(PY_KIND_I64)?,
                1,
                (data, Owner(drops.clone())),
            );
            let provider = Owned::new(api, wrap(api, exported)? as Obj)?;
            let managed = import(api, provider.1, true)?;
            assert_eq!(managed.tensor().unwrap().data, ptr);
            assert_eq!(drops.load(Relaxed), 0);
            assert_eq!(
                import(api, provider.1, true).err().unwrap().type_name,
                "BufferError"
            );
            drop(managed);
            assert_eq!(drops.load(Relaxed), 1);
            Ok(())
        })
        .unwrap();
        assert_eq!(drops.load(Relaxed), 1);
    }
}
