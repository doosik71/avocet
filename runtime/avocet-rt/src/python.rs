//! RFC-0004 §3 Python FFI runtime (Week 43): in-process CPython bound through its C-API.
//!
//! - **Discovery, no link-time dependency**: the CPython shared library is opened on first use
//!   with `LoadLibraryExW` / `dlopen(RTLD_GLOBAL)`. Its path comes from `AVOCET_PYTHON_LIB`, or from
//!   probing an interpreter (`AVOCET_PYTHON`, else `python3` / `python` on `PATH`). The probe also
//!   reports `sys.base_prefix` (used as `PYTHONHOME` when unset) and the interpreter's `sys.path`,
//!   so virtual environments and their site-packages (NumPy, …) work unchanged.
//! - **Automatic GIL scope**: every entry point runs inside `PyGILState_Ensure` /
//!   `PyGILState_Release` (the compiler-inserted `py.with_gil` boundary). The main thread releases
//!   the GIL right after `Py_InitializeEx`, so any Avocet thread may call into Python.
//! - **Free-threaded Python (3.13+)**: detected through `sys._is_gil_enabled()`. Exported buffers
//!   use atomic RC before Python worker threads can release them.
//! - **Calls**: arguments are converted from their static Avocet types (`avocet_py_arg`), the
//!   callable is resolved through a cached module import plus an attribute path (`linalg.norm`),
//!   and invoked with `PyObject_Vectorcall` (3.12+) or `PyObject_Call`. The result is converted to
//!   the declared Avocet type and returned as a `Result<T, PyError>` tagged box. Python exceptions
//!   become `PyError` values (`type_name()`, `message()`).
//! - **PEP 3118 zero-copy (`py.as_buffer(list)`)**: an `avocet.Buffer` heap type implementing
//!   `bf_getbuffer` / `bf_releasebuffer` exposes the list's backing array directly. Avocet lists
//!   store every element in an 8-byte slot, so `[f64]` / `[i64]` are contiguous and narrower
//!   elements (`[f32]`, `[i32]`, `[u8]`, …) are exported with an 8-byte stride, which NumPy reads
//!   without copying. The exporter holds `+1` RC on the list for its lifetime, and pins the list
//!   (RFC-0004 rule 1/2: no in-place reuse, CoW on mutation) while at least one Python view is
//!   open; the last `bf_releasebuffer` unpins it.
//!   `py.as_writable_buffer(list)` exports an independent, contiguous copy for Python to mutate.
//!
//! A native `py.Object` owns one Python reference. Avocet aliases share its Perceus
//! wrapper, whose destructor releases the Python reference with the GIL held.

#![allow(unsafe_code)]

use std::alloc::{Layout, alloc, dealloc};
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::mem::{align_of, size_of};
use std::ptr::{self, NonNull};
use std::sync::{Mutex, OnceLock};

use crate::collections::{
    AvocetList, avocet_list_new, avocet_list_push, avocet_str_new, avocet_tagged_new1,
};

/// Opaque CPython object.
#[repr(C)]
pub struct PyObject {
    _private: [u8; 0],
}

type Obj = *mut PyObject;

struct ObjectHandle(Obj);

impl Drop for ObjectHandle {
    fn drop(&mut self) {
        let _ = with_gil(|api| {
            unsafe { (api.Py_DecRef)(self.0) };
            Ok(())
        });
    }
}

fn into_object_handle(owned: Obj) -> i64 {
    unsafe extern "C" fn drop_payload(raw: *mut u8) {
        unsafe { ptr::drop_in_place(raw.cast::<ObjectHandle>()) };
    }
    let handle = crate::alloc::alloc_typed(ObjectHandle(owned))
        .as_ptr()
        .cast();
    crate::alloc::register_alloc_dtor(handle, drop_payload);
    handle as i64
}

unsafe fn raw_object(handle: Obj, api: &Api) -> Obj {
    if handle.is_null() {
        api.none
    } else {
        unsafe { (*handle.cast::<ObjectHandle>()).0 }
    }
}

/// Releases one native wrapper reference.
///
/// # Safety
/// `handle` must be null or an owned reference returned by the Python bridge.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_py_object_drop(handle: *mut u8) {
    if let Some(handle) = std::ptr::NonNull::new(handle.cast::<ObjectHandle>()) {
        unsafe { crate::alloc::drop_typed(handle) };
    }
}

/// Releases one native exception reference.
///
/// # Safety
/// `handle` must be null or an owned Python error payload.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_py_error_drop(handle: *mut u8) {
    if let Some(handle) = std::ptr::NonNull::new(handle.cast::<PyErrorData>()) {
        unsafe { crate::alloc::drop_typed(handle) };
    }
}

// ---------------------------------------------------------------------------------------------
// Value kinds shared with the code generator (`avocet_py_arg`, return conversions).
// ---------------------------------------------------------------------------------------------

/// `i64` (and every other signed integer narrower than 64 bits after range checking).
pub const PY_KIND_I64: i64 = 0;
pub const PY_KIND_F64: i64 = 1;
pub const PY_KIND_F32: i64 = 2;
pub const PY_KIND_BOOL: i64 = 3;
pub const PY_KIND_STR: i64 = 4;
pub const PY_KIND_OBJECT: i64 = 5;
pub const PY_KIND_UNIT: i64 = 6;
pub const PY_KIND_I32: i64 = 7;
pub const PY_KIND_U8: i64 = 8;
pub const PY_KIND_I16: i64 = 9;
pub const PY_KIND_I8: i64 = 10;
pub const PY_KIND_U16: i64 = 11;
pub const PY_KIND_U32: i64 = 12;
pub const PY_KIND_U64: i64 = 13;
/// Flag: an Avocet list of the base kind (`[f64]` = `PY_KIND_LIST | PY_KIND_F64`).
pub const PY_KIND_LIST: i64 = 0x100;
/// Conversion-only kind: `str(obj)` (never a type error), used by `obj.to_str()`.
pub const PY_KIND_STRINGIFY: i64 = 0x200;

// ---------------------------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------------------------

/// A Python exception (or a Python-unavailable condition) surfaced as `PyError`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PyErrorData {
    pub type_name: String,
    pub message: String,
}

impl PyErrorData {
    fn new(type_name: &str, message: impl Into<String>) -> Self {
        Self {
            type_name: type_name.to_string(),
            message: message.into(),
        }
    }

    fn into_handle(self) -> i64 {
        unsafe extern "C" fn drop_payload(raw: *mut u8) {
            unsafe { std::ptr::drop_in_place(raw.cast::<PyErrorData>()) };
        }
        let handle = crate::alloc::alloc_typed(self).as_ptr().cast::<u8>();
        // Lets a reclaiming scope free the strings of an error that outlives the program.
        crate::alloc::register_alloc_dtor(handle, drop_payload);
        handle as i64
    }
}

thread_local! {
    /// Error raised while converting an argument; reported by the call that consumes it.
    static PENDING: RefCell<Option<PyErrorData>> = const { RefCell::new(None) };
}

fn set_pending(e: PyErrorData) {
    PENDING.with(|p| *p.borrow_mut() = Some(e));
}

fn take_pending() -> Option<PyErrorData> {
    PENDING.with(|p| p.borrow_mut().take())
}

fn ok_box(slot: i64) -> *mut u8 {
    avocet_tagged_new1(0, slot)
}

fn err_box(e: PyErrorData) -> *mut u8 {
    avocet_tagged_new1(1, e.into_handle())
}

fn result_box(r: Result<i64, PyErrorData>) -> *mut u8 {
    match r {
        Ok(v) => ok_box(v),
        Err(e) => err_box(e),
    }
}

// ---------------------------------------------------------------------------------------------
// Dynamic loading
// ---------------------------------------------------------------------------------------------

#[cfg(windows)]
mod dl {
    use std::ffi::{c_char, c_void};
    unsafe extern "system" {
        fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
    }
    const LOAD_WITH_ALTERED_SEARCH_PATH: u32 = 0x8;

    pub fn open(path: &str) -> *mut c_void {
        let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            LoadLibraryExW(
                wide.as_ptr(),
                std::ptr::null_mut(),
                LOAD_WITH_ALTERED_SEARCH_PATH,
            )
        }
    }

    pub fn sym(lib: *mut c_void, name: &std::ffi::CStr) -> *mut c_void {
        unsafe { GetProcAddress(lib, name.as_ptr()) }
    }
}

#[cfg(unix)]
mod dl {
    use std::ffi::{c_char, c_int, c_void};
    unsafe extern "C" {
        fn dlopen(name: *const c_char, flags: c_int) -> *mut c_void;
        fn dlsym(lib: *mut c_void, name: *const c_char) -> *mut c_void;
    }
    const RTLD_NOW: c_int = 2;
    #[cfg(target_os = "macos")]
    const RTLD_GLOBAL: c_int = 0x8;
    #[cfg(not(target_os = "macos"))]
    const RTLD_GLOBAL: c_int = 0x100;

