//! Header symbol lookup for MCP `avocet_query_symbol("c:<header>:<symbol>")` (RFC-0004 §5).
//!
//! Renders a scanned C declaration together with the exact Avocet surface type the compiler
//! projects for it, so AI agents can write wrapper-free `ffi { ... }` calls without opening the
//! header: nullable `T*` returns (`E6022`), the `str.as_c_str()` hint for `char*` parameters,
//! and the `defer` release paired with resource creators (`W6030`).

use serde::Serialize;

use crate::cheader::{CHeader, CType};
use crate::pystub::{PyParamKind, PyStubSet, PySymbol, PyType};
use crate::resource::{ResourceRole, classify_resource_fn};

/// Avocet type the HIR projects for a C type (`T*` returns are nullable `ffi.Ptr<T>?`).
pub fn avocet_surface_type(ct: &CType, is_return: bool) -> String {
    match ct {
        CType::Ptr { pointee, .. } => {
            let inner = match pointee.as_ref() {
                CType::Void => "u8".to_string(),
                other => avocet_surface_type(other, false),
            };
            let ptr = format!("ffi.Ptr<{inner}>");
            if is_return { format!("{ptr}?") } else { ptr }
        }
        CType::Void => "()".to_string(),
        CType::Bool => "bool".to_string(),
        CType::Char {
            signed: Some(false),
        } => "u8".to_string(),
        CType::Char { .. } => "i8".to_string(),
        CType::Int { bits, signed } => {
            let b = match bits {
                8 | 16 | 32 => *bits,
                _ => 64,
            };
            format!("{}{b}", if *signed { "i" } else { "u" })
        }
        CType::Float => "f32".to_string(),
        CType::Double => "f64".to_string(),
        CType::Named(n) => n.clone(),
        CType::Unknown(k) if k == "fn_ptr" => "<C function pointer: pass none>".to_string(),
        CType::Array { .. } | CType::Unknown(_) => "<unchecked>".to_string(),
    }
}

/// One projected parameter.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CParamInfo {
    pub name: Option<String>,
    pub c_type: String,
    pub avocet_type: String,
}

/// One projected struct field.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CFieldInfo {
    pub name: String,
    pub c_type: String,
    pub avocet_type: String,
    pub offset: u64,
}

/// Result of a C symbol query.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CSymbolInfo {
    Function {
        name: String,
        c_signature: String,
        avocet_signature: String,
        params: Vec<CParamInfo>,
        returns: String,
        /// `true` when the result is `ffi.Ptr<T>?` and must be checked (`E6022`).
        nullable_return: bool,
        /// `defer` release suggested for resource creators (`W6030`), e.g. `sqlite3_close`.
        #[serde(skip_serializing_if = "Option::is_none")]
        paired_release: Option<String>,
        usage: String,
    },
    Struct {
        name: String,
        c_definition: String,
        size: u64,
        align: u64,
        fields: Vec<CFieldInfo>,
    },
    Constant {
        name: String,
        value: i64,
        avocet_type: String,
    },
    Typedef {
        name: String,
        c_type: String,
        avocet_type: String,
    },
    /// Opaque handle (`typedef struct sqlite3 sqlite3;`): usable only behind `ffi.Ptr<T>`.
    OpaqueType { name: String, avocet_type: String },
    /// Whole-header summary when no symbol is given.
    Header {
        functions: usize,
        structs: usize,
        constants: usize,
        types: usize,
        sample_functions: Vec<String>,
    },
}

