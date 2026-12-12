//! `.pyi` type-stub projector for `use py "module"` imports (RFC-0004 §3, Week 43).
//!
//! Python modules are called in-process through the CPython C-API. Their *types* come from PEP 484
//! stub files, which are plain Python declarations, so the compiler reads them without running
//! Python:
//!
//! - top-level `def` / `async def` signatures, including `@overload` sets, PEP 695 generics
//!   (`def mean[T: ndarray](...)`), `/` and `*` markers, `*args` / `**kwargs` and defaults;
//! - annotated module constants (`pi: float`) and class names;
//! - re-exports (`from numpy._core.fromnumeric import mean as mean`, `from ._core import *`), which
//!   are followed lazily across stub files, as NumPy's own `__init__.pyi` requires;
//! - definitions nested in `if sys.version_info >= ...:` / `try:` blocks (still module level).
//!
//! Annotations project to the Avocet types the codegen converts natively ([`PyType`]): `float` →
//! `f64`, `int` → `i64`, `bool`, `str`, `None` → `()`, and `list[float]` / `list[int]` → `[f64]` /
//! `[i64]`. NumPy scalar aliases (`np.float64`, `np.int64`, …) are subclasses of the Python
//! builtins and project the same way. Anything else stays a dynamic `py.Object`.
//!
//! Stubs are searched in the given directories (the importing file's directory and `-I`), then on
//! `AVOCET_PY_STUB_PATH`, then on the `sys.path` of the host Python interpreter
//! (`AVOCET_PYTHON`, else `python3` / `python` on `PATH`), so packages that ship their own stubs
//! (NumPy, pandas-stubs, …) work as soon as they are installed.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Avocet type a Python annotation projects to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PyType {
    Float,
    Int,
    Bool,
    Str,
    /// `None`: the call returns `()`.
    NoneType,
    /// `list[float]` / `list[int]` / `list[bool]` / `list[str]` (copied element-wise).
    List(Box<PyType>),
    /// Any other annotation: a dynamic `py.Object` handle. Keeps the source text.
    Object(String),
}

impl PyType {
    /// Projects one annotation string.
    pub fn from_annotation(ann: &str) -> Self {
        let a = ann.trim().trim_matches(|c| c == '"' || c == '\'').trim();
        let base = a.rsplit('.').next().unwrap_or(a);
        match a {
            "float" | "builtins.float" => return PyType::Float,
            "int" | "builtins.int" => return PyType::Int,
            "bool" | "builtins.bool" => return PyType::Bool,
            "str" | "builtins.str" => return PyType::Str,
            "None" => return PyType::NoneType,
            _ => {}
        }
        // NumPy scalar aliases (`np.float64` subclasses `float`, `np.int64` converts via `int`).
        if a.contains('.') || a.starts_with("float") || a.starts_with("int") {
            match base {
                "float64" | "double" | "float32" | "single" | "float_" => return PyType::Float,
                "int64" | "int32" | "intp" | "int_" | "longlong" => return PyType::Int,
                "bool_" => return PyType::Bool,
                _ => {}
            }
        }
        for prefix in ["list[", "List[", "typing.List[", "builtins.list["] {
            if let Some(inner) = a.strip_prefix(prefix).and_then(|r| r.strip_suffix(']')) {
                let elem = PyType::from_annotation(inner);
                return match elem {
                    PyType::Float | PyType::Int | PyType::Bool | PyType::Str => {
                        PyType::List(Box::new(elem))
                    }
                    _ => PyType::Object(a.to_string()),
                };
            }
        }
        PyType::Object(if a.is_empty() {
            "Any".to_string()
        } else {
            a.to_string()
        })
    }

