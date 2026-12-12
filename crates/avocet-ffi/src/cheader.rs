//! Dependency-free C header projector for `use c "header.h"` (RFC-0004 §2).
//!
//! The scanner understands the subset of C that public library headers use for their API
//! surface:
//!
//! - function prototypes (`const`, pointers, arrays, variadic `...`, function-pointer params),
//! - `typedef` chains (`typedef long long sqlite_int64; typedef sqlite_int64 sqlite3_int64;`),
//! - `c_layout` struct bodies with C ABI field offsets, size and alignment per [`CTarget`],
//! - object-like `#define NAME <integer constant expression>` macros (`SQLITE_ROW`,
//!   `SQLITE_IOERR_READ (SQLITE_IOERR | (1<<8))`),
//! - `extern "C" { ... }` guards and ALL-CAPS export / calling-convention macros
//!   (`SQLITE_API`, `SQLITE_APICALL`, `ZEXPORT`), which carry no type information.
//!
//! Conditional compilation is not evaluated: both arms of `#ifdef` are scanned and later
//! declarations win, which matches how real headers spell the same API for different
//! compilers. Anything the scanner cannot classify becomes [`CType::Unknown`], which the HIR
//! projects to an unchecked type so a partially understood header never produces
//! false-positive errors.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::{fs, io};

use serde::{Deserialize, Serialize};

/// Projected C type of a parameter, return value, typedef or struct field.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CType {
    Void,
    Bool,
    /// `char` family; `signed: None` for plain `char` (C-string byte).
    Char {
        signed: Option<bool>,
    },
    Int {
        bits: u8,
        signed: bool,
    },
    Float,
    Double,
    /// `struct X`, `enum X`, or a typedef name such as `sqlite3` or `FILE`.
    Named(String),
    Ptr {
        pointee: Box<CType>,
        is_const: bool,
    },
    /// Fixed-size inline array (struct fields only; parameters decay to pointers).
    Array {
        elem: Box<CType>,
        len: u64,
    },
    /// Function pointers, unions, or anything the scanner cannot classify.
    Unknown(String),
}

impl CType {
    /// Returns `true` for any pointer type (`T*`, `T**`, ...).
    pub fn is_pointer(&self) -> bool {
        matches!(self, Self::Ptr { .. })
    }

    /// Returns `true` for pointer-sized values passed in an integer register: data pointers
    /// and function pointers (`Unknown("fn_ptr")`).
    pub fn is_pointer_like(&self) -> bool {
        matches!(self, Self::Ptr { .. })
            || matches!(self, Self::Unknown(k) if matches!(k.as_str(), "fn_ptr" | "i64_context_callback"))
    }

    /// Renders the type back in C syntax (used by MCP / diagnostics context symbols).
    pub fn to_c_string(&self) -> String {
        match self {
            Self::Void => "void".to_string(),
            Self::Bool => "bool".to_string(),
            Self::Char { signed: None } => "char".to_string(),
            Self::Char { signed: Some(true) } => "signed char".to_string(),
            Self::Char {
                signed: Some(false),
            } => "unsigned char".to_string(),
            Self::Int { bits, signed } => {
                format!("{}int{bits}_t", if *signed { "" } else { "u" })
            }
            Self::Float => "float".to_string(),
            Self::Double => "double".to_string(),
            Self::Named(n) => n.clone(),
            Self::Ptr { pointee, is_const } => {
                if *is_const {
                    format!("const {}*", pointee.to_c_string())
                } else {
                    format!("{}*", pointee.to_c_string())
                }
            }
            Self::Array { elem, len } => format!("{}[{len}]", elem.to_c_string()),
            Self::Unknown(raw) => raw.clone(),
        }
    }
}

/// C data model of the compilation target (`long` and pointer widths).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CTarget {
    pub pointer_bits: u8,
    pub long_bits: u8,
}

impl CTarget {
    /// LP64 (Linux/macOS/BSD 64-bit).
    pub const LP64: Self = Self {
        pointer_bits: 64,
        long_bits: 64,
    };
    /// LLP64 (64-bit Windows: `long` stays 32-bit).
    pub const LLP64: Self = Self {
        pointer_bits: 64,
        long_bits: 32,
    };
    /// ILP32 (`wasm32`, 32-bit ARM/x86).
    pub const ILP32: Self = Self {
        pointer_bits: 32,
        long_bits: 32,
    };

    /// Data model of the machine running the compiler.
    pub fn host() -> Self {
        if cfg!(target_pointer_width = "32") {
            Self::ILP32
        } else if cfg!(windows) {
            Self::LLP64
        } else {
            Self::LP64
        }
    }

    /// Data model of an LLVM / Cranelift target triple (`x86_64-pc-windows-msvc`,
    /// `aarch64-unknown-linux-gnu`, `wasm32-wasip2`, ...).
    pub fn from_triple(triple: &str) -> Self {
        let arch = triple.split('-').next().unwrap_or("");
        let is_32 = matches!(
            arch,
            "wasm32" | "i386" | "i586" | "i686" | "x86" | "arm" | "armv7" | "thumbv7em" | "riscv32"
        ) || arch.starts_with("armv7")
            || arch.starts_with("riscv32");
        if is_32 {
            Self::ILP32
        } else if triple.contains("windows") {
            Self::LLP64
        } else {
            Self::LP64
        }
    }

    fn pointer_bytes(self) -> u64 {
        u64::from(self.pointer_bits / 8)
    }
}

impl Default for CTarget {
    fn default() -> Self {
        Self::host()
    }
}

/// One parameter of a C function prototype.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CParam {
    pub name: Option<String>,
    pub ty: CType,
}

/// A C function prototype projected from a header.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CFnSig {
    pub name: String,
    pub params: Vec<CParam>,
    pub ret: CType,
    pub variadic: bool,
}

impl CFnSig {
    /// A synchronous callback, followed by its opaque context and one signed word.
    pub fn is_i64_callback_bridge(&self) -> bool {
        let [callback, context, value] = self.params.as_slice() else {
            return false;
        };
        !self.variadic
            && matches!(&callback.ty, CType::Unknown(kind) if kind == "i64_context_callback")
            && matches!(&context.ty, CType::Ptr { pointee, .. } if **pointee == CType::Void)
            && matches!(
                value.ty,
                CType::Int {
                    bits: 64,
                    signed: true
                }
            )
            && matches!(
                self.ret,
                CType::Int {
                    bits: 64,
                    signed: true
                }
            )
    }

    /// Renders the prototype in C syntax, e.g. `int sqlite3_open(const char* filename, sqlite3** ppDb)`.
    pub fn to_c_string(&self) -> String {
        let mut params: Vec<String> = self
            .params
            .iter()
            .map(|p| match &p.name {
                Some(n) => format!("{} {n}", p.ty.to_c_string()),
                None => p.ty.to_c_string(),
            })
            .collect();
        if self.variadic {
            params.push("...".to_string());
        }
        if params.is_empty() {
            params.push("void".to_string());
        }
        format!(
            "{} {}({})",
            self.ret.to_c_string(),
            self.name,
            params.join(", ")
        )
    }
}

/// One field of a `c_layout` struct.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CField {
    pub name: String,
    pub ty: CType,
    /// Byte offset from the start of the struct (C ABI natural alignment).
    pub offset: u64,
}

/// A C struct with a fully known `c_layout` (no bitfields, unions or unknown members).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CStruct {
    pub name: String,
    pub fields: Vec<CField>,
    pub size: u64,
    pub align: u64,
}

impl CStruct {
    pub fn field(&self, name: &str) -> Option<&CField> {
        self.fields.iter().find(|f| f.name == name)
    }