/// Looks up `symbol` (or summarizes the header when `None`). `alias` is the import alias used in
/// the generated usage example (`sqlite` for `use c "sqlite3.h" as sqlite`).
pub fn describe_c_symbol(
    header: &CHeader,
    symbol: Option<&str>,
    alias: &str,
) -> Option<CSymbolInfo> {
    let Some(name) = symbol else {
        return Some(CSymbolInfo::Header {
            functions: header.functions.len(),
            structs: header.structs.len(),
            constants: header.constants.len(),
            types: header.types.len(),
            sample_functions: header.functions.keys().take(12).cloned().collect(),
        });
    };
    if let Some(sig) = header.function(name) {
        let params: Vec<CParamInfo> = sig
            .params
            .iter()
            .map(|p| CParamInfo {
                name: p.name.clone(),
                c_type: p.ty.to_c_string(),
                avocet_type: avocet_surface_type(&p.ty, false),
            })
            .collect();
        let returns = avocet_surface_type(&sig.ret, true);
        let rendered_params: Vec<String> = params
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let n = p.name.clone().unwrap_or_else(|| format!("arg{i}"));
                format!("{n}: {}", p.avocet_type)
            })
            .collect();
        let args: Vec<String> = sig
            .params
            .iter()
            .enumerate()
            .map(|(i, p)| example_arg(&p.ty, p.name.as_deref(), i))
            .collect();
        let call = format!("ffi {{ {alias}.{name}({}) }}", args.join(", "));
        let nullable_return = sig.ret.is_pointer();
        let usage = if nullable_return {
            format!("let p = {call} ?? return none")
        } else if sig.ret == CType::Void {
            call
        } else {
            format!("let r = {call}")
        };
        let paired_release = match classify_resource_fn(name) {
            Some(ResourceRole::Creator { suggested_release }) => header
                .function(&suggested_release)
                .map(|_| suggested_release),
            _ => None,
        };
        return Some(CSymbolInfo::Function {
            name: name.to_string(),
            c_signature: sig.to_c_string(),
            avocet_signature: format!("fn {name}({}) -> {returns}", rendered_params.join(", ")),
            params,
            returns,
            nullable_return,
            paired_release,
            usage,
        });
    }
    if let Some(s) = header.struct_layout(name) {
        return Some(CSymbolInfo::Struct {
            name: name.to_string(),
            c_definition: s.to_c_string(),
            size: s.size,
            align: s.align,
            fields: s
                .fields
                .iter()
                .map(|f| CFieldInfo {
                    name: f.name.clone(),
                    c_type: f.ty.to_c_string(),
                    avocet_type: avocet_surface_type(&f.ty, true),
                    offset: f.offset,
                })
                .collect(),
        });
    }
    if let Some(value) = header.constant(name) {
        return Some(CSymbolInfo::Constant {
            name: name.to_string(),
            value,
            avocet_type: if i32::try_from(value).is_ok() {
                "i32"
            } else {
                "i64"
            }
            .to_string(),
        });
    }
    if let Some(t) = header.typedefs.get(name) {
        return Some(CSymbolInfo::Typedef {
            name: name.to_string(),
            c_type: t.to_c_string(),
            avocet_type: avocet_surface_type(t, false),
        });
    }
    if header.types.contains(name) {
        return Some(CSymbolInfo::OpaqueType {
            name: name.to_string(),
            avocet_type: format!("ffi.Ptr<{alias}.{name}>"),
        });
    }
    None
}

/// One parameter of a Python stub signature with its Avocet projection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PyParamInfo {
    pub name: String,
    pub annotation: Option<String>,
    pub avocet_type: String,
    pub has_default: bool,
    /// Keyword-only parameters (after `*`) cannot be passed from Avocet's positional calls.
    pub keyword_only: bool,
}

/// Result of a `py:` symbol query.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PySymbolInfo {
    Function {
        name: String,
        /// Every `@overload` as written in the stub.
        stub_signatures: Vec<String>,
        avocet_signature: String,
        params: Vec<PyParamInfo>,
        /// `Result<T, PyError>` with the stub-projected `T`.
        returns: String,
        /// `true` when `T` is `py.Object`: annotate the binding (`let m: f64 = ...?`) to convert.
        contextual_return: bool,
        usage: String,
    },
    Constant {
        name: String,
        annotation: String,
        returns: String,
        usage: String,
    },
    Class {
        name: String,
        usage: String,
    },
    Module {
        name: String,
        public_names: usize,
        sample_names: Vec<String>,
    },
}

fn py_result_str(t: &PyType) -> String {
    format!("Result<{}, PyError>", t.avocet_name())
}

