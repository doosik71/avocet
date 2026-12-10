//! Incremental `salsa`-backed virtual buffer validation and symbol indexing pipeline.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use avocet_diag::{Diagnostic, SourceFile};
use avocet_hir::{
    Definition, HirProgram, ModuleExport, ModuleIndex, ModuleRegistry, build_module_index,
};
use avocet_mir::MirProgram;
use avocet_parser::Item;
use avocet_pkg::{ResolvedModule, ResolvedPackage, ResolvedWorkspace};
use salsa::Setter;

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
    pub imports: Vec<VirtualImport>,
    #[return_ref]
    pub errors: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VirtualImport {
    pub written: String,
    pub file: VirtualFile,
    pub deps: Option<VirtualDeps>,
}

pub fn update_virtual_deps(
    db: &mut salsa::DatabaseImpl,
    cache: &mut HashMap<String, VirtualDeps>,
    file: VirtualFile,
    imports: Vec<VirtualImport>,
    errors: Vec<(String, String)>,
) -> VirtualDeps {
    let key = file.path(db);
    if let Some(&existing) = cache.get(key) {
        if existing.imports(db) != &imports {
            existing.set_imports(db).to(imports);
        }
        if existing.errors(db) != &errors {
            existing.set_errors(db).to(errors);
        }
        existing
    } else {
        let key = key.clone();
        let deps = VirtualDeps::new(db, imports, errors);
        cache.insert(key, deps);
        deps
    }
}

/// Prepares scoped imports from editor buffers using the same resolver as the CLI.
pub fn prepare_package_deps(
    db: &mut salsa::DatabaseImpl,
    cache: &mut HashMap<String, VirtualDeps>,
    workspace: &ResolvedWorkspace,
    owner: &ResolvedPackage,
    file: VirtualFile,
    mut load: impl FnMut(&mut salsa::DatabaseImpl, ResolvedModule) -> Result<VirtualFile, String>,
) -> VirtualDeps {
    struct Project<'a, F> {
        workspace: &'a ResolvedWorkspace,
        cache: &'a mut HashMap<String, VirtualDeps>,
        active: HashSet<VirtualFile>,
        prepared: HashMap<VirtualFile, VirtualDeps>,
        load: F,
    }

    impl<F> Project<'_, F>
    where
        F: FnMut(&mut salsa::DatabaseImpl, ResolvedModule) -> Result<VirtualFile, String>,
    {
        fn prepare(
            &mut self,
            db: &mut salsa::DatabaseImpl,
            owner: &ResolvedPackage,
            file: VirtualFile,
        ) -> VirtualDeps {
            if let Some(&deps) = self.prepared.get(&file) {
                return deps;
            }
            self.active.insert(file);
            let mut imports = Vec::new();
            let mut errors = Vec::new();
            for written in parse_virtual_file(db, file).imports {
                match self.resolve(db, owner, &written) {
                    Ok(Some((dep, deps))) => imports.push(VirtualImport {
                        written,
                        file: dep,
                        deps: Some(deps),
                    }),
                    Ok(None) => {}
                    Err(reason) => errors.push((written, reason)),
                }
            }
            self.active.remove(&file);
            let deps = update_virtual_deps(db, self.cache, file, imports, errors);
            self.prepared.insert(file, deps);
            deps
        }

        fn resolve(
            &mut self,
            db: &mut salsa::DatabaseImpl,
            owner: &ResolvedPackage,
            written: &str,
        ) -> Result<Option<(VirtualFile, VirtualDeps)>, String> {
            let Some(module) = self.workspace.resolve_import(owner, written)? else {
                return Ok(None);
            };
            let package = self
                .workspace
                .package_by_name(&module.package)
                .expect("resolved module belongs to the workspace");
            let file = (self.load)(db, module)?;
            if self.active.contains(&file) {
                return Err(format!("Cyclic import of module '{written}'."));
            }
            Ok(Some((file, self.prepare(db, package, file))))
        }
    }

    Project {
        workspace,
        cache,
        active: HashSet::new(),
        prepared: HashMap::new(),
        load: &mut load,
    }
    .prepare(db, owner, file)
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
        if let Item::Use(u) = item
            && u.foreign.is_none()
        {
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
    let mut export = standalone_export(db, file);
    export.strip_spans();
    Arc::new(export)
}

fn standalone_export(db: &dyn salsa::Database, file: VirtualFile) -> ModuleExport {
    let parsed = parse_virtual_file(db, file);
    let path = file.path(db).clone();
    let mod_name = file.module(db).clone();
    let source = SourceFile::new(path, file.text(db).clone());
    let hir = avocet_hir::lower_and_check(&source, &parsed.program);
    ModuleExport::from_hir(mod_name, &hir.program)
}

#[salsa::tracked]
fn export_package_module(
    db: &dyn salsa::Database,
    file: VirtualFile,
    deps: VirtualDeps,
) -> Arc<ModuleExport> {
    let analyzed = analyze_virtual_file(db, file, deps);
    let mut export = ModuleExport::from_hir(file.module(db).clone(), &analyzed.hir_program);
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
    let hir = if let Some(registry) = import_registry(db, deps, false) {
        avocet_hir::lower_with_registry(&source, &parsed.program, &registry)
    } else {
        avocet_hir::lower_and_check(&source, &parsed.program)
    };
    AnalyzedFile {
        parse_diagnostics: parsed.diagnostics,
        hir_diagnostics: hir.diagnostics,
        hir_program: Arc::new(hir.program),
    }
}

/// Keeps dependency spans for navigation while normal checking compares span-free exports.
#[salsa::tracked]
pub fn definition_sites(
    db: &dyn salsa::Database,
    file: VirtualFile,
    deps: VirtualDeps,
) -> Arc<Vec<Definition>> {
    let parsed = parse_virtual_file(db, file);
    let source = SourceFile::new(file.path(db).clone(), file.text(db).clone());
    let registry = import_registry(db, deps, true);
    Arc::new(avocet_hir::resolve_definitions(
        &source,
        &parsed.program,
        registry.as_ref(),
    ))
}

fn import_registry(
    db: &dyn salsa::Database,
    deps: VirtualDeps,
    keep_spans: bool,
) -> Option<ModuleRegistry> {
    let imports = deps.imports(db);
    let errors = deps.errors(db);
    if imports.is_empty() && errors.is_empty() {
        return None;
    }

    let mut registry = ModuleRegistry::new();
    for (written, reason) in errors {
        registry.reject_import(written.clone(), reason.clone());
    }
    for dep in imports {
        let mut export = match (dep.deps, keep_spans) {
            (Some(deps), true) => ModuleExport::from_hir(
                dep.file.module(db).clone(),
                &analyze_virtual_file(db, dep.file, deps).hir_program,
            ),
            (None, true) => standalone_export(db, dep.file),
            (Some(deps), false) => (*export_package_module(db, dep.file, deps)).clone(),
            (None, false) => (*export_virtual_file(db, dep.file)).clone(),
        };
        if keep_spans {
            export.retain_definition_spans();
        }
        registry.bind_import(dep.written.clone(), export.module_path.clone());
        registry.register(export);
    }
    Some(registry)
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