    pub fn open(path: &str) -> *mut c_void {
        let Ok(c) = std::ffi::CString::new(path) else {
            return std::ptr::null_mut();
        };
        // RTLD_GLOBAL: extension modules (NumPy) resolve CPython symbols from this library.
        unsafe { dlopen(c.as_ptr(), RTLD_NOW | RTLD_GLOBAL) }
    }

    pub fn sym(lib: *mut c_void, name: &std::ffi::CStr) -> *mut c_void {
        unsafe { dlsym(lib, name.as_ptr()) }
    }
}

#[cfg(not(any(windows, unix)))]
mod dl {
    use std::ffi::c_void;
    pub fn open(_path: &str) -> *mut c_void {
        std::ptr::null_mut()
    }
    pub fn sym(_lib: *mut c_void, _name: &std::ffi::CStr) -> *mut c_void {
        std::ptr::null_mut()
    }
}

/// `Py_buffer` (PEP 3118), stable ABI layout.
#[repr(C)]
pub struct PyBuffer {
    pub buf: *mut c_void,
    pub obj: Obj,
    pub len: isize,
    pub itemsize: isize,
    pub readonly: c_int,
    pub ndim: c_int,
    pub format: *mut c_char,
    pub shape: *mut isize,
    pub strides: *mut isize,
    pub suboffsets: *mut isize,
    pub internal: *mut c_void,
}

#[repr(C)]
struct PyTypeSlot {
    slot: c_int,
    pfunc: *mut c_void,
}

#[repr(C)]
struct PyTypeSpec {
    name: *const c_char,
    basicsize: c_int,
    itemsize: c_int,
    flags: c_uint,
    slots: *mut PyTypeSlot,
}

const PY_BF_GETBUFFER: c_int = 1;
const PY_BF_RELEASEBUFFER: c_int = 2;
const PY_TP_DEALLOC: c_int = 52;
const PY_TP_DOC: c_int = 56;
const PY_TP_NEW: c_int = 65;
const PY_TP_FREE: c_int = 74;
const PY_TPFLAGS_DEFAULT: c_uint = 1 << 18;
const PY_TPFLAGS_DISALLOW_INSTANTIATION: c_uint = 1 << 7;
const PY_TPFLAGS_IMMUTABLETYPE: c_uint = 1 << 8;

const PYBUF_WRITABLE: c_int = 0x0001;
const PYBUF_FORMAT: c_int = 0x0004;
const PYBUF_ND: c_int = 0x0008;
const PYBUF_STRIDES: c_int = 0x0010 | PYBUF_ND;
const PYBUF_C_CONTIGUOUS: c_int = 0x0020 | PYBUF_STRIDES;
const PYBUF_F_CONTIGUOUS: c_int = 0x0040 | PYBUF_STRIDES;
const PYBUF_ANY_CONTIGUOUS: c_int = 0x0080 | PYBUF_STRIDES;

macro_rules! py_api {
    ($( $field:ident : fn($($arg:ty),*) $(-> $ret:ty)? ;)* ) => {
        #[allow(non_snake_case)]
        struct Api {
            $( $field: unsafe extern "C" fn($($arg),*) $(-> $ret)?, )*
            PyObject_Vectorcall: Option<unsafe extern "C" fn(Obj, *const Obj, usize, Obj) -> Obj>,
            none: Obj,
            exc_buffer_error: Obj,
            exc_type_error: Obj,
            exc_runtime_error: Obj,
            free_threaded: bool,
            version: String,
            buffer_type: Obj,
            /// `object.__basicsize__`: offset of the exporter's own fields (layout-independent).
            object_basicsize: usize,
            modules: Mutex<HashMap<String, usize>>,
        }

        #[allow(non_snake_case)]
        fn load_api(lib: *mut c_void) -> Result<Api, String> {
            $(
                let p = dl::sym(lib, &CString::new(stringify!($field)).unwrap());
                if p.is_null() {
                    return Err(format!("CPython symbol '{}' not found", stringify!($field)));
                }
                let $field: unsafe extern "C" fn($($arg),*) $(-> $ret)? =
                    unsafe { std::mem::transmute::<*mut c_void, _>(p) };
            )*
            let data = |name: &str| -> Result<*mut c_void, String> {
                let p = dl::sym(lib, &CString::new(name).unwrap());
                if p.is_null() {
                    Err(format!("CPython symbol '{name}' not found"))
                } else {
                    Ok(p)
                }
            };
            let vc = dl::sym(lib, c"PyObject_Vectorcall");
            let PyObject_Vectorcall = (!vc.is_null()).then(|| unsafe {
                std::mem::transmute::<*mut c_void, unsafe extern "C" fn(Obj, *const Obj, usize, Obj) -> Obj>(vc)
            });
            Ok(Api {
                $( $field, )*
                PyObject_Vectorcall,
                none: data("_Py_NoneStruct")?.cast(),
                exc_buffer_error: unsafe { *data("PyExc_BufferError")?.cast::<Obj>() },
                exc_type_error: unsafe { *data("PyExc_TypeError")?.cast::<Obj>() },
                exc_runtime_error: unsafe { *data("PyExc_RuntimeError")?.cast::<Obj>() },
                free_threaded: false,
                version: String::new(),
                buffer_type: ptr::null_mut(),
                object_basicsize: 0,
                modules: Mutex::new(HashMap::new()),
            })
        }
    };
}

py_api! {
    Py_IsInitialized: fn() -> c_int;
    Py_InitializeEx: fn(c_int);
    PyEval_SaveThread: fn() -> *mut c_void;
    PyGILState_Ensure: fn() -> c_int;
    PyGILState_Release: fn(c_int);
    PyImport_ImportModule: fn(*const c_char) -> Obj;
    PyObject_GetAttrString: fn(Obj, *const c_char) -> Obj;
    PyObject_Call: fn(Obj, Obj, Obj) -> Obj;
    PyObject_Str: fn(Obj) -> Obj;
    PyObject_IsTrue: fn(Obj) -> c_int;
    PyObject_Size: fn(Obj) -> isize;
    PyTuple_New: fn(isize) -> Obj;
    PyTuple_SetItem: fn(Obj, isize, Obj) -> c_int;
    PyList_New: fn(isize) -> Obj;
    PyList_SetItem: fn(Obj, isize, Obj) -> c_int;
    PyList_Append: fn(Obj, Obj) -> c_int;
    PySequence_Size: fn(Obj) -> isize;
    PySequence_GetItem: fn(Obj, isize) -> Obj;
    PyFloat_FromDouble: fn(f64) -> Obj;
    PyFloat_AsDouble: fn(Obj) -> f64;
    PyLong_FromLongLong: fn(i64) -> Obj;
    PyLong_FromUnsignedLongLong: fn(u64) -> Obj;
    PyLong_AsLongLong: fn(Obj) -> i64;
    PyBool_FromLong: fn(std::ffi::c_long) -> Obj;
    PyUnicode_FromStringAndSize: fn(*const c_char, isize) -> Obj;
    PyUnicode_AsUTF8AndSize: fn(Obj, *mut isize) -> *const c_char;
    PyErr_Occurred: fn() -> Obj;
    PyErr_Fetch: fn(*mut Obj, *mut Obj, *mut Obj);
    PyErr_NormalizeException: fn(*mut Obj, *mut Obj, *mut Obj);
    PyErr_SetString: fn(Obj, *const c_char);
    PyErr_Clear: fn();
    Py_IncRef: fn(Obj);
    Py_DecRef: fn(Obj);
    PySys_GetObject: fn(*const c_char) -> Obj;
    PySys_SetObject: fn(*const c_char, Obj) -> c_int;
    PyType_FromSpec: fn(*mut PyTypeSpec) -> Obj;
    PyType_GenericAlloc: fn(Obj, isize) -> Obj;
    PyType_GetSlot: fn(Obj, c_int) -> *mut c_void;
    PyMemoryView_FromObject: fn(Obj) -> Obj;
    PyDict_New: fn() -> Obj;
    PyDict_GetItemString: fn(Obj, *const c_char) -> Obj;
    PyDict_SetItemString: fn(Obj, *const c_char, Obj) -> c_int;
    PyRun_StringFlags: fn(*const c_char, c_int, Obj, Obj, *mut c_void) -> Obj;
    PyCapsule_New: fn(*mut c_void, *const c_char, Option<unsafe extern "C" fn(Obj)>) -> Obj;
    PyCapsule_IsValid: fn(Obj, *const c_char) -> c_int;
    PyCapsule_GetPointer: fn(Obj, *const c_char) -> *mut c_void;
    PyCapsule_SetName: fn(Obj, *const c_char) -> c_int;
}