    /// Avocet surface spelling (`f64`, `[i64]`, `py.Object`, …).
    pub fn avocet_name(&self) -> String {
        match self {
            PyType::Float => "f64".to_string(),
            PyType::Int => "i64".to_string(),
            PyType::Bool => "bool".to_string(),
            PyType::Str => "str".to_string(),
            PyType::NoneType => "()".to_string(),
            PyType::List(e) => format!("[{}]", e.avocet_name()),
            PyType::Object(_) => "py.Object".to_string(),
        }
    }
}

/// Parameter kind in a Python signature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PyParamKind {
    /// Before `/`, or a regular parameter: may be passed positionally.
    Positional,
    /// After `*` / `*args`: keyword-only, so Avocet's positional calls cannot reach it.
    KeywordOnly,
    /// `*args`.
    VarArgs,
    /// `**kwargs`.
    VarKwargs,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PyParam {
    pub name: String,
    pub annotation: Option<String>,
    pub ty: PyType,
    pub has_default: bool,
    pub kind: PyParamKind,
}

/// One `def` (one overload).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PyFnSig {
    pub name: String,
    pub params: Vec<PyParam>,
    pub ret_annotation: Option<String>,
    pub ret: PyType,
}

impl PyFnSig {
    /// Required positional arguments.
    pub fn min_positional(&self) -> usize {
        self.params
            .iter()
            .filter(|p| p.kind == PyParamKind::Positional && !p.has_default)
            .count()
    }

    /// Maximum positional arguments (`None` with `*args`).
    pub fn max_positional(&self) -> Option<usize> {
        if self.params.iter().any(|p| p.kind == PyParamKind::VarArgs) {
            return None;
        }
        Some(
            self.params
                .iter()
                .filter(|p| p.kind == PyParamKind::Positional)
                .count(),
        )
    }

    /// `def mean(a: ArrayLike, axis: int | None = ...) -> float` (stub spelling).
    pub fn to_py_string(&self) -> String {
        let mut params: Vec<String> = Vec::new();
        let mut star_seen = false;
        for p in &self.params {
            let star = match p.kind {
                PyParamKind::VarArgs => {
                    star_seen = true;
                    "*"
                }
                PyParamKind::VarKwargs => "**",
                PyParamKind::KeywordOnly if !star_seen => {
                    star_seen = true;
                    params.push("*".to_string());
                    ""
                }
                _ => "",
            };
            let ann = p
                .annotation
                .as_ref()
                .map(|a| format!(": {a}"))
                .unwrap_or_default();
            let def = if p.has_default { " = ..." } else { "" };
            params.push(format!("{star}{}{ann}{def}", p.name));
        }
        let ret = self
            .ret_annotation
            .as_ref()
            .map(|r| format!(" -> {r}"))
            .unwrap_or_default();
        format!("def {}({}){ret}", self.name, params.join(", "))
    }
}

/// All overloads of one function.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PyFunction {
    pub name: String,
    pub overloads: Vec<PyFnSig>,
}

impl PyFunction {
    /// Fewest required positional arguments across overloads.
    pub fn min_positional(&self) -> usize {
        self.overloads
            .iter()
            .map(PyFnSig::min_positional)
            .min()
            .unwrap_or(0)
    }

    /// Most positional arguments across overloads (`None` if any overload takes `*args`).
    pub fn max_positional(&self) -> Option<usize> {
        let mut max = 0;
        for o in &self.overloads {
            max = max.max(o.max_positional()?);
        }
        Some(max)
    }

    /// Return projection shared by every overload; differing overloads give `py.Object`.
    pub fn ret(&self) -> PyType {
        let Some(first) = self.overloads.first() else {
            return PyType::Object("Any".to_string());
        };
        if self.overloads.iter().all(|o| o.ret == first.ret) {
            first.ret.clone()
        } else {
            PyType::Object(
                first
                    .ret_annotation
                    .clone()
                    .unwrap_or_else(|| "Any".to_string()),
            )
        }
    }

