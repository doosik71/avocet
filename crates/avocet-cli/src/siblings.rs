//! Sibling modules of a single-file build (LANG-5).
//!
//! `use a.b` in a file built on its own names the file `a/b.avo` under that file's directory
//! (the project root), and `use util` names `util.avo` next to it. Module paths are taken
//! from the root for every file, so a sibling's own `use` resolves the same way. The files
//! found form a workspace of single-module packages, compiled like a package workspace. A
//! `use` that names no such file is left to the type checker, which reports `E4002`.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use avocet_diag::SourceFile;

use crate::pkg::{PackageSource, ResolvedPackage, ResolvedWorkspace};

/// The module a `use` path names, unless it is a standard library or foreign import.
fn module_path(decl: &avocet_parser::ast::UseDecl) -> Option<String> {
    if decl.foreign.is_some() {
        return None;
    }
    let segments: Vec<&str> = decl.path.segments.iter().map(|s| s.name.as_str()).collect();
    if segments.first().is_none_or(|s| *s == "std") {
        return None;
    }
    Some(segments.join("."))
}

/// The file `module` names under `root`, if it exists.
pub fn module_file(root: &Path, module: &str) -> Option<PathBuf> {
    let mut path = root.to_path_buf();
    for segment in module.split('.') {
        path.push(segment);
    }
    path.set_extension("avo");
    path.is_file().then_some(path)
}

struct Module {
    name: String,
    file: PathBuf,
    has_main: bool,
    dependencies: Vec<String>,
}

/// The workspace formed by `entry` and the sibling modules it reaches through `use`, or
/// `None` when it uses none (a plain single-file build).
pub fn sibling_workspace(entry: &Path) -> Result<Option<ResolvedWorkspace>, String> {
    let root = entry
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let entry_name = entry
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("main")
        .to_string();

    // Depth-first, dependencies before dependents; a cycle is reported by the type checker.
    let mut ordered: Vec<Module> = Vec::new();
    let mut visiting = HashSet::new();
    let mut done = HashSet::new();
    visit(
        &root,
        entry_name.clone(),
        entry.to_path_buf(),
        &mut visiting,
        &mut done,
        &mut ordered,
    )?;
    if ordered.len() == 1 {
        return Ok(None);
    }

    let packages = ordered
        .into_iter()
        .map(|m| {
            let is_entry = m.name == entry_name;
            let rel = m
                .file
                .strip_prefix(&root)
                .unwrap_or(&m.file)
                .to_string_lossy()
                .replace('\\', "/");
            ResolvedPackage {
                name: m.name.clone(),
                module_name: m.name,
                version: "0.0.0".to_string(),
                entry_file: m.file,
                manifest_path: PathBuf::new(),
                exports: Vec::new(),
                has_main_entry: m.has_main,
                source: PackageSource::Path(rel),
                checksum: String::new(),
                dependencies: m.dependencies,
                is_workspace_member: is_entry,
            }
        })
        .collect();
    Ok(Some(ResolvedWorkspace {
        root_dir: root,
        manifest_path: entry.to_path_buf(),
        workspace_members: vec![entry_name.clone()],
        default_member: Some(entry_name),
        packages,
    }))
}

fn visit(
    root: &Path,
    name: String,
    file: PathBuf,
    visiting: &mut HashSet<String>,
    done: &mut HashSet<String>,
    ordered: &mut Vec<Module>,
) -> Result<(), String> {
    if done.contains(&name) || !visiting.insert(name.clone()) {
        return Ok(());
    }
    let text = fs::read_to_string(&file)
        .map_err(|e| format!("failed to read '{}': {e}", file.display()))?;
    let source = SourceFile::new(file.to_string_lossy().replace('\\', "/"), text);
    let parsed = avocet_parser::parse(&source);
    let mut dependencies = Vec::new();
    let mut has_main = false;
    for item in &parsed.program.items {
        match item {
            avocet_parser::ast::Item::Use(decl) => {
                if let Some(module) = module_path(decl)
                    && let Some(dep_file) = module_file(root, &module)
                    && !dependencies.contains(&module)
                {
                    dependencies.push(module.clone());
                    visit(root, module, dep_file, visiting, done, ordered)?;
                }
            }
            avocet_parser::ast::Item::Fn(f) if f.name.name == "main" => has_main = true,
            _ => {}
        }
    }
    visiting.remove(&name);
    done.insert(name.clone());
    ordered.push(Module {
        name,
        file,
        has_main,
        dependencies,
    });
    Ok(())
}