#[path = "python_dlpack.rs"]
mod dlpack_bridge;
pub use dlpack_bridge::{avocet_py_dlpack_to_list, avocet_py_from_dlpack, avocet_py_to_dlpack};
#[cfg(not(target_family = "wasm"))]
pub(crate) use dlpack_bridge::{
    avocet_tensor_from_dlpack, avocet_tensor_to_dlpack, drop_tensor_with_gil,
};

/// Interpreter facts reported by the probe script.
struct ProbeInfo {
    base_prefix: String,
    library: String,
    sys_path: Vec<String>,
}

const PROBE_SCRIPT: &str = r#"
import os, sys, sysconfig
v = sys.version_info
t = 't' if sysconfig.get_config_var('Py_GIL_DISABLED') else ''
if os.name == 'nt':
    names = [f'python{v.major}{v.minor}{t}.dll', f'python{v.major}{t}.dll']
    dirs = [sys.base_prefix, os.path.dirname(sys.executable)]
    cands = [os.path.join(d, n) for n in names for d in dirs]
else:
    libdir = sysconfig.get_config_var('LIBDIR') or ''
    names = [sysconfig.get_config_var('LDLIBRARY') or '', sysconfig.get_config_var('INSTSONAME') or '']
    dirs = [libdir, os.path.join(sys.base_prefix, 'lib')]
    cands = [os.path.join(d, n) for n in names if n for d in dirs if d]
    if sys.platform == 'darwin':
        framework = sysconfig.get_config_var('PYTHONFRAMEWORK')
        if framework:
            # A framework's library is the versioned bundle executable, beside lib/.
            cands.insert(0, os.path.join(sys.base_prefix, framework))
            install_dir = sysconfig.get_config_var('PYTHONFRAMEWORKINSTALLDIR')
            if install_dir:
                version = sysconfig.get_config_var('VERSION') or f'{v.major}.{v.minor}'
                cands.append(os.path.join(install_dir, 'Versions', str(version), framework))
lib = next((c for c in cands if os.path.isfile(c) and not c.endswith('.a')), '')
print(sys.base_prefix)
print(lib)
print(os.pathsep.join(p for p in sys.path if p))
"#;

fn probe_interpreter() -> Result<ProbeInfo, String> {
    let mut candidates = Vec::new();
    if let Ok(p) = std::env::var("AVOCET_PYTHON")
        && !p.is_empty()
    {
        candidates.push(p);
    }
    candidates.push("python3".to_string());
    candidates.push("python".to_string());
    let mut tried = Vec::new();
    for exe in candidates {
        let out = std::process::Command::new(&exe)
            .args(["-c", PROBE_SCRIPT])
            .stderr(std::process::Stdio::null())
            .output();
        match out {
            Ok(out) if out.status.success() => {
                let text = String::from_utf8_lossy(&out.stdout).replace('\r', "");
                let mut lines = text.lines();
                let base_prefix = lines.next().unwrap_or_default().to_string();
                let library = lines.next().unwrap_or_default().to_string();
                let sep = if cfg!(windows) { ';' } else { ':' };
                let sys_path = lines
                    .next()
                    .unwrap_or_default()
                    .split(sep)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect();
                if library.is_empty() {
                    return Err(format!(
                        "Python interpreter '{exe}' has no shared libpython (built static?); set AVOCET_PYTHON_LIB"
                    ));
                }
                return Ok(ProbeInfo {
                    base_prefix,
                    library,
                    sys_path,
                });
            }
            _ => tried.push(exe),
        }
    }
    Err(format!(
        "no Python interpreter found (tried {}); set AVOCET_PYTHON or AVOCET_PYTHON_LIB",
        tried.join(", ")
    ))
}

// Raw CPython handles are only touched while holding the GIL.
struct ApiCell(Result<Api, String>);
unsafe impl Send for ApiCell {}
unsafe impl Sync for ApiCell {}

static API: OnceLock<ApiCell> = OnceLock::new();

fn api() -> Result<&'static Api, PyErrorData> {
    match &API.get_or_init(|| ApiCell(init_python())).0 {
        Ok(api) => Ok(api),
        Err(msg) => Err(PyErrorData::new("PythonUnavailable", msg.clone())),
    }
}

fn init_python() -> Result<Api, String> {
    if cfg!(not(any(windows, unix))) {
        return Err("the Python FFI is not supported on this target".to_string());
    }
    let (library, probe) = match std::env::var("AVOCET_PYTHON_LIB") {
        Ok(lib) if !lib.is_empty() => (lib, None),
        _ => {
            let p = probe_interpreter()?;
            (p.library.clone(), Some(p))
        }
    };
    let lib = dl::open(&library);
    if lib.is_null() {
        return Err(format!("cannot load the CPython library '{library}'"));
    }
    let mut api = load_api(lib)?;
    unsafe {
        if (api.Py_IsInitialized)() == 0 {
            if let Some(p) = &probe
                && std::env::var_os("PYTHONHOME").is_none()
                && !p.base_prefix.is_empty()
            {
                // SAFETY: set once, before the embedded interpreter reads its configuration.
                std::env::set_var("PYTHONHOME", &p.base_prefix);
            }
            (api.Py_InitializeEx)(0);
            if (api.Py_IsInitialized)() == 0 {
                return Err("Py_InitializeEx failed".to_string());
            }
            if let Some(p) = &probe {
                let result = set_sys_path(&api, &p.sys_path);
                if let Err(error) = result {
                    (api.PyEval_SaveThread)();
                    return Err(error);
                }
            }
            finish_setup(&mut api);
            (api.PyEval_SaveThread)();
        } else {
            let g = (api.PyGILState_Ensure)();
            finish_setup(&mut api);
            (api.PyGILState_Release)(g);
        }
    }
    if api.buffer_type.is_null() {
        return Err("cannot create the avocet.Buffer type".to_string());
    }
    Ok(api)
}

/// Uses the selected interpreter's search order, including virtual environment packages.
unsafe fn set_sys_path(api: &Api, entries: &[String]) -> Result<(), String> {
    unsafe {
        let path = (api.PyList_New)(0);
        if path.is_null() {
            return Err(fetch_error(api).message);
        }
        let result = (|| {
            for entry in entries {
                let item =
                    (api.PyUnicode_FromStringAndSize)(entry.as_ptr().cast(), entry.len() as isize);
                if item.is_null() {
                    return Err(fetch_error(api).message);
                }
                let appended = (api.PyList_Append)(path, item);
                (api.Py_DecRef)(item);
                if appended != 0 {
                    return Err(fetch_error(api).message);
                }
            }
            if (api.PySys_SetObject)(c"path".as_ptr(), path) != 0 {
                return Err(fetch_error(api).message);
            }
            Ok(())
        })();
        (api.Py_DecRef)(path);
        result
    }
}

/// Runs with the GIL held: version, free-threading, `avocet.Buffer` type.
unsafe fn finish_setup(api: &mut Api) {
    unsafe {
        let v = (api.PySys_GetObject)(c"version".as_ptr());
        if !v.is_null() {
            api.version = utf8_of(api, v).unwrap_or_default();
        }
        let gil = (api.PySys_GetObject)(c"_is_gil_enabled".as_ptr());
        if !gil.is_null() {
            let r = call_obj(api, gil, &[]);
            if !r.is_null() {
                api.free_threaded = (api.PyObject_IsTrue)(r) == 0;
                (api.Py_DecRef)(r);
            }
        }
        (api.PyErr_Clear)();
        let builtins = (api.PyImport_ImportModule)(c"builtins".as_ptr());
        if !builtins.is_null() {
            let object = (api.PyObject_GetAttrString)(builtins, c"object".as_ptr());
            if !object.is_null() {
                let bs = (api.PyObject_GetAttrString)(object, c"__basicsize__".as_ptr());
                if !bs.is_null() {
                    api.object_basicsize = (api.PyLong_AsLongLong)(bs).max(0) as usize;
                    (api.Py_DecRef)(bs);
                }
                (api.Py_DecRef)(object);
            }
            (api.Py_DecRef)(builtins);
        }
        (api.PyErr_Clear)();
        if api.object_basicsize == 0 {
            return;
        }
        api.buffer_type = create_buffer_type(api);
        (api.PyErr_Clear)();
    }
}