    /// Projected type of positional parameter `idx`, when every overload agrees on it.
    pub fn param_ty(&self, idx: usize) -> Option<PyType> {
        let mut found: Option<PyType> = None;
        for o in &self.overloads {
            let positional: Vec<&PyParam> = o
                .params
                .iter()
                .filter(|p| p.kind == PyParamKind::Positional)
                .collect();
            let ty = positional.get(idx).map(|p| p.ty.clone())?;
            match &found {
                None => found = Some(ty),
                Some(prev) if *prev == ty => {}
                Some(_) => return None,
            }
        }
        found
    }
}

/// Re-export recorded by `from <module> import <name> [as <alias>]` / `import a.b as c`.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Reexport {
    Name { module: String, name: String },
    Module(String),
}

/// One parsed `.pyi` file (definitions local to it plus unresolved re-exports).
#[derive(Clone, Debug, Default)]
pub struct PyStubFile {
    pub module: String,
    pub path: PathBuf,
    pub functions: BTreeMap<String, PyFunction>,
    pub constants: BTreeMap<String, (String, PyType)>,
    pub classes: BTreeSet<String>,
    reexports: BTreeMap<String, Reexport>,
    star_imports: Vec<String>,
}

impl PyStubFile {
    /// Public names the module exposes: local functions, constants and classes plus re-exports.
    pub fn public_names(&self) -> Vec<String> {
        let mut names: BTreeSet<String> = BTreeSet::new();
        names.extend(self.functions.keys().cloned());
        names.extend(self.constants.keys().cloned());
        names.extend(self.classes.iter().cloned());
        names.extend(self.reexports.keys().cloned());
        names.into_iter().filter(|n| !n.starts_with('_')).collect()
    }
}

/// What a dotted name resolves to in a stub set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PySymbol {
    Function(PyFunction),
    Constant { annotation: String, ty: PyType },
    Class(String),
    Module(String),
}

/// Lazily loaded stub files of one compilation, keyed by module name.
#[derive(Debug, Default)]
pub struct PyStubSet {
    dirs: Vec<PathBuf>,
    probe_host: bool,
    cache: HashMap<String, Option<PyStubFile>>,
}

impl PyStubSet {
    /// Creates a stub set searching `dirs` first, then `AVOCET_PY_STUB_PATH` and the host Python
    /// `sys.path` (see the module docs).
    pub fn new(dirs: Vec<PathBuf>) -> Self {
        Self {
            dirs,
            probe_host: true,
            cache: HashMap::new(),
        }
    }

    /// Stub set searching only `dirs` (no environment or interpreter probing; for tests).
    pub fn with_dirs_only(dirs: Vec<PathBuf>) -> Self {
        Self {
            probe_host: false,
            ..Self::new(dirs)
        }
    }

    /// Path of the stub file for `module`, if any.
    pub fn locate(&self, module: &str) -> Option<PathBuf> {
        if let Some(p) = self.dirs.iter().find_map(|d| stub_file_in(d, module)) {
            return Some(p);
        }
        if !self.probe_host {
            return None;
        }
        env_stub_dirs()
            .iter()
            .chain(host_python_sys_path().iter())
            .find_map(|d| stub_file_in(d, module))
    }

