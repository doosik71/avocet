//! Dependency-free C header prototype scanner for `use c "header.h"` (RFC-0004 §2).
//!
//! The scanner understands the subset of C that public library headers use for their API
//! surface: function prototypes, `typedef struct X X;` opaque handles, scalar/pointer types,
//! `const` qualifiers, variadic `...`, and `extern "C" { ... }` guards. Preprocessor lines are
//! skipped (no macro expansion), and ALL-CAPS export macros such as `SQLITE_API` or
//! `ZEXTERN` are ignored in declaration specifiers.
//!
//! Anything the scanner cannot classify becomes [`CType::Unknown`], which the HIR projects to
//! an unchecked type so a partially understood header never produces false-positive errors.
//! Week 42 swaps in a `libclang` backend behind the same [`CHeader`] API.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Projected C type of a parameter or return value.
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
    /// Function pointers, arrays of structs, unions, or anything the scanner cannot classify.
    Unknown(String),
}

impl CType {
    /// Returns `true` for any pointer type (`T*`, `T**`, ...).
    pub fn is_pointer(&self) -> bool {
        matches!(self, Self::Ptr { .. })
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
            Self::Unknown(raw) => raw.clone(),
        }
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

/// Scanned API surface of one C header.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CHeader {
    pub functions: BTreeMap<String, CFnSig>,
    /// Struct / enum / typedef names declared by the header (opaque handles included).
    pub types: BTreeSet<String>,
}

impl CHeader {
    pub fn function(&self, name: &str) -> Option<&CFnSig> {
        self.functions.get(name)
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

/// Scans C header source text and returns its function prototypes and declared type names.
pub fn parse_c_header(src: &str) -> CHeader {
    let cleaned = strip_comments_and_preprocessor(src);
    let tokens = tokenize(&cleaned);
    let mut header = CHeader::default();

    // Split into top-level declarations at `;` (brace depth 0). Struct bodies are skipped
    // but their tag names are recorded. `extern "C" {` guards are transparent.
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
                // Aggregate body (`struct X { ... }` / `enum E { ... }`): skip to matching `}`.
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
                decl.push(Tok::Ident("__body__".to_string()));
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
    header
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Tok {
    Ident(String),
    Punct(char),
    Ellipsis,
    Str,
    Number,
}

fn strip_comments_and_preprocessor(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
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
            // Preprocessor directive, honoring `\` line continuations.
            while i < bytes.len() {
                if bytes[i] == '\\' && matches!(bytes.get(i + 1), Some('\n') | Some('\r')) {
                    i += 2;
                    continue;
                }
                if bytes[i] == '\n' {
                    break;
                }
                i += 1;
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
    out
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
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '.') {
                i += 1;
            }
            out.push(Tok::Number);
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
    "volatile",
    "restrict",
    "__restrict",
    "register",
    "__cdecl",
    "__stdcall",
    "__extension__",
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

fn process_decl(decl: &[Tok], header: &mut CHeader) {
    if decl.is_empty() {
        return;
    }
    // Record aggregate tags and typedef names.
    for w in decl.windows(2) {
        if let [Tok::Ident(kw), Tok::Ident(name)] = w
            && matches!(kw.as_str(), "struct" | "enum" | "union")
            && name != "__body__"
        {
            header.types.insert(name.clone());
        }
    }
    let is_typedef = matches!(decl.first(), Some(Tok::Ident(s)) if s == "typedef");
    if is_typedef {
        // `typedef <type> Name;` (last identifier) or `typedef R (*Name)(...)`.
        let fn_ptr_name = decl.windows(3).find_map(|w| match w {
            [Tok::Punct('('), Tok::Punct('*'), Tok::Ident(n)] => Some(n.clone()),
            _ => None,
        });
        let name = fn_ptr_name.or_else(|| {
            decl.iter().rev().find_map(|t| match t {
                Tok::Ident(n) if n != "__body__" => Some(n.clone()),
                _ => None,
            })
        });
        if let Some(n) = name {
            header.types.insert(n);
        }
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
    if is_scalar_keyword(name) || SPECIFIER_NOISE.contains(&name.as_str()) {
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
    if group.contains(&Tok::Punct('(')) {
        // Function-pointer parameter: `int (*cb)(void*, int)`.
        let name = group.windows(3).find_map(|w| match w {
            [Tok::Punct('('), Tok::Punct('*'), Tok::Ident(n)] => Some(n.clone()),
            _ => None,
        });
        return CParam {
            name,
            ty: CType::Unknown("fn_ptr".to_string()),
        };
    }
    // Arrays decay to pointers: `char buf[]` / `int v[4]`.
    let mut toks: Vec<Tok> = Vec::with_capacity(group.len());
    let mut array_dims = 0;
    let mut in_brackets = false;
    for t in group {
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
                    tag = Some(if s == "union" {
                        format!("union {n}")
                    } else {
                        n.clone()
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
        } else {
            typedef_scalar(&name).unwrap_or(CType::Named(name))
        }
    } else {
        scalar_from_words(&base_words)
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

fn scalar_from_words(words: &[String]) -> CType {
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
    if has("char") {
        return CType::Char {
            signed: if unsigned {
                Some(false)
            } else if has("signed") {
                Some(true)
            } else {
                None
            },
        };
    }
    let bits = if has("short") {
        16
    } else if longs >= 1 {
        // Host data model: LP64 (`long` = 64-bit) on Linux/macOS, LLP64 (`long` = 32-bit) on
        // Windows. `long long` is 64-bit everywhere. Week 42 (libclang) switches this to the
        // `--target` triple so cross builds project the target ABI, not the host one.
        if longs >= 2 || !cfg!(windows) { 64 } else { 32 }
    } else {
        32
    };
    CType::Int {
        bits,
        signed: !unsigned,
    }
}

fn typedef_scalar(name: &str) -> Option<CType> {
    let int = |bits: u8, signed: bool| Some(CType::Int { bits, signed });
    match name {
        "int8_t" => int(8, true),
        "uint8_t" => int(8, false),
        "int16_t" => int(16, true),
        "uint16_t" => int(16, false),
        "int32_t" => int(32, true),
        "uint32_t" => int(32, false),
        "int64_t" | "ssize_t" | "intptr_t" | "ptrdiff_t" | "off_t" => int(64, true),
        "uint64_t" | "size_t" | "uintptr_t" => int(64, false),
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
typedef struct sqlite3 sqlite3;
typedef struct sqlite3_stmt sqlite3_stmt;
SQLITE_API const char *sqlite3_libversion(void);
SQLITE_API int sqlite3_open(
  const char *filename,   /* Database filename (UTF-8) */
  sqlite3 **ppDb          /* OUT: SQLite db handle */
);
SQLITE_API int sqlite3_close(sqlite3*);
SQLITE_API int sqlite3_exec(sqlite3*, const char *sql, int (*callback)(void*,int,char**,char**), void *, char **errmsg);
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
}