/// Looks `symbol` (dotted paths allowed: `linalg.norm`) up in the stubs of `module`, or
/// summarizes the module when `symbol` is `None`. `alias` names the import in usage examples.
pub fn describe_py_symbol(
    stubs: &mut PyStubSet,
    module: &str,
    symbol: Option<&str>,
    alias: &str,
) -> Option<PySymbolInfo> {
    let Some(name) = symbol else {
        let names = stubs.file(module)?.public_names();
        return Some(PySymbolInfo::Module {
            name: module.to_string(),
            public_names: names.len(),
            sample_names: names.into_iter().take(16).collect(),
        });
    };
    match stubs.lookup(module, name)? {
        PySymbol::Function(f) => {
            let first = f.overloads.first()?;
            let mut params: Vec<PyParamInfo> = Vec::new();
            let mut positional_idx = 0;
            for p in &first.params {
                if p.kind == PyParamKind::VarKwargs {
                    continue;
                }
                // Positional slots use the projection every overload agrees on.
                let ty = if p.kind == PyParamKind::Positional {
                    let agreed = f.param_ty(positional_idx);
                    positional_idx += 1;
                    agreed.unwrap_or_else(|| PyType::Object("Any".to_string()))
                } else {
                    p.ty.clone()
                };
                params.push(PyParamInfo {
                    name: p.name.clone(),
                    annotation: p.annotation.clone(),
                    avocet_type: ty.avocet_name(),
                    has_default: p.has_default,
                    keyword_only: p.kind == PyParamKind::KeywordOnly,
                });
            }
            let ret = f.ret();
            let contextual_return = matches!(ret, PyType::Object(_));
            let required: Vec<&PyParamInfo> = params
                .iter()
                .filter(|p| !p.has_default && !p.keyword_only)
                .collect();
            let rendered: Vec<String> = params
                .iter()
                .filter(|p| !p.keyword_only)
                .map(|p| format!("{}: {}", p.name, p.avocet_type))
                .collect();
            let call_args: Vec<&str> = required.iter().map(|p| p.name.as_str()).collect();
            let binding = if contextual_return {
                "let r: f64".to_string()
            } else if ret == PyType::NoneType {
                String::new()
            } else {
                "let r".to_string()
            };
            let call = format!("{alias}.{name}({})?", call_args.join(", "));
            Some(PySymbolInfo::Function {
                name: name.to_string(),
                stub_signatures: f.overloads.iter().map(|o| o.to_py_string()).collect(),
                avocet_signature: format!(
                    "fn {name}({}) -> {}",
                    rendered.join(", "),
                    py_result_str(&ret)
                ),
                params,
                returns: py_result_str(&ret),
                contextual_return,
                usage: if binding.is_empty() {
                    call
                } else {
                    format!("{binding} = {call}")
                },
            })
        }
        PySymbol::Constant { annotation, ty } => Some(PySymbolInfo::Constant {
            name: name.to_string(),
            annotation,
            returns: py_result_str(&ty),
            usage: format!("let v = {alias}.{name}?"),
        }),
        PySymbol::Class(c) => Some(PySymbolInfo::Class {
            usage: format!("let obj: py.Object = {alias}.{name}(...)?"),
            name: c,
        }),
        PySymbol::Module(m) => {
            let names = stubs.file(&m).map(|f| f.public_names()).unwrap_or_default();
            Some(PySymbolInfo::Module {
                name: m,
                public_names: names.len(),
                sample_names: names.into_iter().take(16).collect(),
            })
        }
    }
}