    /// Loads (and caches) the stub file of `module`.
    pub fn file(&mut self, module: &str) -> Option<&PyStubFile> {
        if !self.cache.contains_key(module) {
            let parsed = self.locate(module).and_then(|path| {
                let text = std::fs::read_to_string(&path).ok()?;
                let is_pkg = path
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy() == "__init__.pyi");
                Some(parse_py_stub(module, &text, is_pkg, path))
            });
            self.cache.insert(module.to_string(), parsed);
        }
        self.cache.get(module).and_then(Option::as_ref)
    }

    /// Resolves `name` (possibly dotted: `linalg.norm`) inside `module`, following re-exports,
    /// star imports and submodules.
    pub fn lookup(&mut self, module: &str, name: &str) -> Option<PySymbol> {
        self.lookup_depth(module, name, 0)
    }

    fn lookup_depth(&mut self, module: &str, name: &str, depth: usize) -> Option<PySymbol> {
        if depth > 16 {
            return None;
        }
        if let Some((head, rest)) = name.split_once('.') {
            return match self.lookup_depth(module, head, depth + 1) {
                Some(PySymbol::Module(sub)) => self.lookup_depth(&sub, rest, depth + 1),
                None => {
                    let sub = format!("{module}.{head}");
                    self.file(&sub)?;
                    self.lookup_depth(&sub, rest, depth + 1)
                }
                _ => None,
            };
        }
        let file = self.file(module)?.clone();
        if let Some(f) = file.functions.get(name) {
            return Some(PySymbol::Function(f.clone()));
        }
        if let Some((ann, ty)) = file.constants.get(name) {
            return Some(PySymbol::Constant {
                annotation: ann.clone(),
                ty: ty.clone(),
            });
        }
        if file.classes.contains(name) {
            return Some(PySymbol::Class(name.to_string()));
        }
        match file.reexports.get(name) {
            Some(Reexport::Name { module: m, name: n }) => {
                // `from pkg import sub` may name a submodule rather than a symbol.
                return self.lookup_depth(m, n, depth + 1).or_else(|| {
                    let sub = format!("{m}.{n}");
                    self.file(&sub).map(|_| PySymbol::Module(sub))
                });
            }
            Some(Reexport::Module(m)) => return Some(PySymbol::Module(m.clone())),
            None => {}
        }
        for star in &file.star_imports {
            if name.starts_with('_') {
                break;
            }
            if let Some(sym) = self.lookup_depth(star, name, depth + 1) {
                return Some(sym);
            }
        }
        None
    }
}

fn stub_file_in(dir: &Path, module: &str) -> Option<PathBuf> {
    let parts: Vec<&str> = module.split('.').collect();
    let rel: PathBuf = parts.iter().collect();
    let mut candidates = vec![
        dir.join(&rel).join("__init__.pyi"),
        dir.join(&rel).with_extension("pyi"),
    ];
    // PEP 561 stub-only packages: `numpy-stubs/__init__.pyi`.
    let mut stub_rel = PathBuf::from(format!("{}-stubs", parts[0]));
    for p in &parts[1..] {
        stub_rel.push(p);
    }
    candidates.push(dir.join(&stub_rel).join("__init__.pyi"));
    if parts.len() > 1 {
        candidates.push(dir.join(&stub_rel).with_extension("pyi"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn env_stub_dirs() -> Vec<PathBuf> {
    std::env::var_os("AVOCET_PY_STUB_PATH")
        .map(|v| std::env::split_paths(&v).collect())
        .unwrap_or_default()
}

/// Candidate host interpreters: `AVOCET_PYTHON`, then `python3` / `python` on `PATH`.
pub fn host_python_candidates() -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(p) = std::env::var("AVOCET_PYTHON")
        && !p.is_empty()
    {
        out.push(p);
    }
    out.push("python3".to_string());
    out.push("python".to_string());
    out
}

/// `sys.path` of the host Python interpreter (cached; empty when none runs).
pub fn host_python_sys_path() -> &'static [PathBuf] {
    static PATHS: OnceLock<Vec<PathBuf>> = OnceLock::new();
    PATHS.get_or_init(|| {
        for exe in host_python_candidates() {
            let out = std::process::Command::new(&exe)
                .args(["-c", "import sys\nfor p in sys.path:\n    print(p)"])
                .stderr(std::process::Stdio::null())
                .output();
            if let Ok(out) = out
                && out.status.success()
            {
                return String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(PathBuf::from)
                    .filter(|p| p.is_dir())
                    .collect();
            }
        }
        Vec::new()
    })
}

// ---------------------------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------------------------

/// One logical line (bracket continuations joined) with its indentation.
struct Logical {
    indent: usize,
    text: String,
}

fn strip_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    for (i, c) in line.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '#' => return &line[..i],
            None => {}
        }
    }
    line
}