    /// Renders the struct in C syntax with offsets, for MCP symbol queries.
    pub fn to_c_string(&self) -> String {
        let fields: Vec<String> = self
            .fields
            .iter()
            .map(|f| format!("{} {}; /* +{} */", f.ty.to_c_string(), f.name, f.offset))
            .collect();
        format!(
            "struct {} {{ {} }} /* size {}, align {} */",
            self.name,
            fields.join(" "),
            self.size,
            self.align
        )
    }
}

/// Scanned API surface of one C header.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CHeader {
    pub functions: BTreeMap<String, CFnSig>,
    /// Struct / enum / typedef names declared by the header (opaque handles included).
    pub types: BTreeSet<String>,
    /// Resolved `typedef` aliases (`sqlite3_int64` → `int64_t`); identity typedefs of opaque
    /// handles (`typedef struct sqlite3 sqlite3;`) are not recorded.
    #[serde(default)]
    pub typedefs: BTreeMap<String, CType>,
    /// `c_layout` structs with computed field offsets.
    #[serde(default)]
    pub structs: BTreeMap<String, CStruct>,
    /// Object-like integer `#define` constants and enumerators.
    #[serde(default)]
    pub constants: BTreeMap<String, i64>,
    /// Data model the layouts and `long` widths were computed for.
    #[serde(default)]
    pub target: CTarget,
}

impl CHeader {
    pub fn function(&self, name: &str) -> Option<&CFnSig> {
        self.functions.get(name)
    }

    pub fn constant(&self, name: &str) -> Option<i64> {
        self.constants.get(name).copied()
    }

    /// Looks up a `c_layout` struct by tag or typedef name.
    pub fn struct_layout(&self, name: &str) -> Option<&CStruct> {
        if let Some(s) = self.structs.get(name) {
            return Some(s);
        }
        match self.typedefs.get(name) {
            Some(CType::Named(tag)) if tag != name => self.structs.get(tag),
            _ => None,
        }
    }

    /// `(size, align)` of `ty` under this header's target data model, or `None` for
    /// incomplete types (opaque handles, `void`, unions).
    pub fn layout_of(&self, ty: &CType) -> Option<(u64, u64)> {
        self.layout_of_depth(ty, 0)
    }

    fn layout_of_depth(&self, ty: &CType, depth: usize) -> Option<(u64, u64)> {
        if depth > 16 {
            return None;
        }
        let ptr = self.target.pointer_bytes();
        match ty {
            CType::Void => None,
            CType::Bool | CType::Char { .. } => Some((1, 1)),
            CType::Int { bits, .. } => {
                let b = u64::from(*bits / 8);
                Some((b, b))
            }
            CType::Float => Some((4, 4)),
            CType::Double => Some((8, 8)),
            CType::Ptr { .. } => Some((ptr, ptr)),
            CType::Unknown(k) if k == "fn_ptr" => Some((ptr, ptr)),
            CType::Unknown(_) => None,
            CType::Array { elem, len } => {
                let (s, a) = self.layout_of_depth(elem, depth + 1)?;
                Some((s * len, a))
            }
            CType::Named(n) => {
                if let Some(s) = self.structs.get(n) {
                    return Some((s.size, s.align));
                }
                if let Some(t) = self.typedefs.get(n) {
                    return self.layout_of_depth(t, depth + 1);
                }
                // `enum X` members are `int`-sized.
                self.enum_tags_contains(n).then_some((4, 4))
            }
        }
    }

    fn enum_tags_contains(&self, n: &str) -> bool {
        self.types.contains(&format!("enum {n}"))
    }
}

