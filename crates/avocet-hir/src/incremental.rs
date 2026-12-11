//! Fine-grained file/module `salsa` incremental queries for `avocet-hir` (Week 24).
//!
//! ## Early-Cutoff Architecture
//!
//! ```text
//! SourceModule (input)
//!    │
//!    ├─► parse_module(db, m) ──────────► ParsedModule
//!    │      │
//!    │      ├─► module_interface(db, m) ─► ModuleInterface (span-free, body-free!)
//!    │      │                                  ▲ EARLY-CUTOFF BARRIER
//!    │      └─► module_export(db, m) ────► Arc<ModuleExport> (span-free!)
//!    │                                         │
//!    └─► check_module_hir(db, m, deps) ◄───────┘ (only re-runs if `m` or imported API changed!)
//! ```
//!
//! Editing a function body inside module `M` changes `parse_module(M)` and `check_module_hir(M)`,
//! while `module_interface(M)` and `module_export(M)` remain bit-identical (`PartialEq`).
//! Consequently, `salsa` short-circuits all downstream modules that import `M` with **0** HIR/MIR
//! re-executions!

use std::cell::Cell;
use std::sync::Arc;

use avocet_diag::{Diagnostic, SourceFile};
use avocet_parser::{
    EnumVariantKind, GenericBound, Ident, Item, Path, Program, TypeExpr, TypeKind,
};

use crate::hir::HirProgram;
use crate::modules::{ModuleExport, ModuleRegistry};

thread_local! {
    static PARSE_RUNS: Cell<u64> = const { Cell::new(0) };
    static INTERFACE_RUNS: Cell<u64> = const { Cell::new(0) };
    static EXPORT_RUNS: Cell<u64> = const { Cell::new(0) };
    static HIR_RUNS: Cell<u64> = const { Cell::new(0) };
}

/// Telemetry counters for `avocet-hir` incremental `salsa` query executions on the current thread.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct HirIncrementalStats {
    pub parse_runs: u64,
    pub interface_runs: u64,
    pub export_runs: u64,
    pub hir_runs: u64,
}

/// Returns a snapshot of `avocet-hir` incremental query execution counts for the current thread.
pub fn hir_incremental_stats() -> HirIncrementalStats {
    HirIncrementalStats {
        parse_runs: PARSE_RUNS.with(Cell::get),
        interface_runs: INTERFACE_RUNS.with(Cell::get),
        export_runs: EXPORT_RUNS.with(Cell::get),
        hir_runs: HIR_RUNS.with(Cell::get),
    }
}

/// Resets `avocet-hir` incremental query telemetry counters on the current thread.
pub fn reset_hir_incremental_stats() {
    PARSE_RUNS.with(|c| c.set(0));
    INTERFACE_RUNS.with(|c| c.set(0));
    EXPORT_RUNS.with(|c| c.set(0));
    HIR_RUNS.with(|c| c.set(0));
}

/// In-memory `.avo` source module tracked by `salsa`.
#[salsa::input]
pub struct SourceModule {
    #[return_ref]
    pub module_name: String,
    #[return_ref]
    pub path: String,
    #[return_ref]
    pub text: String,
}

/// Explicit direct module dependencies for a [`SourceModule`].
#[salsa::input]
pub struct ProjectDeps {
    #[return_ref]
    pub deps: Vec<SourceModule>,
}

/// Memoized AST + parse diagnostics for a single [`SourceModule`].
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedModule {
    pub program: Arc<Program>,
    pub diagnostics: Vec<Diagnostic>,
}

impl Eq for ParsedModule {}

/// Span-free, body-free canonical public/item interface of a [`SourceModule`].
///
/// Serves as the primary `salsa` early-cutoff barrier: modifying a function body leaves
/// `ModuleInterface` completely unchanged (`==`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleInterface {
    pub module_name: String,
    pub imports: Vec<String>,
    pub item_signatures: Vec<String>,
    pub interface_hash: u64,
}

/// Memoized HIR lowering + static type checking output for a single [`SourceModule`].
#[derive(Clone, Debug, PartialEq)]
pub struct CheckedHirModule {
    pub program: Option<Arc<HirProgram>>,
    pub diagnostics: Vec<Diagnostic>,
    pub interface_hash: u64,
}

impl Eq for CheckedHirModule {}

/// Incremental `salsa` query: parses a single [`SourceModule`].
#[salsa::tracked]
pub fn parse_module(db: &dyn salsa::Database, file: SourceModule) -> ParsedModule {
    PARSE_RUNS.with(|c| c.set(c.get() + 1));
    let source = SourceFile::new(file.path(db).clone(), file.text(db).clone());
    let parsed = avocet_parser::parse(&source);
    ParsedModule {
        program: Arc::new(parsed.program),
        diagnostics: parsed.diagnostics,
    }
}