/// Runs `f` with the interpreter initialized and the GIL held.
fn with_gil<T>(f: impl FnOnce(&'static Api) -> Result<T, PyErrorData>) -> Result<T, PyErrorData> {
    let api = api()?;
    unsafe {
        let g = (api.PyGILState_Ensure)();
        let r = f(api);
        (api.PyGILState_Release)(g);
        r
    }
}

// ---------------------------------------------------------------------------------------------
// Helpers (GIL held)
// ---------------------------------------------------------------------------------------------

unsafe fn utf8_of(api: &Api, s: Obj) -> Option<String> {
    unsafe {
        let mut n: isize = 0;
        let p = (api.PyUnicode_AsUTF8AndSize)(s, &mut n);
        if p.is_null() {
            (api.PyErr_Clear)();
            return None;
        }
        let bytes = std::slice::from_raw_parts(p.cast::<u8>(), n as usize);
        Some(String::from_utf8_lossy(bytes).into_owned())
    }
}

/// Converts the pending Python exception into a `PyError`.
unsafe fn fetch_error(api: &Api) -> PyErrorData {
    unsafe {
        if (api.PyErr_Occurred)().is_null() {
            return PyErrorData::new("SystemError", "error return without exception set");
        }
        let (mut t, mut v, mut tb) = (ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
        (api.PyErr_Fetch)(&mut t, &mut v, &mut tb);
        (api.PyErr_NormalizeException)(&mut t, &mut v, &mut tb);
        let type_name = if t.is_null() {
            "Exception".to_string()
        } else {
            let n = (api.PyObject_GetAttrString)(t, c"__name__".as_ptr());
            let s = if n.is_null() {
                None
            } else {
                let s = utf8_of(api, n);
                (api.Py_DecRef)(n);
                s
            };
            s.unwrap_or_else(|| "Exception".to_string())
        };
        let message = if v.is_null() {
            String::new()
        } else {
            let s = (api.PyObject_Str)(v);
            if s.is_null() {
                String::new()
            } else {
                let m = utf8_of(api, s).unwrap_or_default();
                (api.Py_DecRef)(s);
                m
            }
        };
        for o in [t, v, tb] {
            if !o.is_null() {
                (api.Py_DecRef)(o);
            }
        }
        (api.PyErr_Clear)();
        PyErrorData { type_name, message }
    }
}

unsafe fn call_obj(api: &Api, callable: Obj, args: &[Obj]) -> Obj {
    unsafe {
        if let Some(vc) = api.PyObject_Vectorcall {
            return vc(callable, args.as_ptr(), args.len(), ptr::null_mut());
        }
        let tuple = (api.PyTuple_New)(args.len() as isize);
        if tuple.is_null() {
            return ptr::null_mut();
        }
        for (i, a) in args.iter().enumerate() {
            (api.Py_IncRef)(*a);
            (api.PyTuple_SetItem)(tuple, i as isize, *a);
        }
        let r = (api.PyObject_Call)(callable, tuple, ptr::null_mut());
        (api.Py_DecRef)(tuple);
        r
    }
}

/// Imports `module` once per process (modules stay alive for the program's lifetime).
unsafe fn import_cached(api: &Api, module: &str) -> Result<Obj, PyErrorData> {
    // Never hold the cache lock across the import: importing may release the GIL, and another
    // thread holding the GIL could then block on this lock (lock-order deadlock).
    if let Some(m) = api
        .modules
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(module)
    {
        return Ok(*m as Obj);
    }
    let c = CString::new(module).map_err(|_| PyErrorData::new("ValueError", "NUL in module"))?;
    let m = unsafe { (api.PyImport_ImportModule)(c.as_ptr()) };
    if m.is_null() {
        return Err(unsafe { fetch_error(api) });
    }
    let mut cache = api.modules.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(prev) = cache.get(module) {
        unsafe { (api.Py_DecRef)(m) };
        return Ok(*prev as Obj);
    }
    cache.insert(module.to_string(), m as usize);
    Ok(m)
}

/// Resolves `module` + dotted `path` to a new reference, importing submodules on demand
/// (`numpy` + `linalg.norm`).
unsafe fn resolve_attr_path(api: &Api, module: &str, path: &str) -> Result<Obj, PyErrorData> {
    unsafe {
        let mut cur = import_cached(api, module)?;
        (api.Py_IncRef)(cur);
        let segments: Vec<&str> = path.split('.').filter(|s| !s.is_empty()).collect();
        for (i, seg) in segments.iter().enumerate() {
            let c = CString::new(*seg).unwrap_or_default();
            let next = (api.PyObject_GetAttrString)(cur, c.as_ptr());
            let next = if next.is_null() {
                (api.PyErr_Clear)();
                let sub = format!("{module}.{}", segments[..=i].join("."));
                match import_cached(api, &sub) {
                    Ok(m) => {
                        (api.Py_IncRef)(m);
                        m
                    }
                    Err(_) => {
                        (api.Py_DecRef)(cur);
                        return Err(PyErrorData::new(
                            "AttributeError",
                            format!("module '{module}' has no attribute '{path}'"),
                        ));
                    }
                }
            } else {
                next
            };
            (api.Py_DecRef)(cur);
            cur = next;
        }
        Ok(cur)
    }
}

/// Reads an Avocet heap string.
unsafe fn avocet_str(s: *const u8) -> &'static str {
    if s.is_null() {
        return "";
    }
    unsafe {
        let len = *(s as *const u64) as usize;
        let bytes = std::slice::from_raw_parts(s.add(size_of::<u64>()), len);
        std::str::from_utf8_unchecked(bytes)
    }
}

fn new_avocet_str(s: &str) -> *mut u8 {
    unsafe { avocet_str_new(s.as_ptr(), s.len()) }
}

/// Converts one Avocet value (boxed into an i64 slot) to a new Python reference.
unsafe fn to_python(api: &Api, value: i64, kind: i64) -> Result<Obj, PyErrorData> {
    unsafe {
        let base = kind & 0xFF;
        let o = if kind & PY_KIND_LIST != 0 {
            let list = value as *const u8;
            let elems = crate::collections::list_elems_raw(list);
            let out = (api.PyList_New)(elems.len() as isize);
            if out.is_null() {
                return Err(fetch_error(api));
            }
            for (i, e) in elems.iter().enumerate() {
                match to_python(api, *e, base) {
                    Ok(item) => {
                        (api.PyList_SetItem)(out, i as isize, item);
                    }
                    Err(err) => {
                        (api.Py_DecRef)(out);
                        return Err(err);
                    }
                }
            }
            out
        } else {
            match kind {
                PY_KIND_F64 => (api.PyFloat_FromDouble)(f64::from_bits(value as u64)),
                PY_KIND_F32 => (api.PyFloat_FromDouble)(f64::from(f32::from_bits(value as u32))),
                PY_KIND_BOOL => (api.PyBool_FromLong)(std::ffi::c_long::from(value & 1 != 0)),
                PY_KIND_STR => {
                    let s = avocet_str(value as *const u8);
                    (api.PyUnicode_FromStringAndSize)(s.as_ptr().cast(), s.len() as isize)
                }
                PY_KIND_OBJECT => raw_object(value as Obj, api).tap(|o| (api.Py_IncRef)(*o)),
                PY_KIND_UNIT => {
                    (api.Py_IncRef)(api.none);
                    api.none
                }
                PY_KIND_U64 => (api.PyLong_FromUnsignedLongLong)(value as u64),
                PY_KIND_U32 => (api.PyLong_FromLongLong)(i64::from(value as u32)),
                PY_KIND_U16 => (api.PyLong_FromLongLong)(i64::from(value as u16)),
                PY_KIND_U8 => (api.PyLong_FromLongLong)(i64::from(value as u8)),
                PY_KIND_I32 => (api.PyLong_FromLongLong)(i64::from(value as i32)),
                PY_KIND_I16 => (api.PyLong_FromLongLong)(i64::from(value as i16)),
                PY_KIND_I8 => (api.PyLong_FromLongLong)(i64::from(value as i8)),
                _ => (api.PyLong_FromLongLong)(value),
            }
        };
        if o.is_null() {
            Err(fetch_error(api))
        } else {
            Ok(o)
        }
    }
}

trait Tap: Sized {
    fn tap(self, f: impl FnOnce(&Self)) -> Self {
        f(&self);
        self
    }
}
impl<T> Tap for T {}

fn int_range(kind: i64) -> Option<(i128, i128)> {
    Some(match kind {
        PY_KIND_I32 => (i32::MIN.into(), i32::MAX.into()),
        PY_KIND_I16 => (i16::MIN.into(), i16::MAX.into()),
        PY_KIND_I8 => (i8::MIN.into(), i8::MAX.into()),
        PY_KIND_U32 => (0, u32::MAX.into()),
        PY_KIND_U16 => (0, u16::MAX.into()),
        PY_KIND_U8 => (0, u8::MAX.into()),
        _ => return None,
    })
}

/// Converts a Python object to an Avocet slot value of `kind` (borrowed `o`).
unsafe fn from_python(api: &Api, o: Obj, kind: i64) -> Result<i64, PyErrorData> {
    unsafe {
        if kind & PY_KIND_LIST != 0 {
            let base = kind & 0xFF;
            let n = (api.PySequence_Size)(o);
            if n < 0 {
                return Err(fetch_error(api));
            }
            let list = avocet_list_new(n as usize);
            for i in 0..n {
                let item = (api.PySequence_GetItem)(o, i);
                if item.is_null() {
                    return Err(fetch_error(api));
                }
                let v = from_python(api, item, base);
                (api.Py_DecRef)(item);
                avocet_list_push(list, v?);
            }
            return Ok(list as i64);
        }
        match kind {
            PY_KIND_F64 | PY_KIND_F32 => {
                let d = (api.PyFloat_AsDouble)(o);
                if d == -1.0 && !(api.PyErr_Occurred)().is_null() {
                    return Err(fetch_error(api));
                }
                Ok(if kind == PY_KIND_F32 {
                    i64::from((d as f32).to_bits())
                } else {
                    d.to_bits() as i64
                })
            }
            PY_KIND_BOOL => match (api.PyObject_IsTrue)(o) {
                -1 => Err(fetch_error(api)),
                t => Ok(i64::from(t != 0)),
            },
            PY_KIND_STR => match utf8_of_strict(api, o) {
                Some(s) => Ok(new_avocet_str(&s) as i64),
                None => Err(fetch_error(api)),
            },
            PY_KIND_STRINGIFY => {
                let s = (api.PyObject_Str)(o);
                if s.is_null() {
                    return Err(fetch_error(api));
                }
                let r = utf8_of(api, s).unwrap_or_default();
                (api.Py_DecRef)(s);
                Ok(new_avocet_str(&r) as i64)
            }
            PY_KIND_OBJECT => {
                (api.Py_IncRef)(o);
                Ok(into_object_handle(o))
            }
            PY_KIND_UNIT => Ok(0),
            _ => {
                let v = (api.PyLong_AsLongLong)(o);
                if v == -1 && !(api.PyErr_Occurred)().is_null() {
                    return Err(fetch_error(api));
                }
                if let Some((lo, hi)) = int_range(kind)
                    && !(lo..=hi).contains(&i128::from(v))
                {
                    return Err(PyErrorData::new(
                        "OverflowError",
                        format!("Python int {v} does not fit the declared Avocet integer type"),
                    ));
                }
                Ok(v)
            }
        }
    }
}

/// Like [`utf8_of`] but keeps the Python `TypeError` for non-`str` objects.
unsafe fn utf8_of_strict(api: &Api, s: Obj) -> Option<String> {
    unsafe {
        let mut n: isize = 0;
        let p = (api.PyUnicode_AsUTF8AndSize)(s, &mut n);
        if p.is_null() {
            return None;
        }
        let bytes = std::slice::from_raw_parts(p.cast::<u8>(), n as usize);
        Some(String::from_utf8_lossy(bytes).into_owned())
    }
}

// ---------------------------------------------------------------------------------------------
// PEP 3118 exporter: `avocet.Buffer`
// ---------------------------------------------------------------------------------------------

/// Fields stored after the `PyObject` header of an `avocet.Buffer` instance.
#[repr(C)]
struct BufferFields {
    storage: BufferStorage,
    itemsize: isize,
    stride: isize,
    shape: isize,
    /// Open `Py_buffer` views; the list is pinned while this is non-zero.
    exports: Mutex<usize>,
    format: *const c_char,
}

enum BufferStorage {
    /// The exporter owns one Avocet reference and pins the list while a view is open.
    List(*mut u8),
    Snapshot {
        data: NonNull<u8>,
        layout: Layout,
    },
}

impl BufferStorage {
    fn snapshot(words: &[i64], itemsize: usize) -> Result<Self, PyErrorData> {
        let layout = Layout::from_size_align((words.len() * itemsize).max(itemsize), 8)
            .expect("snapshot fits in the original list allocation");
        let data = NonNull::new(unsafe { alloc(layout) })
            .ok_or_else(|| PyErrorData::new("MemoryError", "cannot allocate Avocet buffer"))?;
        unsafe {
            if itemsize == size_of::<i64>() {
                ptr::copy_nonoverlapping(words.as_ptr(), data.as_ptr().cast(), words.len());
            } else {
                let offset = if cfg!(target_endian = "big") {
                    8 - itemsize
                } else {
                    0
                };
                for (index, word) in words.iter().enumerate() {
                    let bytes = word.to_ne_bytes();
                    ptr::copy_nonoverlapping(
                        bytes.as_ptr().add(offset),
                        data.as_ptr().add(index * itemsize),
                        itemsize,
                    );
                }
            }
        }
        Ok(Self::Snapshot { data, layout })
    }
}

impl Drop for BufferStorage {
    fn drop(&mut self) {
        unsafe {
            match *self {
                Self::List(list) => {
                    crate::collections::avocet_list_drop(list);
                }
                Self::Snapshot { data, layout } => dealloc(data.as_ptr(), layout),
            }
        }
    }
}

static EMPTY: [u64; 1] = [0];

unsafe fn fields_of(api: &Api, exporter: Obj) -> *mut BufferFields {
    unsafe { exporter.cast::<u8>().add(api.object_basicsize).cast() }
}

unsafe extern "C" fn buffer_getbuffer(exporter: Obj, view: *mut PyBuffer, flags: c_int) -> c_int {
    let Ok(api) = api() else { return -1 };
    unsafe {
        let f = &*fields_of(api, exporter);
        let fail = |msg: &CStr| {
            (api.PyErr_SetString)(api.exc_buffer_error, msg.as_ptr());
            if !view.is_null() {
                (*view).obj = ptr::null_mut();
            }
            -1
        };
        if view.is_null() {
            return fail(c"avocet.Buffer: NULL view");
        }
        let readonly = matches!(f.storage, BufferStorage::List(_));
        if readonly && flags & PYBUF_WRITABLE != 0 {
            return fail(c"avocet.Buffer is read-only (Avocet values are immutable)");
        }
        let contiguous = f.shape <= 1 || f.stride == f.itemsize;
        if !contiguous {
            if flags & PYBUF_STRIDES != PYBUF_STRIDES {
                return fail(
                    c"avocet.Buffer is strided (8-byte Avocet list slots); request PyBUF_STRIDES",
                );
            }
            let contig_req = [PYBUF_C_CONTIGUOUS, PYBUF_F_CONTIGUOUS, PYBUF_ANY_CONTIGUOUS];
            if contig_req.iter().any(|c| flags & c == *c) {
                return fail(c"avocet.Buffer is not contiguous");
            }
        }
        let data = match f.storage {
            BufferStorage::Snapshot { data, .. } => data.as_ptr(),
            BufferStorage::List(list) => {
                let mut exports = f.exports.lock().unwrap_or_else(|e| e.into_inner());
                if *exports == 0 {
                    crate::pin::avocet_pin_enter(list);
                }
                *exports += 1;
                if f.shape == 0 {
                    EMPTY.as_ptr().cast_mut().cast()
                } else {
                    let data = (*list.cast::<AvocetList>()).data.cast::<u8>();
                    if cfg!(target_endian = "big") {
                        data.add(size_of::<i64>() - f.itemsize as usize)
                    } else {
                        data
                    }
                }
            }
        };
        (api.Py_IncRef)(exporter);
        ptr::write(
            view,
            PyBuffer {
                buf: data.cast(),
                obj: exporter,
                len: f.shape * f.itemsize,
                itemsize: f.itemsize,
                readonly: c_int::from(readonly),
                ndim: 1,
                format: if flags & PYBUF_FORMAT != 0 {
                    f.format.cast_mut()
                } else {
                    ptr::null_mut()
                },
                shape: if flags & PYBUF_ND != 0 {
                    (&raw const f.shape).cast_mut()
                } else {
                    ptr::null_mut()
                },
                strides: if flags & PYBUF_STRIDES == PYBUF_STRIDES {
                    (&raw const f.stride).cast_mut()
                } else {
                    ptr::null_mut()
                },
                suboffsets: ptr::null_mut(),
                internal: ptr::null_mut(),
            },
        );
        bump_stat(|s| s.views_opened += 1);
        0
    }
}

unsafe extern "C" fn buffer_releasebuffer(exporter: Obj, _view: *mut PyBuffer) {
    let Ok(api) = api() else { return };
    unsafe {
        let f = &*fields_of(api, exporter);
        if let BufferStorage::List(list) = f.storage {
            let mut exports = f.exports.lock().unwrap_or_else(|e| e.into_inner());
            *exports -= 1;
            if *exports == 0 {
                crate::pin::avocet_pin_exit(list);
            }
        }
        bump_stat(|s| s.views_released += 1);
    }
}

unsafe extern "C" fn buffer_dealloc(exporter: Obj) {
    let Ok(api) = api() else { return };
    unsafe {
        let fields = fields_of(api, exporter);
        ptr::drop_in_place(fields);
        let free = (api.PyType_GetSlot)(api.buffer_type, PY_TP_FREE);
        if !free.is_null() {
            let free: unsafe extern "C" fn(*mut c_void) = std::mem::transmute(free);
            free(exporter.cast());
        }
        (api.Py_DecRef)(api.buffer_type);
        bump_stat(|s| s.exporters_freed += 1);
    }
}

// Older CPython versions ignore the disallow-instantiation flag.
unsafe extern "C" fn buffer_new(_ty: Obj, _args: Obj, _kwargs: Obj) -> Obj {
    if let Ok(api) = api() {
        unsafe {
            (api.PyErr_SetString)(
                api.exc_type_error,
                c"avocet.Buffer is created by Avocet".as_ptr(),
            );
        }
    }
    ptr::null_mut()
}

unsafe fn create_buffer_type(api: &Api) -> Obj {
    let mut slots = [
        PyTypeSlot {
            slot: PY_BF_GETBUFFER,
            pfunc: buffer_getbuffer as *mut c_void,
        },
        PyTypeSlot {
            slot: PY_BF_RELEASEBUFFER,
            pfunc: buffer_releasebuffer as *mut c_void,
        },
        PyTypeSlot {
            slot: PY_TP_DEALLOC,
            pfunc: buffer_dealloc as *mut c_void,
        },
        PyTypeSlot {
            slot: PY_TP_NEW,
            pfunc: buffer_new as *mut c_void,
        },
        PyTypeSlot {
            slot: PY_TP_DOC,
            pfunc: c"PEP 3118 view of an Avocet list (RFC-0004 §3.1)."
                .as_ptr()
                .cast_mut()
                .cast(),
        },
        PyTypeSlot {
            slot: 0,
            pfunc: ptr::null_mut(),
        },
    ];
    let mut spec = PyTypeSpec {
        name: c"avocet.Buffer".as_ptr(),
        basicsize: (api.object_basicsize + size_of::<BufferFields>()) as c_int,
        itemsize: 0,
        flags: PY_TPFLAGS_DEFAULT | PY_TPFLAGS_DISALLOW_INSTANTIATION | PY_TPFLAGS_IMMUTABLETYPE,
        slots: slots.as_mut_ptr(),
    };
    unsafe { (api.PyType_FromSpec)(&mut spec) }
}

fn buffer_format(kind: i64) -> Option<(&'static CStr, isize)> {
    Some(match kind {
        PY_KIND_F64 => (c"d", 8),
        PY_KIND_I64 => (c"q", 8),
        PY_KIND_U64 => (c"Q", 8),
        PY_KIND_F32 => (c"f", 4),
        PY_KIND_I32 => (c"i", 4),
        PY_KIND_U32 => (c"I", 4),
        PY_KIND_I16 => (c"h", 2),
        PY_KIND_U16 => (c"H", 2),
        PY_KIND_I8 => (c"b", 1),
        PY_KIND_U8 => (c"B", 1),
        PY_KIND_BOOL => (c"?", 1),
        _ => return None,
    })
}

/// Buffer protocol telemetry (tests assert that views are opened and released).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct PyBufferStats {
    pub exporters_created: u64,
    pub exporters_freed: u64,
    pub views_opened: u64,
    pub views_released: u64,
}