fn logical_lines(src: &str) -> Vec<Logical> {
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut indent = 0;
    let mut depth: i32 = 0;
    let mut in_docstring: Option<&str> = None;
    for raw in src.lines() {
        if let Some(delim) = in_docstring {
            if raw.contains(delim) {
                in_docstring = None;
            }
            continue;
        }
        let trimmed = raw.trim_start();
        if depth == 0 {
            for delim in ["\"\"\"", "'''"] {
                if let Some(rest) = trimmed.strip_prefix(delim) {
                    if !rest.contains(delim) {
                        in_docstring = Some(delim);
                    }
                    break;
                }
            }
            if in_docstring.is_some() || trimmed.starts_with("\"\"\"") || trimmed.starts_with("'''")
            {
                continue;
            }
        }
        let line = strip_comment(raw);
        if line.trim().is_empty() {
            continue;
        }
        if depth == 0 {
            indent = line.len() - line.trim_start().len();
            buf.clear();
        } else {
            buf.push(' ');
        }
        buf.push_str(line.trim());
        for c in line.chars() {
            match c {
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth -= 1,
                _ => {}
            }
        }
        let continued = buf.ends_with('\\');
        if continued {
            buf.pop();
        }
        if depth <= 0 && !continued {
            depth = 0;
            out.push(Logical {
                indent,
                text: std::mem::take(&mut buf),
            });
        }
    }
    out
}

/// Splits on `sep` at bracket depth 0.
fn split_top(s: &str, sep: char) -> Vec<String> {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for c in s.chars() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
                cur.push(c);
                continue;
            }
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                cur.push(c);
                continue;
            }
            None => {}
        }
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            _ => {}
        }
        if c == sep && depth == 0 {
            parts.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    if !cur.trim().is_empty() {
        parts.push(cur);
    }
    parts
}