/// Resolves a `use c "header.h"` path: first relative to the importing source file's
/// directory, then each `include_dirs` entry, then every directory listed in the
/// `AVOCET_C_INCLUDE_PATH` environment variable.
pub fn resolve_header(
    header: &str,
    from_dir: Option<&Path>,
    include_dirs: &[PathBuf],
) -> Option<PathBuf> {
    let direct = Path::new(header);
    if direct.is_absolute() {
        return direct.is_file().then(|| direct.to_path_buf());
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(dir) = from_dir {
        candidates.push(dir.join(header));
    }
    candidates.extend(include_dirs.iter().map(|d| d.join(header)));
    if let Some(env) = std::env::var_os("AVOCET_C_INCLUDE_PATH") {
        candidates.extend(std::env::split_paths(&env).map(|d| d.join(header)));
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// Default native library linked for a `use c "header.h"` import: the header's file stem
/// (`sqlite3.h` → `sqlite3`, `winsqlite/winsqlite3.h` → `winsqlite3`, `zlib.h` → `z`).
/// C runtime / OS headers that every executable already links return `None`.
pub fn default_link_library(header: &str) -> Option<String> {
    let stem = Path::new(header).file_stem()?.to_str()?;
    const BUILTIN: &[&str] = &[
        "assert", "ctype", "errno", "fcntl", "float", "inttypes", "limits", "locale", "math",
        "setjmp", "signal", "stdarg", "stdbool", "stddef", "stdint", "stdio", "stdlib", "string",
        "strings", "time", "unistd", "wchar", "wctype", "pthread", "dlfcn", "windows", "io",
        "process", "malloc", "memory",
    ];
    if BUILTIN.contains(&stem) || stem.starts_with("avocet_demo_") {
        return None;
    }
    Some(match stem {
        "zlib" => "z".to_string(),
        other => other.to_string(),
    })
}

/// Scans C header source text for the host data model.
pub fn parse_c_header(src: &str) -> CHeader {
    parse_c_header_for(src, CTarget::host())
}

/// Scans C header source text, computing `long` widths and struct layouts for `target`.
pub fn parse_c_header_for(src: &str, target: CTarget) -> CHeader {
    let (cleaned, defines) =
        scan_source(src, |_, _, _| Ok::<(), std::convert::Infallible>(())).unwrap();
    project_header(&cleaned, &defines, target)
}

/// Projects a header file and its resolvable quoted and angle-bracket includes.
/// The scan visits each canonical file once and follows at most 32 nesting levels.
pub fn load_c_header(path: &Path, include_dirs: &[PathBuf]) -> io::Result<CHeader> {
    let mut visited = BTreeSet::new();
    let (cleaned, defines) = scan_file(path, include_dirs, &mut visited, 0)?;
    Ok(project_header(&cleaned, &defines, CTarget::host()))
}

fn scan_file(
    path: &Path,
    include_dirs: &[PathBuf],
    visited: &mut BTreeSet<PathBuf>,
    depth: usize,
) -> io::Result<(String, Vec<String>)> {
    const MAX_INCLUDE_DEPTH: usize = 32;
    if depth > MAX_INCLUDE_DEPTH || !visited.insert(path.canonicalize()?) {
        return Ok((String::new(), Vec::new()));
    }
    scan_source(&fs::read_to_string(path)?, |directive, out, defines| {
        let (name, closing, from_dir) = match directive.as_bytes().first() {
            Some(b'"') => (&directive[1..], '"', path.parent()),
            Some(b'<') => (&directive[1..], '>', None),
            _ => return Ok(()),
        };
        if let Some((name, _)) = name.split_once(closing)
            && let Some(include) = resolve_header(name, from_dir, include_dirs)
        {
            let (text, nested_defines) = scan_file(&include, include_dirs, visited, depth + 1)?;
            out.push_str(&text);
            out.push('\n');
            defines.extend(nested_defines);
        }
        Ok(())
    })
}

fn project_header(cleaned: &str, defines: &[String], target: CTarget) -> CHeader {
    let tokens = tokenize(cleaned);
    let mut header = CHeader {
        target,
        ..CHeader::default()
    };
    // Constants first so array bounds (`char name[NAME_LEN]`) resolve; a second pass after the
    // declarations picks up macros that reference enumerators.
    for line in defines {
        process_define(line, &mut header);
    }

    // Split into top-level declarations at `;` (brace depth 0). Aggregate bodies are parsed
    // into `c_layout` structs / enumerators and replaced by a body marker token.
    let mut decl: Vec<Tok> = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let tok = &tokens[i];
        match tok {
            Tok::Ident(s) if s == "extern" && matches!(tokens.get(i + 1), Some(Tok::Str)) => {
                // `extern "C" {` or `extern "C" decl;`
                i += 2;
                if matches!(tokens.get(i), Some(Tok::Punct('{'))) {
                    i += 1;
                }
                continue;
            }
            Tok::Punct('{') => {
                let start = i + 1;
                let mut depth = 1usize;
                i += 1;
                while i < tokens.len() && depth > 0 {
                    match tokens[i] {
                        Tok::Punct('{') => depth += 1,
                        Tok::Punct('}') => depth -= 1,
                        _ => {}
                    }
                    i += 1;
                }
                if depth != 0 {
                    break;
                }
                let body = &tokens[start..i - 1];
                let marker = process_aggregate_body(&decl, body, &mut header);
                decl.push(Tok::Ident(marker));
                continue;
            }
            Tok::Punct('}') => {
                // Closing `extern "C" {` guard.
                decl.clear();
                i += 1;
                continue;
            }
            Tok::Punct(';') => {
                process_decl(&decl, &mut header);
                decl.clear();
            }
            _ => decl.push(tok.clone()),
        }
        i += 1;
    }

    for line in defines {
        process_define(line, &mut header);
    }
    header
}

const BODY_MARKER: &str = "__body__";
const ANON_BODY_PREFIX: &str = "__anon_body_";

#[derive(Clone, Debug, PartialEq, Eq)]
enum Tok {
    Ident(String),
    Punct(char),
    Ellipsis,
    Str,
    Number(String),
}

/// Removes comments, collects defines and resolves includes at their source positions.
fn scan_source<E>(
    src: &str,
    mut include: impl FnMut(&str, &mut String, &mut Vec<String>) -> Result<(), E>,
) -> Result<(String, Vec<String>), E> {
    let mut out = String::with_capacity(src.len());
    let mut defines = Vec::new();
    let bytes: Vec<char> = src.chars().collect();
    let mut i = 0;
    let mut at_line_start = true;
    while i < bytes.len() {
        let c = bytes[i];
        if c == '/' && bytes.get(i + 1) == Some(&'*') {
            i += 2;
            while i < bytes.len() && !(bytes[i] == '*' && bytes.get(i + 1) == Some(&'/')) {
                i += 1;
            }
            i += 2;
            out.push(' ');
            continue;
        }
        if c == '/' && bytes.get(i + 1) == Some(&'/') {
            while i < bytes.len() && bytes[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if at_line_start && c == '#' {
            // Preprocessor directive, honoring `\` line continuations and stripping comments.
            let mut directive = String::new();
            i += 1;
            while i < bytes.len() {
                if bytes[i] == '\\' && matches!(bytes.get(i + 1), Some('\n') | Some('\r')) {
                    i += 1;
                    while i < bytes.len() && matches!(bytes[i], '\r' | '\n') {
                        i += 1;
                        if bytes.get(i - 1) == Some(&'\n') {
                            break;
                        }
                    }
                    directive.push(' ');
                    continue;
                }
                if bytes[i] == '/' && bytes.get(i + 1) == Some(&'*') {
                    i += 2;
                    while i < bytes.len() && !(bytes[i] == '*' && bytes.get(i + 1) == Some(&'/')) {
                        i += 1;
                    }
                    i += 2;
                    directive.push(' ');
                    continue;
                }
                if bytes[i] == '/' && bytes.get(i + 1) == Some(&'/') {
                    while i < bytes.len() && bytes[i] != '\n' {
                        i += 1;
                    }
                    break;
                }
                if bytes[i] == '\n' {
                    break;
                }
                directive.push(bytes[i]);
                i += 1;
            }
            let trimmed = directive.trim_start();
            if let Some(rest) = trimmed.strip_prefix("define")
                && rest.starts_with(char::is_whitespace)
            {
                defines.push(rest.trim().to_string());
            } else if let Some(rest) = trimmed.strip_prefix("include")
                && (rest.starts_with(char::is_whitespace) || rest.starts_with(['"', '<']))
            {
                include(rest.trim_start(), &mut out, &mut defines)?;
            }
            continue;
        }
        if c == '\n' {
            at_line_start = true;
        } else if !c.is_whitespace() {
            at_line_start = false;
        }
        out.push(c);
        i += 1;
    }
    Ok((out, defines))
}

fn tokenize(src: &str) -> Vec<Tok> {
    let chars: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
        } else if c.is_ascii_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            out.push(Tok::Ident(chars[start..i].iter().collect()));
        } else if c.is_ascii_digit() {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '.') {
                i += 1;
            }
            out.push(Tok::Number(chars[start..i].iter().collect()));
        } else if c == '"' {
            i += 1;
            while i < chars.len() && chars[i] != '"' {
                if chars[i] == '\\' {
                    i += 1;
                }
                i += 1;
            }
            i += 1;
            out.push(Tok::Str);
        } else if c == '\'' {
            // Character literal: keep its value as a number.
            let start = i + 1;
            i += 1;
            while i < chars.len() && chars[i] != '\'' {
                if chars[i] == '\\' {
                    i += 1;
                }
                i += 1;
            }
            let body: String = chars[start..i.min(chars.len())].iter().collect();
            i += 1;
            let value = match body.as_str() {
                "\\0" => 0,
                "\\n" => 10,
                "\\t" => 9,
                s => s.chars().next().map_or(0, |ch| ch as u32),
            };
            out.push(Tok::Number(value.to_string()));
        } else if c == '.' && chars.get(i + 1) == Some(&'.') && chars.get(i + 2) == Some(&'.') {
            i += 3;
            out.push(Tok::Ellipsis);
        } else {
            out.push(Tok::Punct(c));
            i += 1;
        }
    }
    out
}

const SPECIFIER_NOISE: &[&str] = &[
    "extern",
    "static",
    "inline",
    "__inline",
    "__inline__",
    "__forceinline",
    "volatile",
    "restrict",
    "__restrict",
    "register",
    "__cdecl",
    "__stdcall",
    "__fastcall",
    "__extension__",
    "__declspec",
    "__attribute__",
];

fn is_scalar_keyword(s: &str) -> bool {
    matches!(
        s,
        "void"
            | "char"
            | "short"
            | "int"
            | "long"
            | "float"
            | "double"
            | "signed"
            | "unsigned"
            | "_Bool"
            | "bool"
            | "__int8"
            | "__int16"
            | "__int32"
            | "__int64"
    )
}

