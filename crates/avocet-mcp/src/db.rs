//! Incremental `salsa`-backed virtual buffer validation and symbol indexing pipeline.

use std::sync::Arc;

use avocet_diag::{Diagnostic, SourceFile};
use avocet_hir::{HirProgram, ModuleExport, ModuleIndex, ModuleRegistry, build_module_index};
use avocet_mir::MirProgram;
use avocet_parser::Item;

/// In-memory virtual `.avo` file tracked by `salsa`.
#[salsa::input]
pub struct VirtualFile {
    #[return_ref]
    pub path: String,
    #[return_ref]
    pub text: String,
    /// The module path other files `use` it by (`geo.acc`).
    #[return_ref]
    pub module: String,
}

/// Direct virtual-buffer dependencies for a [`VirtualFile`] (resolved from its `use` items).
#[salsa::input]
pub struct VirtualDeps {
    #[return_ref]
    pub deps: Vec<VirtualFile>,
}

/// Memoized parse result + raw imported module paths for a [`VirtualFile`].
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedVirtualFile {
    pub program: Arc<avocet_parser::Program>,
    pub diagnostics: Vec<Diagnostic>,
    pub imports: Vec<String>,
}

impl Eq for ParsedVirtualFile {}

/// Memoized parse + HIR analysis output shared between checking and symbol indexing.
#[derive(Clone, Debug, PartialEq)]
pub struct AnalyzedFile {
    pub parse_diagnostics: Vec<Diagnostic>,
    pub hir_diagnostics: Vec<Diagnostic>,
    pub hir_program: Arc<HirProgram>,
}

impl Eq for AnalyzedFile {}

/// Memoized output of running `parse -> hir -> mir` on a `VirtualFile`.
#[derive(Clone, Debug, PartialEq)]
pub struct CheckedFile {
    pub diagnostics: Vec<Diagnostic>,
    pub mir_program: Option<MirProgram>,
}

impl Eq for CheckedFile {}

/// Incremental `salsa` query: parses a [`VirtualFile`] and records its imported module paths.
#[salsa::tracked]
pub fn parse_virtual_file(db: &dyn salsa::Database, file: VirtualFile) -> ParsedVirtualFile {
    let source = SourceFile::new(file.path(db).clone(), file.text(db).clone());
    let parsed = avocet_parser::parse(&source);
    let mut imports = Vec::new();
    for item in &parsed.program.items {
        if let Item::Use(u) = item {
            let mod_path = u
                .path
                .segments
                .iter()
                .map(|id| id.name.as_str())
                .collect::<Vec<_>>()
                .join(".");
            imports.push(mod_path);
        }
    }
    ParsedVirtualFile {
        program: Arc::new(parsed.program),
        diagnostics: parsed.diagnostics,
        imports,
    }
}

/// Incremental `salsa` early-cutoff query: extracts a span-free [`ModuleExport`] for downstream
/// virtual buffers that `use` this module.
#[salsa::tracked]
pub fn export_virtual_file(db: &dyn salsa::Database, file: VirtualFile) -> Arc<ModuleExport> {
    let parsed = parse_virtual_file(db, file);
    let path = file.path(db).clone();
    let mod_name = file.module(db).clone();
    let source = SourceFile::new(path, file.text(db).clone());
    let hir = avocet_hir::lower_and_check(&source, &parsed.program);
    let mut export = ModuleExport::from_hir(mod_name, &hir.program);
    export.strip_spans();
    Arc::new(export)
}

/// Shared incremental `salsa` query: parses and lowers a [`VirtualFile`] to HIR against its
/// direct [`VirtualDeps`].
#[salsa::tracked]
pub fn analyze_virtual_file(
    db: &dyn salsa::Database,
    file: VirtualFile,
    deps: VirtualDeps,
) -> AnalyzedFile {
    let parsed = parse_virtual_file(db, file);
    let source = SourceFile::new(file.path(db).clone(), file.text(db).clone());
    let dep_list = deps.deps(db);
    let hir = if dep_list.is_empty() {
        avocet_hir::lower_and_check(&source, &parsed.program)
    } else {
        let mut registry = ModuleRegistry::new();
        for dep in dep_list {
            let exp = export_virtual_file(db, *dep);
            registry.register((*exp).clone());
        }
        avocet_hir::lower_with_registry(&source, &parsed.program, &registry)
    };
    AnalyzedFile {
        parse_diagnostics: parsed.diagnostics,
        hir_diagnostics: hir.diagnostics,
        hir_program: Arc::new(hir.program),
    }
}

/// Incremental `salsa` query: re-runs full `parse -> hir -> mir` only when `file` or its
/// imported modules' exported API surfaces change.
#[salsa::tracked]
pub fn check_virtual_file(
    db: &dyn salsa::Database,
    file: VirtualFile,
    deps: VirtualDeps,
) -> CheckedFile {
    let analyzed = analyze_virtual_file(db, file, deps);
    let mut diagnostics = analyzed.parse_diagnostics;
    let mut mir_program = None;

    if diagnostics.is_empty() {
        diagnostics.extend(analyzed.hir_diagnostics);

        let source = SourceFile::new(file.path(db).clone(), file.text(db).clone());
        let mir = avocet_mir::lower_and_check_for_codegen(&source, &analyzed.hir_program);
        diagnostics.extend(mir.diagnostics);

        if diagnostics.is_empty() {
            mir_program = Some(mir.program);
        }
    }

    CheckedFile {
        diagnostics,
        mir_program,
    }
}

/// Incremental `salsa` query: extracts the memoized [`ModuleIndex`] (symbols, contracts,
/// invariants, call graph, and usage sites) for a single [`VirtualFile`].
#[salsa::tracked]
pub fn index_virtual_file(
    db: &dyn salsa::Database,
    file: VirtualFile,
    deps: VirtualDeps,
) -> Arc<ModuleIndex> {
    let analyzed = analyze_virtual_file(db, file, deps);
    let source = SourceFile::new(file.path(db).clone(), file.text(db).clone());
    Arc::new(build_module_index(&source, &analyzed.hir_program))
}