static STATS: Mutex<PyBufferStats> = Mutex::new(PyBufferStats {
    exporters_created: 0,
    exporters_freed: 0,
    views_opened: 0,
    views_released: 0,
});

fn bump_stat(f: impl FnOnce(&mut PyBufferStats)) {
    f(&mut STATS.lock().unwrap_or_else(|e| e.into_inner()));
}

/// Process-wide PEP 3118 exporter statistics.
pub fn py_buffer_stats() -> PyBufferStats {
    *STATS.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------------------------------------
// Entry points called by generated code
// ---------------------------------------------------------------------------------------------

/// Converts an Avocet value to a new Python reference for a call argument. Returns null (and
/// records the error for the consuming call) on failure.
///
/// # Safety
/// `value` must be a valid Avocet value of `kind` (heap kinds: live payload pointers).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_py_arg(value: i64, kind: i64) -> *mut PyObject {
    match with_gil(|api| unsafe { to_python(api, value, kind) }) {
        Ok(o) => o,
        Err(e) => {
            set_pending(e);
            ptr::null_mut()
        }
    }
}

/// Calls `module.path(*args)` and converts the result to `ret_kind`; returns a
/// `Result<T, PyError>` box. Consumes the argument references. `nargs = -1` reads the
/// attribute `module.path` without calling it (`math.pi`).
///
/// # Safety
/// `module` / `path` must be Avocet strings; `args` must point to `nargs` values returned by
/// [`avocet_py_arg`] (null entries mark failed conversions).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_py_call(
    module: *const u8,
    path: *const u8,
    args: *const *mut PyObject,
    nargs: i64,
    ret_kind: i64,
) -> *mut u8 {
    let args: &[Obj] = if nargs <= 0 || args.is_null() {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(args, nargs as usize) }
    };
    let (module, path) = unsafe { (avocet_str(module), avocet_str(path)) };
    let attr_only = nargs < 0;
    let r = with_gil(|api| unsafe {
        let release = |api: &Api| {
            for a in args {
                if !a.is_null() {
                    (api.Py_DecRef)(*a);
                }
            }
        };
        if args.iter().any(|a| a.is_null()) {
            release(api);
            return Err(take_pending()
                .unwrap_or_else(|| PyErrorData::new("TypeError", "argument conversion failed")));
        }
        let callable = match resolve_attr_path(api, module, path) {
            Ok(c) => c,
            Err(e) => {
                release(api);
                return Err(e);
            }
        };
        let out = if attr_only {
            callable
        } else if module == "builtins" && path == "eval" && args.len() == 1 {
            // `py.eval(src)`: there is no calling Python frame, so pass a fresh globals dict
            // (Python inserts `__builtins__` into it).
            let globals = (api.PyDict_New)();
            let out = if globals.is_null() {
                ptr::null_mut()
            } else {
                let out = call_obj(api, callable, &[args[0], globals]);
                (api.Py_DecRef)(globals);
                out
            };
            (api.Py_DecRef)(callable);
            out
        } else {
            let out = call_obj(api, callable, args);
            (api.Py_DecRef)(callable);
            out
        };
        release(api);
        if out.is_null() {
            return Err(fetch_error(api));
        }
        let v = from_python(api, out, ret_kind);
        (api.Py_DecRef)(out);
        v
    });
    if r.is_err() {
        // Conversion failures before Python loaded still leave a pending record.
        let _ = take_pending();
    }
    result_box(r)
}