/// ALL-CAPS identifiers (`SQLITE_API`, `ZEXPORT`) in specifier position are export/calling
/// convention macros and carry no type information.
fn is_macro_noise(s: &str) -> bool {
    s.len() > 1
        && s.chars().any(|c| c.is_ascii_uppercase())
        && s.chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// Removes `__declspec(...)` / `__attribute__((...))` groups, which may contain identifiers
/// that would otherwise be mistaken for types.
fn strip_attribute_groups(decl: &[Tok]) -> Vec<Tok> {
    let mut out = Vec::with_capacity(decl.len());
    let mut i = 0;
    while i < decl.len() {
        if let Tok::Ident(s) = &decl[i]
            && matches!(
                s.as_str(),
                "__declspec" | "__attribute__" | "__asm__" | "__asm"
            )
            && decl.get(i + 1) == Some(&Tok::Punct('('))
            && let Some(close) = matching_paren(decl, i + 1)
        {
            i = close + 1;
            continue;
        }
        out.push(decl[i].clone());
        i += 1;
    }
    out
}

/// Parses the body of `struct X { ... }` / `enum E { ... }` that follows `prefix`, records
/// the resulting layout or enumerators, and returns the marker token that stands for the
/// body in the enclosing declaration.
fn process_aggregate_body(prefix: &[Tok], body: &[Tok], header: &mut CHeader) -> String {
    let n = prefix.len();
    // Find the aggregate keyword (`struct` / `union` / `enum`) and optional tag.
    let (kw, tag) = match (n.checked_sub(2).and_then(|k| prefix.get(k)), prefix.last()) {
        (Some(Tok::Ident(kw)), Some(Tok::Ident(tag)))
            if matches!(kw.as_str(), "struct" | "union" | "enum") =>
        {
            (kw.clone(), Some(tag.clone()))
        }
        (_, Some(Tok::Ident(kw))) if matches!(kw.as_str(), "struct" | "union" | "enum") => {
            (kw.clone(), None)
        }
        _ => return BODY_MARKER.to_string(), // function body or initializer
    };

    match kw.as_str() {
        "enum" => {
            let mut next = 0i64;
            for group in split_top_level_commas(body) {
                let Some(Tok::Ident(name)) = group.first() else {
                    continue;
                };
                let value = if group.get(1) == Some(&Tok::Punct('=')) {
                    eval_const_tokens(&group[2..], &header.constants).unwrap_or(next)
                } else {
                    next
                };
                header.constants.insert(name.clone(), value);
                next = value.wrapping_add(1);
            }
            if let Some(t) = &tag {
                header.types.insert(format!("enum {t}"));
                header.types.insert(t.clone());
            }
            match tag {
                Some(t) => t,
                None => BODY_MARKER.to_string(),
            }
        }
        "struct" => {
            let fields = parse_struct_fields(body, header);
            let marker = match &tag {
                Some(t) => t.clone(),
                None => format!("{ANON_BODY_PREFIX}{}", header.structs.len()),
            };
            header.types.insert(marker.clone());
            if let Some(fields) = fields
                && let Some(layout) = compute_layout(&marker, fields, header)
            {
                header.structs.insert(marker.clone(), layout);
            }
            marker
        }
        _ => {
            // Unions have no field projection yet; keep the tag as an opaque type.
            if let Some(t) = &tag {
                header.types.insert(format!("union {t}"));
            }
            BODY_MARKER.to_string()
        }
    }
}

/// Parses `type a; type *b, c[4];` member declarations. Returns `None` when the struct uses
/// bitfields, nested aggregates or members the scanner cannot classify (layout unknown).
fn parse_struct_fields(body: &[Tok], header: &CHeader) -> Option<Vec<(String, CType)>> {
    let mut fields = Vec::new();
    let mut member: Vec<Tok> = Vec::new();
    for t in body {
        match t {
            Tok::Punct('{') | Tok::Punct('}') | Tok::Punct(':') => return None,
            Tok::Punct(';') => {
                if !member.is_empty() {
                    parse_member_decl(&strip_attribute_groups(&member), header, &mut fields)?;
                }
                member.clear();
            }
            _ => member.push(t.clone()),
        }
    }
    Some(fields)
}

fn parse_member_decl(decl: &[Tok], header: &CHeader, out: &mut Vec<(String, CType)>) -> Option<()> {
    if decl.contains(&Tok::Punct('(')) {
        // Function-pointer member: `int (*cb)(void*)`.
        let name = decl.windows(3).find_map(|w| match w {
            [Tok::Punct('('), Tok::Punct('*'), Tok::Ident(n)] => Some(n.clone()),
            _ => None,
        })?;
        out.push((name, CType::Unknown("fn_ptr".to_string())));
        return Some(());
    }
    let groups = split_top_level_commas(decl);
    let first = groups.first()?;
    // The base type is everything in the first declarator before its stars / name.
    let before_dims = first
        .iter()
        .position(|t| *t == Tok::Punct('['))
        .unwrap_or(first.len());
    let base_end = first
        .iter()
        .position(|t| *t == Tok::Punct('*'))
        .unwrap_or_else(|| {
            first[..before_dims]
                .iter()
                .rposition(|t| matches!(t, Tok::Ident(_)))
                .unwrap_or(0)
        });
    let base_tokens = &first[..base_end];
    for (gi, group) in groups.iter().enumerate() {
        let declarator: &[Tok] = if gi == 0 { &first[base_end..] } else { group };
        let mut toks: Vec<Tok> = base_tokens.to_vec();
        let mut name = None;
        let mut dims: Vec<u64> = Vec::new();
        let mut j = 0;
        while j < declarator.len() {
            match &declarator[j] {
                Tok::Punct('[') => {
                    let close = declarator[j..]
                        .iter()
                        .position(|t| *t == Tok::Punct(']'))
                        .map(|p| j + p)?;
                    let len = eval_const_tokens(&declarator[j + 1..close], &header.constants)?;
                    dims.push(u64::try_from(len).ok()?);
                    j = close + 1;
                    continue;
                }
                Tok::Ident(s) if s != "const" && !is_macro_noise(s) => name = Some(s.clone()),
                other => toks.push(other.clone()),
            }
            j += 1;
        }
        let mut ty = parse_type_tokens(&toks, header);
        if matches!(ty, CType::Unknown(_)) {
            return None;
        }
        for len in dims.into_iter().rev() {
            ty = CType::Array {
                elem: Box::new(ty),
                len,
            };
        }
        out.push((name?, ty));
    }
    Some(())
}

fn compute_layout(name: &str, fields: Vec<(String, CType)>, header: &CHeader) -> Option<CStruct> {
    let mut offset = 0u64;
    let mut align = 1u64;
    let mut out = Vec::with_capacity(fields.len());
    for (fname, ty) in fields {
        let (size, a) = header.layout_of(&ty)?;
        offset = offset.div_ceil(a) * a;
        out.push(CField {
            name: fname,
            ty,
            offset,
        });
        offset += size;
        align = align.max(a);
    }
    let size = offset.div_ceil(align) * align;
    Some(CStruct {
        name: name.to_string(),
        fields: out,
        size,
        align,
    })
}

fn process_decl(decl: &[Tok], header: &mut CHeader) {
    let decl = strip_attribute_groups(decl);
    let decl = decl.as_slice();
    if decl.is_empty() {
        return;
    }
    // Record aggregate tags.
    for w in decl.windows(2) {
        if let [Tok::Ident(kw), Tok::Ident(name)] = w
            && matches!(kw.as_str(), "struct" | "enum" | "union")
            && name != BODY_MARKER
        {
            header.types.insert(name.clone());
        }
    }
    let is_typedef = matches!(decl.first(), Some(Tok::Ident(s)) if s == "typedef");
    if is_typedef {
        process_typedef(&decl[1..], header);
        return;
    }

    // Function prototype: `<specifiers> <name> ( <params> ) [attrs]`.
    let Some(lparen) = decl.iter().position(|t| *t == Tok::Punct('(')) else {
        return;
    };
    if lparen == 0 || matches!(decl.get(lparen + 1), Some(Tok::Punct('*'))) {
        return; // function-pointer variable or unsupported declarator
    }
    let Tok::Ident(name) = &decl[lparen - 1] else {
        return;
    };
    if is_scalar_keyword(name) || SPECIFIER_NOISE.contains(&name.as_str()) || is_macro_noise(name) {
        return;
    }
    let Some(rparen) = matching_paren(decl, lparen) else {
        return;
    };
    let ret_tokens = &decl[..lparen - 1];
    if ret_tokens.is_empty() {
        return; // K&R implicit int / macro invocation, not an API prototype
    }
    let ret = parse_type_tokens(ret_tokens, header);

    let mut params = Vec::new();
    let mut variadic = false;
    for group in split_top_level_commas(&decl[lparen + 1..rparen]) {
        if group.is_empty() {
            continue;
        }
        if group == [Tok::Ellipsis] {
            variadic = true;
            continue;
        }
        if group.len() == 1 && group[0] == Tok::Ident("void".to_string()) {
            continue;
        }
        params.push(parse_param(&group, header));
    }

    header.functions.insert(
        name.clone(),
        CFnSig {
            name: name.clone(),
            params,
            ret,
            variadic,
        },
    );
}

/// `typedef <type> Name;`, `typedef struct Tag {..} Name, *PName;` or `typedef R (*Name)(...)`.
fn process_typedef(rest: &[Tok], header: &mut CHeader) {
    if let Some(name) = rest.windows(3).find_map(|w| match w {
        [Tok::Punct('('), Tok::Punct('*'), Tok::Ident(n)] => Some(n.clone()),
        _ => None,
    }) {
        header.types.insert(name.clone());
        header
            .typedefs
            .insert(name, CType::Unknown("fn_ptr".to_string()));
        return;
    }
    if rest.contains(&Tok::Punct('(')) {
        // Function type typedef (`typedef int Fn(void);`): opaque.
        if let Some(Tok::Ident(n)) = rest.iter().rev().find(|t| matches!(t, Tok::Ident(_))) {
            header.types.insert(n.clone());
        }
        return;
    }
    let groups = split_top_level_commas(rest);
    let Some(first) = groups.first() else {
        return;
    };
    // Base type = first declarator without its trailing name.
    let Some(name_pos) = first.iter().rposition(|t| matches!(t, Tok::Ident(_))) else {
        return;
    };
    let base_end = first[..name_pos]
        .iter()
        .position(|t| *t == Tok::Punct('*'))
        .unwrap_or(name_pos);
    let base_tokens: Vec<Tok> = first[..base_end].to_vec();
    for (gi, group) in groups.iter().enumerate() {
        let declarator: &[Tok] = if gi == 0 { &first[base_end..] } else { group };
        let stars = declarator.iter().filter(|t| **t == Tok::Punct('*')).count();
        let Some(Tok::Ident(name)) = declarator.iter().rev().find(|t| matches!(t, Tok::Ident(_)))
        else {
            continue;
        };
        if name == BODY_MARKER {
            continue;
        }
        header.types.insert(name.clone());
        // Anonymous `typedef struct { ... } Name;` takes the typedef name as its tag.
        if let Some(Tok::Ident(marker)) = base_tokens.last()
            && marker.starts_with(ANON_BODY_PREFIX)
            && stars == 0
        {
            if let Some(mut layout) = header.structs.remove(marker) {
                layout.name = name.clone();
                header.structs.insert(name.clone(), layout);
            }
            continue;
        }
        let mut ty = parse_type_tokens(&base_tokens, header);
        for _ in 0..stars {
            ty = CType::Ptr {
                pointee: Box::new(ty),
                is_const: false,
            };
        }
        let identity = matches!(&ty, CType::Named(n) if n == name);
        if !identity && !matches!(ty, CType::Unknown(_)) {
            header.typedefs.insert(name.clone(), ty);
        }
    }
}

/// `#define NAME <integer constant expression>` (function-like macros are ignored).
fn process_define(line: &str, header: &mut CHeader) {
    let toks = tokenize(line);
    let Some(Tok::Ident(name)) = toks.first() else {
        return;
    };
    // `#define F(x) ...` is function-like only when `(` touches the name.
    let after_name = &line[name.len()..];
    if after_name.starts_with('(') || toks.len() < 2 {
        return;
    }
    if let Some(v) = eval_const_tokens(&toks[1..], &header.constants) {
        header.constants.insert(name.clone(), v);
    }
}

/// Evaluates a C integer constant expression (`|`, `^`, `&`, `<<`, `>>`, `+`, `-`, `*`, `/`,
/// `%`, unary `-` / `~` / `!`, parentheses, casts to integer types, known constants).
fn eval_const_tokens(toks: &[Tok], consts: &BTreeMap<String, i64>) -> Option<i64> {
    let mut p = ConstParser {
        toks,
        pos: 0,
        consts,
    };
    let v = p.bit_or()?;
    (p.pos == toks.len()).then_some(v)
}

struct ConstParser<'a> {
    toks: &'a [Tok],
    pos: usize,
    consts: &'a BTreeMap<String, i64>,
}