fn example_arg(ty: &CType, name: Option<&str>, idx: usize) -> String {
    let n = name.map_or_else(|| format!("arg{idx}"), str::to_string);
    match ty {
        CType::Ptr { pointee, .. } => match pointee.as_ref() {
            CType::Char { .. } => format!("{n}.as_c_str()"),
            CType::Ptr { .. } => format!("ffi.addr_of({n})"),
            _ => n,
        },
        CType::Unknown(k) if k == "fn_ptr" => "none".to_string(),
        _ => n,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cheader::parse_c_header;

    const HDR: &str = r#"
#define SQLITE_ROW 100
typedef struct sqlite3 sqlite3;
typedef long long int sqlite_int64;
typedef struct { int x; double y; } point_t;
const char *sqlite3_libversion(void);
int sqlite3_open(const char *filename, sqlite3 **ppDb);
int sqlite3_close(sqlite3*);
"#;

    #[test]
    fn describes_functions_with_projected_avocet_signatures() {
        let h = parse_c_header(HDR);
        let Some(CSymbolInfo::Function {
            avocet_signature,
            nullable_return,
            paired_release,
            usage,
            ..
        }) = describe_c_symbol(&h, Some("sqlite3_open"), "sqlite")
        else {
            panic!("expected a function");
        };
        assert_eq!(
            avocet_signature,
            "fn sqlite3_open(filename: ffi.Ptr<i8>, ppDb: ffi.Ptr<ffi.Ptr<sqlite3>>) -> i32"
        );
        assert!(!nullable_return);
        assert_eq!(paired_release.as_deref(), Some("sqlite3_close"));
        assert_eq!(
            usage,
            "let r = ffi { sqlite.sqlite3_open(filename.as_c_str(), ffi.addr_of(ppDb)) }"
        );

        let Some(CSymbolInfo::Function { returns, usage, .. }) =
            describe_c_symbol(&h, Some("sqlite3_libversion"), "sqlite")
        else {
            panic!("expected a function");
        };
        assert_eq!(returns, "ffi.Ptr<i8>?");
        assert!(usage.ends_with("?? return none"));
    }

    #[test]
    fn describes_structs_constants_typedefs_and_opaque_handles() {
        let h = parse_c_header(HDR);
        assert!(matches!(
            describe_c_symbol(&h, Some("point_t"), "c"),
            Some(CSymbolInfo::Struct {
                size: 16,
                align: 8,
                ..
            })
        ));
        assert_eq!(
            describe_c_symbol(&h, Some("SQLITE_ROW"), "sqlite"),
            Some(CSymbolInfo::Constant {
                name: "SQLITE_ROW".to_string(),
                value: 100,
                avocet_type: "i32".to_string()
            })
        );
        assert!(matches!(
            describe_c_symbol(&h, Some("sqlite_int64"), "sqlite"),
            Some(CSymbolInfo::Typedef { avocet_type, .. }) if avocet_type == "i64"
        ));
        assert!(matches!(
            describe_c_symbol(&h, Some("sqlite3"), "sqlite"),
            Some(CSymbolInfo::OpaqueType { avocet_type, .. }) if avocet_type == "ffi.Ptr<sqlite.sqlite3>"
        ));
        assert!(matches!(
            describe_c_symbol(&h, None, "sqlite"),
            Some(CSymbolInfo::Header { functions: 3, .. })
        ));
        assert_eq!(describe_c_symbol(&h, Some("nope"), "sqlite"), None);
    }

    #[test]
    fn describes_python_stub_symbols() {
        let dir = std::env::temp_dir().join(format!("avocet_pyquery_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("geo.pyi"),
            "pi: float
class Point: ...
def dist(a: float, b: float = 0.0, *, unit: str = \"m\") -> float: ...
def load(path: str) -> object: ...
",
        )
        .unwrap();
        let mut stubs = PyStubSet::with_dirs_only(vec![dir.clone()]);
        let Some(PySymbolInfo::Function {
            avocet_signature,
            returns,
            contextual_return,
            usage,
            params,
            ..
        }) = describe_py_symbol(&mut stubs, "geo", Some("dist"), "geo")
        else {
            panic!("expected a function");
        };
        assert_eq!(
            avocet_signature,
            "fn dist(a: f64, b: f64) -> Result<f64, PyError>"
        );
        assert_eq!(returns, "Result<f64, PyError>");
        assert!(!contextual_return);
        assert_eq!(usage, "let r = geo.dist(a)?");
        assert!(params[2].keyword_only);
        assert!(matches!(
            describe_py_symbol(&mut stubs, "geo", Some("load"), "geo"),
            Some(PySymbolInfo::Function { contextual_return: true, ref usage, .. }) if usage == "let r: f64 = geo.load(path)?"
        ));
        assert!(matches!(
            describe_py_symbol(&mut stubs, "geo", Some("pi"), "geo"),
            Some(PySymbolInfo::Constant { ref returns, .. }) if returns == "Result<f64, PyError>"
        ));
        assert!(matches!(
            describe_py_symbol(&mut stubs, "geo", Some("Point"), "geo"),
            Some(PySymbolInfo::Class { .. })
        ));
        assert!(matches!(
            describe_py_symbol(&mut stubs, "geo", None, "geo"),
            Some(PySymbolInfo::Module {
                public_names: 4,
                ..
            })
        ));
        assert_eq!(
            describe_py_symbol(&mut stubs, "geo", Some("nope"), "geo"),
            None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