/// Index of the bracket closing the one at `open` (same kind), if any.
fn matching_close(s: &str, open: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let (o, c) = (bytes[open], if bytes[open] == b'(' { b')' } else { b']' });
    let mut depth = 0;
    for (i, &b) in bytes.iter().enumerate().skip(open) {
        if b == o {
            depth += 1;
        } else if b == c {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
    }
    None
}

fn parse_def(text: &str) -> Option<PyFnSig> {
    let rest = text
        .strip_prefix("async def ")
        .or_else(|| text.strip_prefix("def "))?
        .trim_start();
    let name_end = rest
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    let name = rest[..name_end].to_string();
    if name.is_empty() {
        return None;
    }
    let mut pos = name_end;
    let after = &rest[pos..];
    if after.starts_with('[') {
        pos += matching_close(after, 0)? + 1; // PEP 695 type parameters
    }
    let open = pos + rest[pos..].find('(')?;
    let close = matching_close(rest, open)?;
    let params_src = &rest[open + 1..close];
    let tail = rest[close + 1..].trim();
    let ret_annotation = tail.strip_prefix("->").map(|r| {
        let r = r.trim();
        // Drop the body (`: ...`) at depth 0.
        let parts = split_top(r, ':');
        parts.first().map_or(r, |p| p.as_str()).trim().to_string()
    });

    let mut params = Vec::new();
    let mut kind = PyParamKind::Positional;
    for raw in split_top(params_src, ',') {
        let p = raw.trim();
        if p.is_empty() || p == "/" {
            continue;
        }
        if p == "*" {
            kind = PyParamKind::KeywordOnly;
            continue;
        }
        let (this_kind, body) = if let Some(b) = p.strip_prefix("**") {
            (PyParamKind::VarKwargs, b)
        } else if let Some(b) = p.strip_prefix('*') {
            (PyParamKind::VarArgs, b)
        } else {
            (kind, p)
        };
        let eq_parts = split_top(body, '=');
        let has_default = eq_parts.len() > 1;
        let decl = eq_parts.first().map_or(body, |s| s.as_str());
        let colon = split_top(decl, ':');
        let Some(pname) = colon
            .first()
            .map(|name| name.trim())
            .filter(|name| !name.is_empty())
        else {
            continue;
        };
        let annotation = (colon.len() > 1).then(|| colon[1..].join(":").trim().to_string());
        let ty = annotation
            .as_deref()
            .map_or(PyType::Object("Any".to_string()), PyType::from_annotation);
        params.push(PyParam {
            name: pname.to_string(),
            annotation,
            ty,
            has_default,
            kind: this_kind,
        });
        if this_kind == PyParamKind::VarArgs {
            kind = PyParamKind::KeywordOnly;
        }
    }
    let ret = ret_annotation
        .as_deref()
        .map_or(PyType::Object("Any".to_string()), PyType::from_annotation);
    Some(PyFnSig {
        name,
        params,
        ret_annotation,
        ret,
    })
}

/// Resolves a (possibly relative) `from` target against the importing module.
fn resolve_from_module(current: &str, is_pkg: bool, target: &str) -> String {
    let dots = target.chars().take_while(|c| *c == '.').count();
    if dots == 0 {
        return target.to_string();
    }
    let mut base: Vec<&str> = current.split('.').collect();
    if !is_pkg {
        base.pop();
    }
    for _ in 1..dots {
        base.pop();
    }
    let rest = &target[dots..];
    if rest.is_empty() {
        base.join(".")
    } else if base.is_empty() {
        rest.to_string()
    } else {
        format!("{}.{rest}", base.join("."))
    }
}

/// Parses one stub file. `is_pkg` is `true` for `__init__.pyi` (relative imports resolve inside
/// the package itself).
pub fn parse_py_stub(module: &str, src: &str, is_pkg: bool, path: PathBuf) -> PyStubFile {
    let mut file = PyStubFile {
        module: module.to_string(),
        path,
        ..PyStubFile::default()
    };
    // Block stack: (indent, transparent). `if` / `else` / `try` blocks stay module level.
    let mut stack: Vec<(usize, bool)> = Vec::new();
    for line in logical_lines(src) {
        while stack.last().is_some_and(|(i, _)| *i >= line.indent) {
            stack.pop();
        }
        let module_level = stack.iter().all(|(_, transparent)| *transparent);
        let text = line.text.as_str();
        let is_header = text.ends_with(':');
        if module_level {
            parse_statement(&mut file, text, is_pkg);
        }
        if is_header {
            let transparent = ["if ", "elif ", "else", "try", "except", "finally"]
                .iter()
                .any(|k| text.starts_with(k));
            stack.push((line.indent, transparent && module_level));
        }
    }
    file
}

fn parse_statement(file: &mut PyStubFile, text: &str, is_pkg: bool) {
    if text.starts_with("def ") || text.starts_with("async def ") {
        if let Some(sig) = parse_def(text) {
            file.functions
                .entry(sig.name.clone())
                .or_insert_with(|| PyFunction {
                    name: sig.name.clone(),
                    overloads: Vec::new(),
                })
                .overloads
                .push(sig);
        }
        return;
    }
    if let Some(rest) = text.strip_prefix("class ") {
        let end = rest
            .find(|c: char| !(c.is_alphanumeric() || c == '_'))
            .unwrap_or(rest.len());
        if end > 0 {
            file.classes.insert(rest[..end].to_string());
        }
        return;
    }
    if let Some(rest) = text.strip_prefix("from ") {
        let Some((target, names)) = rest.split_once(" import ") else {
            return;
        };
        let target = resolve_from_module(&file.module, is_pkg, target.trim());
        let names = names.trim().trim_start_matches('(').trim_end_matches(')');
        for item in split_top(names, ',') {
            let item = item.trim();
            if item == "*" {
                file.star_imports.push(target.clone());
                continue;
            }
            let (orig, alias) = match item.split_once(" as ") {
                Some((o, a)) => (o.trim(), a.trim()),
                None => (item, item),
            };
            if !orig.is_empty() {
                file.reexports.insert(
                    alias.to_string(),
                    Reexport::Name {
                        module: target.clone(),
                        name: orig.to_string(),
                    },
                );
            }
        }
        return;
    }
    if let Some(rest) = text.strip_prefix("import ") {
        for item in split_top(rest, ',') {
            let item = item.trim();
            if let Some((orig, alias)) = item.split_once(" as ") {
                file.reexports.insert(
                    alias.trim().to_string(),
                    Reexport::Module(orig.trim().into()),
                );
            }
        }
        return;
    }
    if text.starts_with('@') || text.starts_with("if ") || text.starts_with("type ") {
        return;
    }
    // `name: annotation [= value]` (module constants; `TypeAlias` / `Final` unwrapped).
    let parts = split_top(text, ':');
    if parts.len() >= 2 {
        let name = parts[0].trim();
        if !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_') {
            let rest = parts[1..].join(":");
            let ann = split_top(&rest, '=')
                .first()
                .map_or(String::new(), |a| a.trim().to_string());
            if ann == "TypeAlias" || ann.starts_with("TypeVar") {
                return;
            }
            let inner = ann
                .strip_prefix("Final[")
                .and_then(|a| a.strip_suffix(']'))
                .unwrap_or(&ann)
                .to_string();
            let ty = PyType::from_annotation(&inner);
            file.constants.insert(name.to_string(), (inner, ty));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MATHLIKE: &str = r#"
"""Demo stub."""
import sys
from typing import overload, SupportsFloat

pi: float
e: Final[float]
DEBUG: bool = ...

def sqrt(x: SupportsFloat, /) -> float: ...
def gcd(*integers: int) -> int: ...
def isclose(a: float, b: float, *, rel_tol: float = 1e-09, abs_tol: float = 0.0) -> bool: ...
def hypot(*coordinates: float) -> float: ...
def label(x: int,
          sep: str = ", ",  # trailing comment
          ) -> str: ...
@overload
def pick(x: int) -> int: ...
@overload
def pick(x: str, y: int = 0) -> str: ...
def mean[T: float](data: list[float]) -> float: ...
def nothing() -> None: ...
def values(n: int) -> list[float]: ...

class Point:
    x: float
    def norm(self) -> float: ...

if sys.version_info >= (3, 11):
    def cbrt(x: float, /) -> float: ...
else:
    def legacy() -> int: ...
"#;

    #[test]
    fn parses_signatures_overloads_and_constants() {
        let f = parse_py_stub("mathlike", MATHLIKE, false, PathBuf::new());
        let sqrt = &f.functions["sqrt"];
        assert_eq!(sqrt.min_positional(), 1);
        assert_eq!(sqrt.max_positional(), Some(1));
        assert_eq!(sqrt.ret(), PyType::Float);
        assert_eq!(f.functions["gcd"].max_positional(), None);
        let isclose = &f.functions["isclose"];
        assert_eq!(
            (isclose.min_positional(), isclose.max_positional()),
            (2, Some(2))
        );
        assert_eq!(isclose.ret(), PyType::Bool);
        assert_eq!(f.functions["label"].max_positional(), Some(2));
        assert_eq!(f.functions["label"].ret(), PyType::Str);
        let pick = &f.functions["pick"];
        assert_eq!(pick.overloads.len(), 2);
        assert_eq!((pick.min_positional(), pick.max_positional()), (1, Some(2)));
        assert!(matches!(pick.ret(), PyType::Object(_)));
        assert_eq!(pick.param_ty(0), None);
        assert_eq!(f.functions["mean"].ret(), PyType::Float);
        assert_eq!(
            f.functions["mean"].param_ty(0),
            Some(PyType::List(Box::new(PyType::Float)))
        );
        assert_eq!(f.functions["nothing"].ret(), PyType::NoneType);
        assert_eq!(
            f.functions["values"].ret().avocet_name(),
            "[f64]".to_string()
        );
        assert!(f.functions.contains_key("cbrt") && f.functions.contains_key("legacy"));
        assert!(
            !f.functions.contains_key("norm"),
            "methods are not module functions"
        );
        assert_eq!(f.constants["pi"].1, PyType::Float);
        assert_eq!(f.constants["e"].1, PyType::Float);
        assert_eq!(f.constants["DEBUG"].1, PyType::Bool);
        assert!(f.classes.contains("Point"));
        assert_eq!(
            f.functions["isclose"].overloads[0].to_py_string(),
            "def isclose(a: float, b: float, *, rel_tol: float = ..., abs_tol: float = ...) -> bool"
        );
    }

    #[test]
    fn projects_numpy_scalar_annotations() {
        assert_eq!(PyType::from_annotation("np.float64"), PyType::Float);
        assert_eq!(PyType::from_annotation("numpy.int64"), PyType::Int);
        assert_eq!(PyType::from_annotation("float64"), PyType::Float);
        assert_eq!(PyType::from_annotation("'str'"), PyType::Str);
        assert!(matches!(
            PyType::from_annotation("NDArray[np.float64]"),
            PyType::Object(_)
        ));
        assert!(matches!(
            PyType::from_annotation("list[Point]"),
            PyType::Object(_)
        ));
    }

    #[test]
    fn follows_reexports_star_imports_and_submodules() {
        let dir = std::env::temp_dir().join(format!("avocet_pystub_{}", std::process::id()));
        let pkg = dir.join("demo");
        std::fs::create_dir_all(pkg.join("_core")).unwrap();
        std::fs::create_dir_all(pkg.join("linalg")).unwrap();
        std::fs::write(
            pkg.join("__init__.pyi"),
            "from demo._core.fromnumeric import (\n    mean as mean,\n    std,\n)\nfrom ._core.shape import *\nfrom . import linalg as linalg\nimport demo.linalg as la\n",
        )
        .unwrap();
        std::fs::write(pkg.join("_core").join("__init__.pyi"), "").unwrap();
        std::fs::write(
            pkg.join("_core").join("fromnumeric.pyi"),
            "def mean(a: object) -> float: ...\ndef std(a: object, ddof: float = 0) -> float: ...\n",
        )
        .unwrap();
        std::fs::write(
            pkg.join("_core").join("shape.pyi"),
            "def reshape(a: object, n: int) -> object: ...\ndef _private() -> int: ...\n",
        )
        .unwrap();
        std::fs::write(
            pkg.join("linalg").join("__init__.pyi"),
            "def norm(x: object) -> float: ...\n",
        )
        .unwrap();

        let mut set = PyStubSet::with_dirs_only(vec![dir.clone()]);
        assert!(
            matches!(set.lookup("demo", "mean"), Some(PySymbol::Function(f)) if f.ret() == PyType::Float)
        );
        assert!(
            matches!(set.lookup("demo", "std"), Some(PySymbol::Function(f)) if f.max_positional() == Some(2))
        );
        assert!(matches!(
            set.lookup("demo", "reshape"),
            Some(PySymbol::Function(_))
        ));
        assert_eq!(set.lookup("demo", "_private"), None);
        assert!(matches!(
            set.lookup("demo", "linalg.norm"),
            Some(PySymbol::Function(_))
        ));
        assert!(matches!(
            set.lookup("demo", "la.norm"),
            Some(PySymbol::Function(_))
        ));
        assert_eq!(set.lookup("demo", "nope"), None);
        assert_eq!(set.lookup("missing_module", "x"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