impl ConstParser<'_> {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    fn eat(&mut self, c: char) -> bool {
        if self.peek() == Some(&Tok::Punct(c)) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    /// Two-character operators (`<<`, `>>`) arrive as two punct tokens.
    fn eat2(&mut self, c: char) -> bool {
        if self.peek() == Some(&Tok::Punct(c))
            && self.toks.get(self.pos + 1) == Some(&Tok::Punct(c))
        {
            self.pos += 2;
            true
        } else {
            false
        }
    }

    fn bit_or(&mut self) -> Option<i64> {
        let mut v = self.bit_xor()?;
        while self.peek() == Some(&Tok::Punct('|'))
            && self.toks.get(self.pos + 1) != Some(&Tok::Punct('|'))
        {
            self.pos += 1;
            v |= self.bit_xor()?;
        }
        Some(v)
    }

    fn bit_xor(&mut self) -> Option<i64> {
        let mut v = self.bit_and()?;
        while self.eat('^') {
            v ^= self.bit_and()?;
        }
        Some(v)
    }

    fn bit_and(&mut self) -> Option<i64> {
        let mut v = self.shift()?;
        while self.peek() == Some(&Tok::Punct('&'))
            && self.toks.get(self.pos + 1) != Some(&Tok::Punct('&'))
        {
            self.pos += 1;
            v &= self.shift()?;
        }
        Some(v)
    }

    fn shift(&mut self) -> Option<i64> {
        let mut v = self.add()?;
        loop {
            if self.eat2('<') {
                v = v.checked_shl(u32::try_from(self.add()?).ok()?)?;
            } else if self.eat2('>') {
                v = v.checked_shr(u32::try_from(self.add()?).ok()?)?;
            } else {
                return Some(v);
            }
        }
    }

    fn add(&mut self) -> Option<i64> {
        let mut v = self.mul()?;
        loop {
            if self.eat('+') {
                v = v.checked_add(self.mul()?)?;
            } else if self.eat('-') {
                v = v.checked_sub(self.mul()?)?;
            } else {
                return Some(v);
            }
        }
    }

    fn mul(&mut self) -> Option<i64> {
        let mut v = self.unary()?;
        loop {
            if self.eat('*') {
                v = v.checked_mul(self.unary()?)?;
            } else if self.eat('/') {
                v = v.checked_div(self.unary()?)?;
            } else if self.eat('%') {
                v = v.checked_rem(self.unary()?)?;
            } else {
                return Some(v);
            }
        }
    }

    fn unary(&mut self) -> Option<i64> {
        if self.eat('-') {
            return self.unary()?.checked_neg();
        }
        if self.eat('+') {
            return self.unary();
        }
        if self.eat('~') {
            return Some(!self.unary()?);
        }
        if self.eat('!') {
            return Some(i64::from(self.unary()? == 0));
        }
        self.primary()
    }

    fn primary(&mut self) -> Option<i64> {
        match self.peek()?.clone() {
            Tok::Number(text) => {
                self.pos += 1;
                parse_c_int_literal(&text)
            }
            Tok::Ident(name) => {
                self.pos += 1;
                self.consts.get(&name).copied()
            }
            Tok::Punct('(') => {
                self.pos += 1;
                // Cast: `(int)x`, `(unsigned long)(x)`, `(sqlite3_int64)1`.
                let save = self.pos;
                let mut is_cast = false;
                while let Some(Tok::Ident(w)) = self.peek() {
                    if is_scalar_keyword(w) || w.ends_with("_t") || w == "const" {
                        is_cast = true;
                        self.pos += 1;
                    } else {
                        is_cast = false;
                        break;
                    }
                }
                if is_cast && self.eat(')') {
                    return self.unary();
                }
                self.pos = save;
                let v = self.bit_or()?;
                self.eat(')').then_some(v)
            }
            _ => None,
        }
    }
}