/// `obj.attr(name)` → `Result<py.Object, PyError>`.
///
/// # Safety
/// `obj` must be a `py.Object` handle and `name` an Avocet string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_py_getattr(obj: *mut PyObject, name: *const u8) -> *mut u8 {
    let name = unsafe { avocet_str(name) };
    result_box(with_gil(|api| unsafe {
        let c = CString::new(name).map_err(|_| PyErrorData::new("ValueError", "NUL in name"))?;
        let o = raw_object(obj, api);
        let r = (api.PyObject_GetAttrString)(o, c.as_ptr());
        if r.is_null() {
            Err(fetch_error(api))
        } else {
            Ok(into_object_handle(r))
        }
    }))
}

/// `obj.to_f64()` / `.to_i64()` / `.to_str()` / `.to_f64_list()` … → `Result<T, PyError>`.
///
/// # Safety
/// `obj` must be a `py.Object` handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_py_convert(obj: *mut PyObject, kind: i64) -> *mut u8 {
    result_box(with_gil(|api| unsafe {
        let o = raw_object(obj, api);
        from_python(api, o, kind)
    }))
}

/// `obj.len()` → `Result<i64, PyError>` (`len(obj)`).
///
/// # Safety
/// `obj` must be a `py.Object` handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_py_len(obj: *mut PyObject) -> *mut u8 {
    result_box(with_gil(|api| unsafe {
        let o = raw_object(obj, api);
        let n = (api.PyObject_Size)(o);
        if n < 0 {
            Err(fetch_error(api))
        } else {
            Ok(n as i64)
        }
    }))
}

