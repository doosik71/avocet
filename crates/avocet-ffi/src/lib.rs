//! Avocet zero-cost C / Python FFI binder (RFC-0004).
//!
//! - [`cheader`]: a C header projector with no external dependencies (Weeks 41–42). It reads
//!   function prototypes, `typedef` chains, integer `#define`s and enumerators, and `c_layout`
//!   struct layouts per target data model ([`CTarget`]). The HIR type checker, the MIR FFI safety
//!   pass (`E6022`) and the Cranelift C ABI code generator are all built on it.
//! - [`pystub`]: `.pyi` stub projector for `use py "module"` (Week 43): overloads, PEP 695
//!   generics and re-exports across stub files, resolved on the host interpreter's `sys.path`.
//! - [`query`]: MCP `avocet_query_symbol("c:<header>:<symbol>")` descriptions, which pair each C
//!   declaration with its projected Avocet type.
//! - [`resource`]: RFC-0004 §4 resource-pairing table (`*_open` → `*_close`, `malloc` → `free`, …)
//!   driving the `W6030 (missing_ffi_defer)` lint.
//! - Shared names of the built-in `ffi.*` namespace types (`ffi.Ptr<T>`, `ffi.View<T>`,
//!   `ffi.PinGuard<T>`, `ffi.CStr`).

pub mod cheader;
pub mod pystub;
pub mod query;
pub mod resource;

pub use cheader::{
    CField, CFnSig, CHeader, CParam, CStruct, CTarget, CType, default_link_library, load_c_header,
    parse_c_header, parse_c_header_for, resolve_header,
};
pub use pystub::{
    PyFnSig, PyFunction, PyParam, PyParamKind, PyStubFile, PyStubSet, PySymbol, PyType,
    host_python_candidates, host_python_sys_path, parse_py_stub,
};
pub use query::{
    CFieldInfo, CParamInfo, CSymbolInfo, PyParamInfo, PySymbolInfo, avocet_surface_type,
    describe_c_symbol, describe_py_symbol,
};
pub use resource::{ResourceRole, classify_resource_fn, is_matching_release};

/// `ffi.Ptr<T>`: raw non-owning C pointer. C `T*` returns project to `ffi.Ptr<T>?` (nullable).
pub const FFI_PTR: &str = "ffi.Ptr";
/// `ffi.View<T>`: zero-copy, non-owning view of foreign memory (second-class, cannot escape).
pub const FFI_VIEW: &str = "ffi.View";
/// `ffi.PinGuard<T>`: explicit long-lived pin (`ffi.pin(buf)`), released via `defer g.release()`.
pub const FFI_PIN_GUARD: &str = "ffi.PinGuard";
/// `ffi.CStr`: NUL-terminated C string borrowed from an Avocet `str` (`s.as_c_str()`).
pub const FFI_CSTR: &str = "ffi.CStr";

/// `py.Object`: dynamic handle to a CPython object (owned reference held by the runtime).
pub const PY_OBJECT: &str = "py.Object";
/// `PyError`: a Python exception converted at the call boundary (`Result<T, PyError>`).
pub const PY_ERROR: &str = "PyError";
/// Module name recorded on HIR/MIR calls to the built-in `py.*` namespace (`py.as_buffer`, …).
pub const PY_BUILTIN_MODULE: &str = "py";

/// Module path prefix recorded for `use c "header.h"` imports (`c:header.h`).
pub const C_MODULE_PREFIX: &str = "c:";
/// Module path prefix recorded for `use py "module"` imports (`py:module`).
pub const PY_MODULE_PREFIX: &str = "py:";
/// Module name recorded on HIR/MIR calls to the built-in `ffi.*` namespace.
pub const FFI_BUILTIN_MODULE: &str = "ffi";

/// Returns `true` if `module` names a foreign (`use c` / `use py`) import.
pub fn is_foreign_module(module: &str) -> bool {
    module.starts_with(C_MODULE_PREFIX) || module.starts_with(PY_MODULE_PREFIX)
}

/// Returns `true` if a qualified CFG callee name (`module.fn`) targets a foreign function.
pub fn is_foreign_callee(callee: &str) -> bool {
    is_foreign_module(callee)
}

/// Splits a qualified foreign callee `c:sqlite3.h.sqlite3_open` into
/// `("c:sqlite3.h", "sqlite3_open")`.
pub fn split_foreign_callee(callee: &str) -> Option<(&str, &str)> {
    if !is_foreign_callee(callee) {
        return None;
    }
    let (module, name) = callee.rsplit_once('.')?;
    Some((module, name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreign_callee_split() {
        assert_eq!(
            split_foreign_callee("c:sqlite3.h.sqlite3_open"),
            Some(("c:sqlite3.h", "sqlite3_open"))
        );
        assert_eq!(
            split_foreign_callee("py:numpy.mean"),
            Some(("py:numpy", "mean"))
        );
        assert_eq!(split_foreign_callee("std.fs.read"), None);
        assert!(is_foreign_module("c:stdlib.h"));
        assert!(!is_foreign_module("ffi"));
    }
}
pub mod dlpack;