fn parse_c_int_literal(text: &str) -> Option<i64> {
    let digits = text.trim_end_matches(['u', 'U', 'l', 'L']);
    if let Some(hex) = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
    {
        return u64::from_str_radix(hex, 16).ok().map(|v| v as i64);
    }
    if digits.len() > 1 && digits.starts_with('0') && digits.chars().all(|c| c.is_ascii_digit()) {
        return i64::from_str_radix(&digits[1..], 8).ok();
    }
    digits.parse::<i64>().ok()
}

fn matching_paren(toks: &[Tok], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, t) in toks.iter().enumerate().skip(open) {
        match t {
            Tok::Punct('(') => depth += 1,
            Tok::Punct(')') => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

fn split_top_level_commas(toks: &[Tok]) -> Vec<Vec<Tok>> {
    let mut groups = vec![Vec::new()];
    let mut depth = 0usize;
    for t in toks {
        match t {
            Tok::Punct('(') | Tok::Punct('[') => depth += 1,
            Tok::Punct(')') | Tok::Punct(']') => depth = depth.saturating_sub(1),
            Tok::Punct(',') if depth == 0 => {
                groups.push(Vec::new());
                continue;
            }
            _ => {}
        }
        groups.last_mut().expect("non-empty").push(t.clone());
    }
    groups
}

fn parse_param(group: &[Tok], header: &CHeader) -> CParam {
    let group = strip_attribute_groups(group);
    if group.contains(&Tok::Punct('(')) {
        // Function-pointer parameter: `int (*cb)(void*, int)`.
        let name = group.windows(3).find_map(|w| match w {
            [Tok::Punct('('), Tok::Punct('*'), Tok::Ident(n)] => Some(n.clone()),
            _ => None,
        });
        let mut kind = "fn_ptr";
        if let Some(start) = group.windows(4).position(|w| {
            matches!(
                w,
                [
                    Tok::Punct('('),
                    Tok::Punct('*'),
                    Tok::Ident(_),
                    Tok::Punct(')')
                ]
            )
        }) && group.get(start + 4) == Some(&Tok::Punct('('))
            && group.last() == Some(&Tok::Punct(')'))
            && matches!(
                parse_type_tokens(&group[..start], header),
                CType::Int {
                    bits: 64,
                    signed: true
                }
            )
        {
            let params = split_top_level_commas(&group[start + 5..group.len() - 1]);
            if let [context, value] = params.as_slice()
                && matches!(parse_param(context, header).ty, CType::Ptr { pointee, .. } if *pointee == CType::Void)
                && matches!(
                    parse_param(value, header).ty,
                    CType::Int {
                        bits: 64,
                        signed: true
                    }
                )
            {
                kind = "i64_context_callback";
            }
        }
        return CParam {
            name,
            ty: CType::Unknown(kind.to_string()),
        };
    }
    // Arrays decay to pointers: `char buf[]` / `int v[4]`.
    let mut toks: Vec<Tok> = Vec::with_capacity(group.len());
    let mut array_dims = 0;
    let mut in_brackets = false;
    for t in &group {
        match t {
            Tok::Punct('[') => {
                in_brackets = true;
                array_dims += 1;
            }
            Tok::Punct(']') => in_brackets = false,
            _ if in_brackets => {}
            _ => toks.push(t.clone()),
        }
    }
    // The trailing identifier is the parameter name when something type-like precedes it.
    let mut name = None;
    if toks.len() >= 2
        && let Some(Tok::Ident(last)) = toks.last()
        && !is_scalar_keyword(last)
        && last != "const"
        && !is_macro_noise(last)
    {
        name = Some(last.clone());
        toks.pop();
    }
    let mut ty = parse_type_tokens(&toks, header);
    for _ in 0..array_dims {
        ty = CType::Ptr {
            pointee: Box::new(ty),
            is_const: false,
        };
    }
    CParam { name, ty }
}

fn parse_type_tokens(toks: &[Tok], header: &CHeader) -> CType {
    let mut base_words: Vec<String> = Vec::new();
    let mut ptr_depth = 0usize;
    let mut const_before_star = false;
    let mut tag: Option<String> = None;
    let mut iter = toks.iter().peekable();
    while let Some(t) = iter.next() {
        match t {
            Tok::Punct('*') => ptr_depth += 1,
            Tok::Ident(s) if s == "const" => {
                if ptr_depth == 0 {
                    const_before_star = true;
                }
            }
            Tok::Ident(s) if matches!(s.as_str(), "struct" | "enum" | "union") => {
                if let Some(Tok::Ident(n)) = iter.next() {
                    tag = Some(match s.as_str() {
                        "union" => format!("union {n}"),
                        "enum" => format!("enum {n}"),
                        _ => n.clone(),
                    });
                }
            }
            Tok::Ident(s) if SPECIFIER_NOISE.contains(&s.as_str()) => {}
            Tok::Ident(s) if is_scalar_keyword(s) => base_words.push(s.clone()),
            Tok::Ident(s) if is_macro_noise(s) && !header.types.contains(s) => {}
            Tok::Ident(s) if tag.is_none() && base_words.is_empty() => tag = Some(s.clone()),
            Tok::Ident(_) => {}
            _ => {}
        }
    }

    let base = if let Some(name) = tag {
        if name.starts_with("union ") {
            CType::Unknown(name)
        } else if name.starts_with("enum ") {
            CType::Int {
                bits: 32,
                signed: true,
            }
        } else {
            resolve_named(&name, header)
        }
    } else {
        scalar_from_words(&base_words, header.target)
    };

    let mut ty = base;
    for level in 0..ptr_depth {
        ty = CType::Ptr {
            pointee: Box::new(ty),
            is_const: level == 0 && const_before_star,
        };
    }
    ty
}

/// Resolves a type name through well-known `<stdint.h>` names and the header's typedefs.
fn resolve_named(name: &str, header: &CHeader) -> CType {
    if let Some(t) = typedef_scalar(name, header.target) {
        return t;
    }
    if header.types.contains(&format!("enum {name}")) {
        return CType::Int {
            bits: 32,
            signed: true,
        };
    }
    match header.typedefs.get(name) {
        Some(t) => t.clone(),
        None => CType::Named(name.to_string()),
    }
}

fn scalar_from_words(words: &[String], target: CTarget) -> CType {
    let has = |w: &str| words.iter().any(|x| x == w);
    let longs = words.iter().filter(|w| *w == "long").count();
    let unsigned = has("unsigned");
    if words.is_empty() {
        return CType::Unknown("<empty>".to_string());
    }
    if has("void") {
        return CType::Void;
    }
    if has("_Bool") || has("bool") {
        return CType::Bool;
    }
    if has("float") {
        return CType::Float;
    }
    if has("double") {
        return CType::Double;
    }
    if has("char") || has("__int8") {
        return CType::Char {
            signed: if unsigned {
                Some(false)
            } else if has("signed") || has("__int8") {
                Some(true)
            } else {
                None
            },
        };
    }
    let bits = if has("short") || has("__int16") {
        16
    } else if has("__int64") || longs >= 2 {
        64
    } else if longs == 1 {
        // LP64 (`long` = 64-bit) on Linux/macOS, LLP64 (`long` = 32-bit) on Windows, per the
        // target data model rather than the host.
        target.long_bits
    } else {
        32
    };
    CType::Int {
        bits,
        signed: !unsigned,
    }
}

fn typedef_scalar(name: &str, target: CTarget) -> Option<CType> {
    let int = |bits: u8, signed: bool| Some(CType::Int { bits, signed });
    let pw = target.pointer_bits;
    match name {
        "int8_t" => int(8, true),
        "uint8_t" => int(8, false),
        "int16_t" => int(16, true),
        "uint16_t" => int(16, false),
        "int32_t" => int(32, true),
        "uint32_t" => int(32, false),
        "int64_t" => int(64, true),
        "uint64_t" => int(64, false),
        "ssize_t" | "intptr_t" | "ptrdiff_t" => int(pw, true),
        "size_t" | "uintptr_t" => int(pw, false),
        "off_t" => int(64, true),
        "bool" | "_Bool" => Some(CType::Bool),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SQLITE_STUB: &str = r#"
/* Minimal sqlite3.h API surface */
#ifndef SQLITE3_H
#define SQLITE3_H
#ifdef __cplusplus
extern "C" {
#endif
#define SQLITE_API
#define SQLITE_OK           0   /* Successful result */
#define SQLITE_ERROR        1   /* Generic error */
#define SQLITE_IOERR       10
#define SQLITE_ROW         100  /* sqlite3_step() has another row ready */
#define SQLITE_DONE        101
#define SQLITE_IOERR_READ  (SQLITE_IOERR | (1<<8))
#define SQLITE_TRANSIENT   ((sqlite3_destructor_type)-1)
#define SQLITE_MAX(a, b) ((a) > (b) ? (a) : (b))
typedef struct sqlite3 sqlite3;
typedef struct sqlite3_stmt sqlite3_stmt;
typedef long long int sqlite_int64;
typedef sqlite_int64 sqlite3_int64;
typedef void (*sqlite3_destructor_type)(void*);
SQLITE_API const char *sqlite3_libversion(void);
SQLITE_API int sqlite3_open(
  const char *filename,   /* Database filename (UTF-8) */
  sqlite3 **ppDb          /* OUT: SQLite db handle */
);
SQLITE_API int sqlite3_close(sqlite3*);
SQLITE_API int sqlite3_exec(sqlite3*, const char *sql, int (*callback)(void*,int,char**,char**), void *, char **errmsg);
SQLITE_API sqlite3_int64 sqlite3_last_insert_rowid(sqlite3*);
int printf(const char *fmt, ...);
void *malloc(size_t size);
void free(void *ptr);
unsigned long long counter(unsigned char buf[16]);
#ifdef __cplusplus
}
#endif
#endif
"#;

    #[test]
    fn scans_sqlite_prototypes_and_opaque_handles() {
        let h = parse_c_header(SQLITE_STUB);
        assert!(h.types.contains("sqlite3"));
        assert!(h.types.contains("sqlite3_stmt"));

        let ver = h.function("sqlite3_libversion").unwrap();
        assert!(ver.params.is_empty());
        assert_eq!(
            ver.ret,
            CType::Ptr {
                pointee: Box::new(CType::Char { signed: None }),
                is_const: true
            }
        );

        let open = h.function("sqlite3_open").unwrap();
        assert_eq!(
            open.ret,
            CType::Int {
                bits: 32,
                signed: true
            }
        );
        assert_eq!(open.params.len(), 2);
        assert_eq!(open.params[0].name.as_deref(), Some("filename"));
        assert_eq!(open.params[1].name.as_deref(), Some("ppDb"));
        assert_eq!(
            open.params[1].ty,
            CType::Ptr {
                pointee: Box::new(CType::Ptr {
                    pointee: Box::new(CType::Named("sqlite3".to_string())),
                    is_const: false
                }),
                is_const: false
            }
        );
        assert_eq!(
            open.to_c_string(),
            "int32_t sqlite3_open(const char* filename, sqlite3** ppDb)"
        );

        let close = h.function("sqlite3_close").unwrap();
        assert_eq!(close.params[0].name, None);
        assert!(close.params[0].ty.is_pointer());

        let exec = h.function("sqlite3_exec").unwrap();
        assert_eq!(exec.params.len(), 5);
        assert_eq!(exec.params[2].ty, CType::Unknown("fn_ptr".to_string()));
        assert_eq!(exec.params[2].name.as_deref(), Some("callback"));
    }

    #[test]
    fn resolves_typedef_chains_and_define_constants() {
        let h = parse_c_header(SQLITE_STUB);
        assert_eq!(
            h.function("sqlite3_last_insert_rowid").unwrap().ret,
            CType::Int {
                bits: 64,
                signed: true
            }
        );
        assert_eq!(h.constant("SQLITE_OK"), Some(0));
        assert_eq!(h.constant("SQLITE_ROW"), Some(100));
        assert_eq!(h.constant("SQLITE_DONE"), Some(101));
        assert_eq!(h.constant("SQLITE_IOERR_READ"), Some(10 | (1 << 8)));
        // Function-like macros, empty macros and non-integer casts are not constants.
        assert_eq!(h.constant("SQLITE_MAX"), None);
        assert_eq!(h.constant("SQLITE_API"), None);
        assert_eq!(h.constant("SQLITE_TRANSIENT"), None);
        assert_eq!(
            h.typedefs.get("sqlite3_destructor_type"),
            Some(&CType::Unknown("fn_ptr".to_string()))
        );
        assert!(!h.typedefs.contains_key("sqlite3"), "identity typedef");
    }

    #[test]
    fn scans_libc_variadic_void_ptr_and_arrays() {
        let h = parse_c_header(SQLITE_STUB);
        assert!(h.function("printf").unwrap().variadic);
        let malloc = h.function("malloc").unwrap();
        assert!(malloc.ret.is_pointer());
        assert_eq!(
            malloc.params[0].ty,
            CType::Int {
                bits: 64,
                signed: false
            }
        );
        assert_eq!(h.function("free").unwrap().ret, CType::Void);
        let counter = h.function("counter").unwrap();
        assert_eq!(
            counter.ret,
            CType::Int {
                bits: 64,
                signed: false
            }
        );
        assert_eq!(
            counter.params[0].ty,
            CType::Ptr {
                pointee: Box::new(CType::Char {
                    signed: Some(false)
                }),
                is_const: false
            }
        );
    }

    const LAYOUT_HDR: &str = r#"
#define NAME_LEN 16
typedef struct point { int x; int y; } point;
typedef struct {
    char tag;
    double weight;
    const char *label, *note;
    unsigned char name[NAME_LEN];
    struct point origin;
    long counter;
    int (*on_change)(void *ctx);
} record_t;
struct flags { unsigned a : 1; unsigned b : 3; };
enum color { RED, GREEN = 5, BLUE };
typedef enum color color_t;
color_t paint(record_t *r, enum color c);
"#;

    #[test]
    fn computes_c_layout_struct_offsets_per_target() {
        let h = parse_c_header_for(LAYOUT_HDR, CTarget::LP64);
        let p = h.struct_layout("point").unwrap();
        assert_eq!((p.size, p.align), (8, 4));
        assert_eq!(p.field("y").unwrap().offset, 4);

        let r = h.struct_layout("record_t").unwrap();
        let off = |n: &str| r.field(n).unwrap().offset;
        assert_eq!(off("tag"), 0);
        assert_eq!(off("weight"), 8);
        assert_eq!(off("label"), 16);
        assert_eq!(off("note"), 24);
        assert_eq!(off("name"), 32);
        assert_eq!(off("origin"), 48);
        assert_eq!(off("counter"), 56);
        assert_eq!(off("on_change"), 64);
        assert_eq!((r.size, r.align), (72, 8));
        assert_eq!(
            r.field("name").unwrap().ty,
            CType::Array {
                elem: Box::new(CType::Char {
                    signed: Some(false)
                }),
                len: 16
            }
        );

        // LLP64: `long` shrinks to 4 bytes; the function pointer stays 8-aligned.
        let w = parse_c_header_for(LAYOUT_HDR, CTarget::LLP64);
        let rw = w.struct_layout("record_t").unwrap();
        assert_eq!(rw.field("counter").unwrap().offset, 56);
        assert_eq!(rw.field("on_change").unwrap().offset, 64);
        assert_eq!(rw.size, 72);
        // ILP32 (wasm32): 4-byte pointers.
        let i = parse_c_header_for(LAYOUT_HDR, CTarget::ILP32);
        let ri = i.struct_layout("record_t").unwrap();
        assert_eq!(ri.field("note").unwrap().offset, 20);

        // Bitfield structs keep an opaque name but no layout.
        assert!(h.types.contains("flags"));
        assert!(h.struct_layout("flags").is_none());

        // Enumerators become constants and enum types project as `int`.
        assert_eq!(h.constant("RED"), Some(0));
        assert_eq!(h.constant("GREEN"), Some(5));
        assert_eq!(h.constant("BLUE"), Some(6));
        let paint = h.function("paint").unwrap();
        assert_eq!(
            paint.ret,
            CType::Int {
                bits: 32,
                signed: true
            }
        );
        assert_eq!(
            paint.params[1].ty,
            CType::Int {
                bits: 32,
                signed: true
            }
        );
    }

    #[test]
    fn target_triples_select_data_models() {
        assert_eq!(
            CTarget::from_triple("x86_64-pc-windows-msvc"),
            CTarget::LLP64
        );
        assert_eq!(
            CTarget::from_triple("aarch64-unknown-linux-gnu"),
            CTarget::LP64
        );
        assert_eq!(CTarget::from_triple("aarch64-apple-darwin"), CTarget::LP64);
        assert_eq!(CTarget::from_triple("wasm32-wasip2"), CTarget::ILP32);
        let long_hdr = "long f(unsigned long x);";
        let lp = parse_c_header_for(long_hdr, CTarget::LP64);
        let llp = parse_c_header_for(long_hdr, CTarget::LLP64);
        assert_eq!(
            lp.function("f").unwrap().ret,
            CType::Int {
                bits: 64,
                signed: true
            }
        );
        assert_eq!(
            llp.function("f").unwrap().ret,
            CType::Int {
                bits: 32,
                signed: true
            }
        );
    }

    #[test]
    fn default_link_library_skips_libc() {
        assert_eq!(
            default_link_library("sqlite3.h").as_deref(),
            Some("sqlite3")
        );
        assert_eq!(
            default_link_library("winsqlite/winsqlite3.h").as_deref(),
            Some("winsqlite3")
        );
        assert_eq!(default_link_library("zlib.h").as_deref(), Some("z"));
        assert_eq!(default_link_library("stdio.h"), None);
        assert_eq!(default_link_library("string.h"), None);
    }

    /// Real-world robustness: the Windows SDK ships the full amalgamation header as
    /// `winsqlite/winsqlite3.h` (14k lines, `SQLITE_API` / `SQLITE_APICALL` macros).
    #[test]
    fn scans_real_windows_sdk_sqlite_header_when_present() {
        let Some(path) = windows_sdk_sqlite_header() else {
            return;
        };
        let text = std::fs::read_to_string(&path).unwrap();
        let h = parse_c_header(&text);
        for f in [
            "sqlite3_libversion",
            "sqlite3_open",
            "sqlite3_close",
            "sqlite3_exec",
            "sqlite3_prepare_v2",
            "sqlite3_step",
            "sqlite3_column_int",
            "sqlite3_column_text",
            "sqlite3_finalize",
            "sqlite3_errmsg",
        ] {
            assert!(h.function(f).is_some(), "missing {f}");
        }
        assert!(h.functions.len() > 200, "{} functions", h.functions.len());
        let prep = h.function("sqlite3_prepare_v2").unwrap();
        assert_eq!(prep.params.len(), 5);
        assert_eq!(
            h.function("sqlite3_column_int64").unwrap().ret,
            CType::Int {
                bits: 64,
                signed: true
            }
        );
        assert_eq!(h.constant("SQLITE_OK"), Some(0));
        assert_eq!(h.constant("SQLITE_ROW"), Some(100));
        assert_eq!(h.constant("SQLITE_DONE"), Some(101));
        assert_eq!(h.constant("SQLITE_IOERR_READ"), Some(10 | (1 << 8)));
    }

    pub(crate) fn windows_sdk_sqlite_header() -> Option<PathBuf> {
        let root = Path::new(r"C:\Program Files (x86)\Windows Kits\10\Include");
        let mut versions: Vec<PathBuf> = std::fs::read_dir(root)
            .ok()?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .collect();
        versions.sort();
        versions
            .into_iter()
            .rev()
            .map(|v| v.join("um").join("winsqlite").join("winsqlite3.h"))
            .find(|p| p.is_file())
    }

    #[test]
    fn resolves_header_relative_to_source_dir() {
        let dir = std::env::temp_dir().join(format!("avocet_ffi_hdr_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("mylib.h"), "int mylib_add(int a, int b);").unwrap();
        let found = resolve_header("mylib.h", Some(&dir), &[]).unwrap();
        assert_eq!(found, dir.join("mylib.h"));
        assert!(resolve_header("does_not_exist_41.h", Some(&dir), &[]).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn projects_transitive_include_constants_and_types() {
        let dir = std::env::temp_dir().join(format!("avocet_ffi_includes_{}", std::process::id()));
        let includes = dir.join("include");
        fs::create_dir_all(&includes).unwrap();
        let root = dir.join("api.h");
        fs::write(
            &root,
            "#include \"types.h\"\nint use_item(FfiItem *item);\n",
        )
        .unwrap();
        fs::write(
            dir.join("types.h"),
            "#include \"api.h\"\n#include <sizes.h>\ntypedef struct { char bytes[ITEM_LEN]; } FfiItem;",
        )
        .unwrap();
        fs::write(includes.join("sizes.h"), "#define ITEM_LEN 9\n").unwrap();
        fs::write(dir.join("sizes.h"), "#define ITEM_LEN 3\n").unwrap();

        let header = load_c_header(&root, &[includes]).unwrap();
        assert_eq!(header.constant("ITEM_LEN"), Some(9));
        assert_eq!(header.structs["FfiItem"].size, 9);
        assert_eq!(
            header.function("use_item").unwrap().params[0]
                .ty
                .to_c_string(),
            "FfiItem*"
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