/// `py.as_buffer(list)` → `Result<py.Object, PyError>`: a `memoryview` over a zero-copy PEP 3118
/// exporter of the list's backing array. `elem_kind` is the static element kind.
///
/// # Safety
/// `list` must be a live Avocet list payload.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_py_as_buffer(list: *mut u8, elem_kind: i64) -> *mut u8 {
    unsafe { export_buffer(list, elem_kind, false) }
}

/// `py.as_writable_buffer(list)` returns a writable PEP 3118 view over an independent copy.
///
/// # Safety
/// `list` must be a live Avocet list payload of the given primitive element kind.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_py_as_writable_buffer(list: *mut u8, elem_kind: i64) -> *mut u8 {
    unsafe { export_buffer(list, elem_kind, true) }
}

unsafe fn export_buffer(list: *mut u8, elem_kind: i64, writable: bool) -> *mut u8 {
    result_box(with_gil(|api| unsafe {
        let Some((format, itemsize)) = buffer_format(elem_kind) else {
            (api.PyErr_SetString)(
                api.exc_type_error,
                c"Avocet buffers support lists of numbers and bools".as_ptr(),
            );
            return Err(fetch_error(api));
        };
        if list.is_null() {
            (api.PyErr_SetString)(api.exc_runtime_error, c"Avocet buffer: null list".as_ptr());
            return Err(fetch_error(api));
        }
        let len = (*list.cast::<AvocetList>()).len as isize;
        let snapshot = if writable {
            let words = crate::collections::list_elems_raw(list);
            Some(BufferStorage::snapshot(words, itemsize as usize)?)
        } else {
            None
        };
        let exporter = (api.PyType_GenericAlloc)(api.buffer_type, 0);
        if exporter.is_null() {
            return Err(fetch_error(api));
        }
        let (storage, stride) = if let Some(snapshot) = snapshot {
            (snapshot, itemsize)
        } else {
            crate::alloc::avocet_dup(list);
            // Python may release the list on another thread in either interpreter mode.
            crate::promote::avocet_promote_list_shallow(list);
            (BufferStorage::List(list), size_of::<i64>() as isize)
        };
        ptr::write(
            fields_of(api, exporter),
            BufferFields {
                storage,
                itemsize,
                stride,
                shape: len,
                exports: Mutex::new(0),
                format: format.as_ptr(),
            },
        );
        bump_stat(|s| s.exporters_created += 1);
        // Hand Python a `memoryview` (iterable, sliceable, accepted by NumPy without copying);
        // it holds one open view, so the list stays pinned while Python can read it.
        let view = (api.PyMemoryView_FromObject)(exporter);
        (api.Py_DecRef)(exporter);
        if view.is_null() {
            return Err(fetch_error(api));
        }
        if !writable {
            crate::alloc::export_audited_alloc(list);
        }
        Ok(into_object_handle(view))
    }))
}

/// `py.available()`: `true` when the CPython library loads and initializes.
#[unsafe(no_mangle)]
pub extern "C" fn avocet_py_available() -> bool {
    api().is_ok()
}

/// `py.free_threaded()`: `true` on a free-threaded (no-GIL) CPython build.
#[unsafe(no_mangle)]
pub extern "C" fn avocet_py_free_threaded() -> bool {
    api().is_ok_and(|a| a.free_threaded)
}

/// `py.version()`: `sys.version`, or the reason Python is unavailable.
#[unsafe(no_mangle)]
pub extern "C" fn avocet_py_version() -> *mut u8 {
    match api() {
        Ok(a) => new_avocet_str(&a.version),
        Err(e) => new_avocet_str(&format!("unavailable: {}", e.message)),
    }
}

/// `err.message()`.
///
/// # Safety
/// `err` must be a `PyError` handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_py_err_message(err: *const PyErrorData) -> *mut u8 {
    if err.is_null() {
        return new_avocet_str("");
    }
    new_avocet_str(unsafe { &(*err).message })
}

/// `err.type_name()` (`ValueError`, `ModuleNotFoundError`, `PythonUnavailable`, …).
///
/// # Safety
/// `err` must be a `PyError` handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_py_err_type(err: *const PyErrorData) -> *mut u8 {
    if err.is_null() {
        return new_avocet_str("");
    }
    new_avocet_str(unsafe { &(*err).type_name })
}