/// Incremental `salsa` early-cutoff query: extracts the span-free, body-free canonical
/// signature surface of `file`.
#[salsa::tracked]
pub fn module_interface(db: &dyn salsa::Database, file: SourceModule) -> ModuleInterface {
    INTERFACE_RUNS.with(|c| c.set(c.get() + 1));
    let parsed = parse_module(db, file);
    let module_name = file.module_name(db).clone();
    let mut imports = Vec::new();
    let mut item_signatures = Vec::new();

    for item in &parsed.program.items {
        match item {
            Item::Use(u) => {
                imports.push(format_path(&u.path));
            }
            Item::Fn(f) => {
                let vis = if f.is_pub { "pub " } else { "" };
                let async_kw = if f.is_async { "async " } else { "" };
                let generics = format_generics(&f.generic_params, &f.generic_bounds);
                let params = f
                    .params
                    .iter()
                    .map(|p| {
                        let m = if p.is_mut { "mut " } else { "" };
                        let ty = format_type_expr(&p.ty);
                        format!("{}:{m}{ty}", p.name.name)
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                let ret = f
                    .return_type
                    .as_ref()
                    .map_or_else(|| "()".to_string(), format_type_expr);
                item_signatures.push(format!(
                    "{vis}{async_kw}fn {}{generics}({params})->{ret}",
                    f.name.name
                ));
            }
            Item::ExternFn(f) => {
                let vis = if f.is_pub { "pub " } else { "" };
                let async_kw = if f.signature.is_async { "async " } else { "" };
                let generics =
                    format_generics(&f.signature.generic_params, &f.signature.generic_bounds);
                let params = f
                    .signature
                    .params
                    .iter()
                    .map(|p| {
                        let m = if p.is_mut { "mut " } else { "" };
                        format!("{}:{m}{}", p.name.name, format_type_expr(&p.ty))
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                let ret = f
                    .signature
                    .return_type
                    .as_ref()
                    .map_or_else(|| "()".to_string(), format_type_expr);
                item_signatures.push(format!(
                    "{vis}extern {async_kw}fn {}{generics}({params})->{ret}",
                    f.signature.name.name
                ));
            }
            Item::Struct(s) => {
                let vis = if s.is_pub { "pub " } else { "" };
                let generics = format_generics(&s.generic_params, &s.generic_bounds);
                let fields = s
                    .fields
                    .iter()
                    .map(|f| {
                        let fv = if f.is_pub { "pub " } else { "" };
                        let def = if f.default.is_some() { "=_" } else { "" };
                        format!("{fv}{}:{}{def}", f.name.name, format_type_expr(&f.ty))
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                item_signatures.push(format!("{vis}struct {}{generics}{{{fields}}}", s.name.name));
            }
            Item::Enum(e) => {
                let vis = if e.is_pub { "pub " } else { "" };
                let generics = format_generics(&e.generic_params, &e.generic_bounds);
                let vars = e
                    .variants
                    .iter()
                    .map(|v| {
                        let vk = match &v.kind {
                            EnumVariantKind::Unit => String::new(),
                            EnumVariantKind::Tuple(tys) => {
                                let inner = tys
                                    .iter()
                                    .map(format_type_expr)
                                    .collect::<Vec<_>>()
                                    .join(",");
                                format!("({inner})")
                            }
                            EnumVariantKind::Struct(fs) => {
                                let inner = fs
                                    .iter()
                                    .map(|f| format!("{}:{}", f.name.name, format_type_expr(&f.ty)))
                                    .collect::<Vec<_>>()
                                    .join(",");
                                format!("{{{inner}}}")
                            }
                        };
                        format!("{}{vk}", v.name.name)
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                item_signatures.push(format!("{vis}enum {}{generics}{{{vars}}}", e.name.name));
            }
            Item::Trait(t) => {
                let vis = if t.is_pub { "pub " } else { "" };
                let generics = format_generics(&t.generic_params, &t.generic_bounds);
                let methods = t
                    .methods
                    .iter()
                    .map(|m| m.name.name.clone())
                    .collect::<Vec<_>>()
                    .join(",");
                item_signatures.push(format!("{vis}trait {}{generics}{{{methods}}}", t.name.name));
            }
            Item::Impl(imp) => {
                let tr = imp.trait_path.as_ref().map(format_path).unwrap_or_default();
                let tgt = format_type_expr(&imp.target_type);
                let methods = imp
                    .methods
                    .iter()
                    .map(|m| m.name.name.clone())
                    .collect::<Vec<_>>()
                    .join(",");
                item_signatures.push(format!("impl {tr} for {tgt}{{{methods}}}"));
            }
            Item::Const(c) => {
                let vis = if c.is_pub { "pub " } else { "" };
                let ty = format_type_expr(&c.ty);
                item_signatures.push(format!("{vis}const {}:{ty}", c.name.name));
            }
            Item::Test(_) => {}
        }
    }

    let mut hash = fnv1a_init();
    fnv1a_str(&mut hash, &module_name);
    for imp in &imports {
        fnv1a_str(&mut hash, imp);
    }
    for sig in &item_signatures {
        fnv1a_str(&mut hash, sig);
    }

    ModuleInterface {
        module_name,
        imports,
        item_signatures,
        interface_hash: hash,
    }
}

/// Incremental `salsa` query: produces a span-free [`ModuleExport`] for downstream importers.
///
/// Only changes when the module's exported signatures change (early-cutoff on body edits!).
#[salsa::tracked]
pub fn module_export(db: &dyn salsa::Database, file: SourceModule) -> Arc<ModuleExport> {
    EXPORT_RUNS.with(|c| c.set(c.get() + 1));
    let _iface = module_interface(db, file);
    let parsed = parse_module(db, file);
    let source = SourceFile::new(file.path(db).clone(), file.text(db).clone());
    let hir = crate::lower_and_check(&source, &parsed.program);
    let mut export = ModuleExport::from_hir(file.module_name(db).clone(), &hir.program);
    export.strip_spans();
    Arc::new(export)
}

/// Incremental `salsa` query: lowers and type-checks a single [`SourceModule`] against its
/// direct dependencies' span-free [`ModuleExport`] surfaces.
#[salsa::tracked]
pub fn check_module_hir(
    db: &dyn salsa::Database,
    file: SourceModule,
    deps: ProjectDeps,
) -> CheckedHirModule {
    HIR_RUNS.with(|c| c.set(c.get() + 1));
    let iface = module_interface(db, file);
    let parsed = parse_module(db, file);
    if !parsed.diagnostics.is_empty() {
        return CheckedHirModule {
            program: None,
            diagnostics: parsed.diagnostics,
            interface_hash: iface.interface_hash,
        };
    }

    let source = SourceFile::new(file.path(db).clone(), file.text(db).clone());
    let dep_list = deps.deps(db);
    let res = if dep_list.is_empty() {
        crate::lower_and_check(&source, &parsed.program)
    } else {
        let mut registry = ModuleRegistry::new();
        for dep in dep_list {
            let exp = module_export(db, *dep);
            registry.register((*exp).clone());
        }
        crate::lower_with_registry(&source, &parsed.program, &registry)
    };

    CheckedHirModule {
        program: Some(Arc::new(res.program)),
        diagnostics: res.diagnostics,
        interface_hash: iface.interface_hash,
    }
}

fn format_path(path: &Path) -> String {
    path.segments
        .iter()
        .map(|id| id.name.as_str())
        .collect::<Vec<_>>()
        .join(".")
}

fn format_generics(params: &[Ident], bounds: &[GenericBound]) -> String {
    if params.is_empty() {
        return String::new();
    }
    let inner = params
        .iter()
        .map(|g| {
            let bs: Vec<String> = bounds
                .iter()
                .filter(|b| b.param.name == g.name)
                .flat_map(|b| b.traits.iter().map(format_path))
                .collect();
            if bs.is_empty() {
                g.name.clone()
            } else {
                format!("{}:{}", g.name, bs.join("+"))
            }
        })
        .collect::<Vec<_>>()
        .join(",");
    format!("<{inner}>")
}

fn format_type_expr(ty: &TypeExpr) -> String {
    match &ty.kind {
        TypeKind::Named { path, generic_args } => {
            let base = format_path(path);
            if generic_args.is_empty() {
                base
            } else {
                let args = generic_args
                    .iter()
                    .map(format_type_expr)
                    .collect::<Vec<_>>()
                    .join(",");
                format!("{base}<{args}>")
            }
        }
        TypeKind::Optional(inner) => format!("{}?", format_type_expr(inner)),
        TypeKind::List(inner) => format!("[{}]", format_type_expr(inner)),
        TypeKind::Map { key, value } => {
            format!("{{{}:{}}}", format_type_expr(key), format_type_expr(value))
        }
        TypeKind::Tuple(elems) => {
            let inner = elems
                .iter()
                .map(format_type_expr)
                .collect::<Vec<_>>()
                .join(",");
            format!("({inner})")
        }
        TypeKind::Fn {
            params,
            return_type,
        } => {
            let ps = params
                .iter()
                .map(format_type_expr)
                .collect::<Vec<_>>()
                .join(",");
            let r = return_type
                .as_ref()
                .map_or_else(|| "()".to_string(), |t| format_type_expr(t));
            format!("fn({ps})->{r}")
        }
        TypeKind::SelfType => "Self".to_string(),
        TypeKind::Error => "<error>".to_string(),
    }
}

#[inline]
pub fn fnv1a_init() -> u64 {
    0xcbf2_9ce4_8422_2325
}

#[inline]
pub fn fnv1a_bytes(hash: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *hash ^= u64::from(b);
        *hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
}

#[inline]
pub fn fnv1a_str(hash: &mut u64, s: &str) {
    fnv1a_bytes(hash, s.as_bytes());
    fnv1a_bytes(hash, &[0xff]);
}
