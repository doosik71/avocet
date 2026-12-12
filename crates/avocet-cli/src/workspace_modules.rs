use std::collections::HashMap;
use std::process::ExitCode;

use avocet_diag::{Diagnostic, SourceFile};
use avocet_hir::{HirResult, ModuleExport, ModuleRegistry};
use avocet_parser::{Item, Program};
use avocet_pkg::{ResolvedModule, ResolvedPackage, ResolvedWorkspace};

pub(crate) struct WorkspaceModule<'a> {
    pub package: &'a ResolvedPackage,
    pub module: ResolvedModule,
    pub source: SourceFile,
    pub program: Program,
    pub imports: Vec<(String, Result<String, String>)>,
    pub diagnostics: Vec<Diagnostic>,
}

impl WorkspaceModule<'_> {
    pub fn lower(&self, exports: &mut HashMap<String, ModuleExport>) -> HirResult {
        let mut registry = ModuleRegistry::new();
        for (written, resolved) in &self.imports {
            match resolved {
                Ok(name) => {
                    registry.bind_import(written.clone(), name.clone());
                    if let Some(export) = exports.get(name) {
                        registry.register(export.clone());
                    }
                }
                Err(reason) => registry.reject_import(written.clone(), reason.clone()),
            }
        }
        let hir = avocet_hir::lower_with_registry(&self.source, &self.program, &registry);
        let name = self.module.name.clone();
        exports.insert(name.clone(), ModuleExport::from_hir(name, &hir.program));
        hir
    }
}

enum Visit {
    Visiting,
    Done,
}

/// Loads entry files, explicitly exported modules, and all their imports in dependency order.
pub(crate) fn load(workspace: &ResolvedWorkspace) -> Result<Vec<WorkspaceModule<'_>>, ExitCode> {
    let mut visited = HashMap::new();
    let mut modules = Vec::new();
    for package in &workspace.packages {
        visit(
            workspace,
            package,
            package.entry_module(),
            &mut visited,
            &mut modules,
        )?;
        for export in &package.exports {
            let Some(module) = package.submodule(export) else {
                eprintln!(
                    "error: package '{}' exports module '{export}', but its source file was not found",
                    package.name
                );
                return Err(ExitCode::from(2));
            };
            visit(workspace, package, module, &mut visited, &mut modules)?;
        }
    }
    Ok(modules)
}

fn visit<'a>(
    workspace: &'a ResolvedWorkspace,
    package: &'a ResolvedPackage,
    module: ResolvedModule,
    visited: &mut HashMap<String, Visit>,
    modules: &mut Vec<WorkspaceModule<'a>>,
) -> Result<(), ExitCode> {
    if visited.contains_key(&module.name) {
        return Ok(());
    }
    visited.insert(module.name.clone(), Visit::Visiting);
    let source = super::load_source(&module.path)?;
    let parsed = avocet_parser::parse(&source);
    let mut imports = Vec::new();
    for item in &parsed.program.items {
        let Item::Use(decl) = item else { continue };
        if decl.foreign.is_some() {
            continue;
        }
        let path = decl
            .path
            .segments
            .iter()
            .map(|segment| segment.name.as_str())
            .collect::<Vec<_>>()
            .join(".");
        if package.manifest_path.as_os_str().is_empty() {
            // Standalone sibling builds already supply their modules in dependency order.
            imports.push((path.clone(), Ok(path)));
            continue;
        }
        match workspace.resolve_import(package, &path) {
            Ok(Some(dependency)) => {
                if matches!(visited.get(&dependency.name), Some(Visit::Visiting)) {
                    let reason = format!("Cyclic import of module '{path}'.");
                    imports.push((path, Err(reason)));
                    continue;
                }
                let dep_package = workspace
                    .package_by_name(&dependency.package)
                    .expect("resolved module belongs to the workspace");
                imports.push((path, Ok(dependency.name.clone())));
                visit(workspace, dep_package, dependency, visited, modules)?;
            }
            Ok(None) => {}
            Err(reason) => imports.push((path, Err(reason))),
        }
    }
    visited.insert(module.name.clone(), Visit::Done);
    modules.push(WorkspaceModule {
        package,
        module,
        source,
        program: parsed.program,
        imports,
        diagnostics: parsed.diagnostics,
    });
    Ok(())
}