// Layout sanity: the exporter fields are pointer-aligned after any `object.__basicsize__`.
const _: () = assert!(align_of::<BufferFields>() == align_of::<usize>());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_free_threaded_interpreter_runs_with_the_gil_disabled() {
        if std::env::var("AVOCET_TEST_REQUIRE_PYTHON_FREETHREADED").as_deref() != Ok("1") {
            return;
        }
        assert!(avocet_py_available(), "embedded CPython is unavailable");
        assert!(
            avocet_py_free_threaded(),
            "embedded CPython must run without the GIL in this job"
        );
    }

    fn unwrap_result(r: *mut u8) -> Result<i64, PyErrorData> {
        let slots = r as *const i64;
        unsafe {
            if *slots == 0 {
                Ok(*slots.add(1))
            } else {
                let handle = *slots.add(1) as *mut u8;
                let error = (*(handle as *const PyErrorData)).clone();
                avocet_py_error_drop(handle);
                Err(error)
            }
        }
    }

    fn s(v: &str) -> *mut u8 {
        new_avocet_str(v)
    }

    /// Runs only where a CPython interpreter can be discovered.
    fn python() -> bool {
        if avocet_py_available() {
            return true;
        }
        eprintln!("skipping: {:?}", api().err());
        false
    }

    #[cfg(unix)]
    #[test]
    fn probe_finds_the_versioned_macos_framework_executable() {
        const FRAMEWORK_PROBE: &str = r#"
import contextlib, io, pathlib, sys, sysconfig, tempfile
with tempfile.TemporaryDirectory() as directory:
    root = pathlib.Path(directory)
    framework = root / 'Python3.framework'
    versioned = framework / 'Versions' / '3.12'
    (versioned / 'lib').mkdir(parents=True)
    library = versioned / 'Python3'
    library.touch()
    sys.platform = 'darwin'
    config = {'LIBDIR': str(versioned / 'lib'), 'LDLIBRARY': 'Python3',
              'PYTHONFRAMEWORK': 'Python3', 'PYTHONFRAMEWORKINSTALLDIR': str(framework),
              'VERSION': '3.12'}
    sysconfig.get_config_var = config.get
    for prefix in (versioned, root):
        sys.base_prefix = str(prefix)
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            exec(sys.argv[1])
        assert output.getvalue().splitlines()[1] == str(library), output.getvalue()
"#;
        let python = std::env::var_os("AVOCET_PYTHON").unwrap_or_else(|| "python3".into());
        let output = std::process::Command::new(python)
            .args(["-c", FRAMEWORK_PROBE, PROBE_SCRIPT])
            .output();
        let output = match output {
            Ok(output) => output,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => panic!("could not run the framework probe: {error}"),
        };
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn converts_scalars_and_exceptions_through_the_c_api() {
        if !python() {
            return;
        }
        // Reclaims the strings and lists the assertions leave behind (LSAN in CI).
        let _heap = crate::alloc::JitAllocScope::enter();
        let arg = unsafe { avocet_py_arg(16.0f64.to_bits() as i64, PY_KIND_F64) };
        let r = unsafe { avocet_py_call(s("math"), s("sqrt"), &arg, 1, PY_KIND_F64) };
        assert_eq!(unwrap_result(r).map(|b| f64::from_bits(b as u64)), Ok(4.0));

        let arg = unsafe { avocet_py_arg((-1.0f64).to_bits() as i64, PY_KIND_F64) };
        let r = unsafe { avocet_py_call(s("math"), s("sqrt"), &arg, 1, PY_KIND_F64) };
        let e = unwrap_result(r).unwrap_err();
        assert_eq!(e.type_name, "ValueError");
        // CPython 3.14 replaced "math domain error" with a message naming the input.
        assert!(
            e.message.contains("math domain error") || e.message.contains("nonnegative"),
            "{e:?}"
        );

        let r = unsafe { avocet_py_call(s("no_such_module_avocet"), s("f"), ptr::null(), 0, 0) };
        assert_eq!(
            unwrap_result(r).unwrap_err().type_name,
            "ModuleNotFoundError"
        );

        let arg = unsafe { avocet_py_arg(s("Avocet") as i64, PY_KIND_STR) };
        let r = unsafe { avocet_py_call(s("builtins"), s("len"), &arg, 1, PY_KIND_I32) };
        assert_eq!(unwrap_result(r), Ok(6));

        let r = unsafe { avocet_py_call(s("os"), s("path.join"), ptr::null(), 0, PY_KIND_STR) };
        assert_eq!(unwrap_result(r).unwrap_err().type_name, "TypeError");
    }

    #[test]
    fn exports_lists_zero_copy_through_pep_3118() {
        if !python() {
            return;
        }
        // Reclaims the strings and lists the assertions leave behind (LSAN in CI).
        let _heap = crate::alloc::JitAllocScope::enter();
        let list = avocet_list_new(3);
        for v in [1.5f64, 2.5, 5.0] {
            unsafe { avocet_list_push(list, v.to_bits() as i64) };
        }
        let data = unsafe { (*(list as *const AvocetList)).data };
        // `py.as_buffer` hands Python a memoryview over the exporter.
        let mv = unwrap_result(unsafe { avocet_py_as_buffer(list, PY_KIND_F64) }).unwrap();
        let fmt =
            unwrap_result(unsafe { avocet_py_getattr(mv as *mut PyObject, s("format")) }).unwrap();
        let fmt =
            unwrap_result(unsafe { avocet_py_convert(fmt as *mut PyObject, PY_KIND_STR) }).unwrap();
        assert_eq!(unsafe { avocet_str(fmt as *const u8) }, "d");
        assert_eq!(
            unsafe { crate::pin::avocet_pin_depth(list) },
            1,
            "an open view pins the list"
        );
        let total_arg = unsafe { avocet_py_arg(mv, PY_KIND_OBJECT) };
        let total = unwrap_result(unsafe {
            avocet_py_call(s("builtins"), s("sum"), &total_arg, 1, PY_KIND_F64)
        })
        .unwrap();
        assert_eq!(f64::from_bits(total as u64), 9.0);

        // Zero copy: bytes written into the Avocet slots are what Python reads.
        unsafe { *data = 7.0f64.to_bits() as i64 };
        let total_arg = unsafe { avocet_py_arg(mv, PY_KIND_OBJECT) };
        let total = unwrap_result(unsafe {
            avocet_py_call(s("builtins"), s("sum"), &total_arg, 1, PY_KIND_F64)
        })
        .unwrap();
        assert_eq!(f64::from_bits(total as u64), 14.5);
        // Rule 2: mutating the pinned list copies it first; Python keeps the stable old bytes.
        unsafe { crate::collections::avocet_list_set(list, 1, 100.0f64.to_bits() as i64) };
        let total_arg = unsafe { avocet_py_arg(mv, PY_KIND_OBJECT) };
        let total = unwrap_result(unsafe {
            avocet_py_call(s("builtins"), s("sum"), &total_arg, 1, PY_KIND_F64)
        })
        .unwrap();
        assert_eq!(f64::from_bits(total as u64), 14.5);
        assert_eq!(
            unsafe { crate::collections::avocet_list_get(list, 1) },
            100.0f64.to_bits() as i64
        );

        let release_arg = unsafe { avocet_py_arg(mv, PY_KIND_OBJECT) };
        let _ = unwrap_result(unsafe {
            avocet_py_call(
                s("builtins"),
                s("memoryview.release"),
                &release_arg,
                1,
                PY_KIND_UNIT,
            )
        })
        .unwrap();
        assert_eq!(
            unsafe { crate::pin::avocet_pin_depth(list) },
            0,
            "release unpins"
        );
        unsafe { crate::collections::avocet_list_drop(list) };

        // Narrow elements are exported with an 8-byte stride.
        let f32s = avocet_list_new(2);
        for v in [1.25f32, -2.0] {
            unsafe { avocet_list_push(f32s, i64::from(v.to_bits())) };
        }
        let mv2 = unwrap_result(unsafe { avocet_py_as_buffer(f32s, PY_KIND_F32) }).unwrap();
        let strides =
            unwrap_result(unsafe { avocet_py_getattr(mv2 as *mut PyObject, s("strides")) })
                .unwrap();
        let strides = unwrap_result(unsafe {
            avocet_py_convert(strides as *mut PyObject, PY_KIND_LIST | PY_KIND_I64)
        })
        .unwrap();
        assert_eq!(
            unsafe { crate::collections::list_elems_raw(strides as *const u8) },
            &[8]
        );
        let tl = unsafe { avocet_py_arg(mv2, PY_KIND_OBJECT) };
        let items = unwrap_result(unsafe {
            avocet_py_call(
                s("builtins"),
                s("memoryview.tolist"),
                &tl,
                1,
                PY_KIND_LIST | PY_KIND_F32,
            )
        })
        .unwrap();
        let got: Vec<f32> = unsafe { crate::collections::list_elems_raw(items as *const u8) }
            .iter()
            .map(|b| f32::from_bits(*b as u32))
            .collect();
        assert_eq!(got, [1.25, -2.0]);
        assert!(py_buffer_stats().views_opened >= 2);
        unsafe { crate::collections::avocet_list_drop(f32s) };
    }

    #[test]
    fn writable_buffer_keeps_a_private_snapshot() {
        if !python() {
            return;
        }
        let _heap = crate::alloc::JitAllocScope::enter();
        let original = avocet_list_new(2);
        for value in [2.0f32, -3.0] {
            unsafe { avocet_list_push(original, i64::from(value.to_bits())) };
        }
        let view =
            unwrap_result(unsafe { avocet_py_as_writable_buffer(original, PY_KIND_F32) }).unwrap();
        let args = [
            unsafe { avocet_py_arg(view, PY_KIND_OBJECT) },
            unsafe { avocet_py_arg(1, PY_KIND_I64) },
            unsafe { avocet_py_arg(4.5f64.to_bits() as i64, PY_KIND_F64) },
        ];
        let changed = unsafe {
            avocet_py_call(
                s("operator"),
                s("setitem"),
                args.as_ptr(),
                args.len() as i64,
                PY_KIND_UNIT,
            )
        };
        assert_eq!(unwrap_result(changed), Ok(0));
        let arg = unsafe { avocet_py_arg(view, PY_KIND_OBJECT) };
        let sum = unsafe { avocet_py_call(s("builtins"), s("sum"), &arg, 1, PY_KIND_F64) };
        assert_eq!(
            unwrap_result(sum).map(|bits| f64::from_bits(bits as u64)),
            Ok(6.5)
        );
        assert_eq!(
            unsafe { crate::collections::avocet_list_get(original, 1) },
            i64::from((-3.0f32).to_bits())
        );
        assert_eq!(unsafe { crate::pin::avocet_pin_depth(original) }, 0);
    }

    #[test]
    fn only_runtime_can_construct_the_exporter() {
        if !python() {
            return;
        }
        let rejected = with_gil(|api| unsafe {
            let obj = call_obj(api, api.buffer_type, &[]);
            assert!(obj.is_null());
            Ok(fetch_error(api))
        })
        .unwrap();
        assert_eq!(rejected.type_name, "TypeError");
    }

    #[test]
    fn python_can_retain_and_release_buffers_after_the_jit_scope() {
        if !python() {
            return;
        }
        for writable in [false, true] {
            let scope = crate::alloc::JitAllocScope::enter();
            let view = unsafe {
                let list = avocet_list_new(2);
                avocet_list_push(list, 17);
                avocet_list_push(list, 42);
                let result = export_buffer(list, PY_KIND_I64, writable);
                let handle = unwrap_result(result).unwrap() as Obj;
                crate::collections::avocet_tagged_drop(result, 1);
                let view = with_gil(|api| {
                    let view = raw_object(handle, api);
                    (api.Py_IncRef)(view);
                    Ok(view as usize)
                })
                .unwrap();
                avocet_py_object_drop(handle.cast());
                assert_eq!(crate::collections::avocet_list_drop(list), writable);
                view
            };
            assert_eq!(scope.reclaim_and_finish().reclaimed_on_teardown, 0);

            std::thread::spawn(move || {
                let release_scope = crate::alloc::AuditScope::enter();
                let frees_before = crate::alloc::alloc_stats().free_count;
                let value = with_gil(|api| unsafe {
                    let view = view as Obj;
                    let item = (api.PySequence_GetItem)(view, 1);
                    (api.Py_DecRef)(view);
                    if item.is_null() {
                        return Err(fetch_error(api));
                    }
                    let value = (api.PyLong_AsLongLong)(item);
                    (api.Py_DecRef)(item);
                    Ok(value)
                })
                .unwrap();
                assert_eq!(value, 42);
                // Free-threaded CPython can defer an object's final deallocation to its owner.
                if !avocet_py_free_threaded() {
                    assert_eq!(
                        crate::alloc::alloc_stats().free_count - frees_before,
                        u64::from(!writable)
                    );
                }
                assert_eq!(release_scope.finish().double_free_attempts, 0);
            })
            .join()
            .unwrap();
        }
    }
}
