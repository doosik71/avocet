//! Avocet Package Manager (`avocet pkg`) manifest, lockfile, SHA-256 content hashing,
//! and local (`path`) / Git (`git`) dependency resolution (Week 30). Shared by the CLI and
//! the language server, which resolves offline ([`resolve_workspace_offline`]).
//!
//! Zero external TOML/crypto crate dependencies so the entire compiler workspace stays 100%
//! offline-buildable while producing deterministic `Avocet.toml` and `Avocet.lock` files.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const MANIFEST_FILE: &str = "Avocet.toml";
pub const LOCKFILE_NAME: &str = "Avocet.lock";
pub const LOCKFILE_VERSION: u32 = 1;

/// Parsed `Avocet.toml` manifest supporting single packages, workspaces, and hybrid roots.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Manifest {
    pub package: Option<PackageMeta>,
    pub workspace: Option<WorkspaceMeta>,
    pub dependencies: BTreeMap<String, DependencySpec>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageMeta {
    pub name: String,
    pub version: String,
    pub edition: String,
    pub entry: Option<String>,
    pub exports: Vec<String>,
}

impl Default for PackageMeta {
    fn default() -> Self {
        Self {
            name: String::new(),
            version: "0.1.0".to_string(),
            edition: "2026".to_string(),
            entry: None,
            exports: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkspaceMeta {
    pub members: Vec<String>,
    pub default_member: Option<String>,
}

/// Dependency declaration inside `[dependencies]`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DependencySpec {
    pub version: Option<String>,
    pub path: Option<String>,
    pub git: Option<String>,
    pub branch: Option<String>,
    pub tag: Option<String>,
    pub rev: Option<String>,
}

impl DependencySpec {
    pub fn git_ref(&self) -> Option<&str> {
        self.rev
            .as_deref()
            .or(self.tag.as_deref())
            .or(self.branch.as_deref())
    }

    pub fn format_toml_inline(&self) -> String {
        if self.path.is_none()
            && self.git.is_none()
            && self.branch.is_none()
            && self.tag.is_none()
            && self.rev.is_none()
            && let Some(ver) = &self.version
        {
            return format!("\"{}\"", escape_toml_str(ver));
        }

        let mut parts = Vec::new();
        if let Some(p) = &self.path {
            parts.push(format!("path = \"{}\"", escape_toml_str(p)));
        }
        if let Some(g) = &self.git {
            parts.push(format!("git = \"{}\"", escape_toml_str(g)));
        }
        if let Some(b) = &self.branch {
            parts.push(format!("branch = \"{}\"", escape_toml_str(b)));
        }
        if let Some(t) = &self.tag {
            parts.push(format!("tag = \"{}\"", escape_toml_str(t)));
        }
        if let Some(r) = &self.rev {
            parts.push(format!("rev = \"{}\"", escape_toml_str(r)));
        }
        if let Some(v) = &self.version {
            parts.push(format!("version = \"{}\"", escape_toml_str(v)));
        }
        format!("{{ {} }}", parts.join(", "))
    }
}

/// Origin of a resolved package recorded in `Avocet.lock`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PackageSource {
    /// Local filesystem path (stored relative to workspace root when inside it, `/` normalized).
    Path(String),
    /// Git repository checkout with exact resolved commit SHA.
    Git {
        url: String,
        reference: Option<String>,
        rev: String,
    },
}

impl PackageSource {
    pub fn lock_source_string(&self) -> String {
        match self {
            PackageSource::Path(rel) => format!("path:{rel}"),
            PackageSource::Git { url, reference, .. } => match reference {
                Some(r) => format!("git:{url}#{r}"),
                None => format!("git:{url}"),
            },
        }
    }

    pub fn short_label(&self) -> String {
        match self {
            PackageSource::Path(rel) => format!("path:{rel}"),
            PackageSource::Git { url, rev, .. } => {
                let short = &rev[..rev.len().min(8)];
                format!("git:{url}@{short}")
            }
        }
    }
}

/// Fully resolved package ready for multi-module parsing, HIR/MIR lowering, and codegen.
#[derive(Clone, Debug)]
pub struct ResolvedPackage {
    pub name: String,
    pub module_name: String,
    pub version: String,
    pub entry_file: PathBuf,
    pub manifest_path: PathBuf,
    pub exports: Vec<String>,
    pub has_main_entry: bool,
    pub source: PackageSource,
    pub checksum: String,
    pub dependencies: Vec<String>,
    pub is_workspace_member: bool,
}

/// Topologically ordered workspace/project package graph.
#[derive(Clone, Debug)]
pub struct ResolvedWorkspace {
    pub root_dir: PathBuf,
    pub manifest_path: PathBuf,
    pub workspace_members: Vec<String>,
    pub default_member: Option<String>,
    /// Ordered with dependencies BEFORE dependents.
    pub packages: Vec<ResolvedPackage>,
}

impl ResolvedWorkspace {
    pub fn package_by_name(&self, name: &str) -> Option<&ResolvedPackage> {
        self.packages.iter().find(|p| p.name == name)
    }

    /// Resolves an ordinary import within the importing package's scope.
    pub fn resolve_import(
        &self,
        owner: &ResolvedPackage,
        import: &str,
    ) -> Result<Option<ResolvedModule>, String> {
        let (head, tail) = import.split_once('.').unwrap_or((import, ""));
        if head == "std" {
            return Ok(None);
        }
        if let Some(dependency) = owner
            .dependencies
            .iter()
            .find(|name| name.replace('-', "_") == head)
        {
            let package = self.package_by_name(dependency).ok_or_else(|| {
                format!("Dependency '{dependency}' is unavailable for import '{import}'.")
            })?;
            if tail.is_empty() {
                return Ok(Some(package.entry_module()));
            }
            let module = package.submodule(tail).ok_or_else(|| {
                format!("Module '{import}' does not exist in package '{dependency}'.")
            })?;
            if !package.exports.iter().any(|export| export == tail) {
                return Err(format!(
                    "Module '{import}' is private. Add '{tail}' to '[package].exports' in package '{dependency}' to expose it."
                ));
            }
            return Ok(Some(module));
        }
        owner
            .submodule(import)
            .map(Some)
            .ok_or_else(|| format!("Undefined module '{import}' in package '{}'.", owner.name))
    }

    /// Selects the executable entry package (`--package`, `default-member`, or sole `fn main()`).
    pub fn select_entry_package(&self, explicit: Option<&str>) -> Result<&ResolvedPackage, String> {
        if let Some(pkg_name) = explicit {
            return self.package_by_name(pkg_name).ok_or_else(|| {
                format!(
                    "package '{pkg_name}' not found in workspace '{}'",
                    self.manifest_path.display()
                )
            });
        }

        if let Some(def) = &self.default_member
            && let Some(pkg) = self.package_by_name(def)
        {
            return Ok(pkg);
        }

        let main_members: Vec<&ResolvedPackage> = self
            .packages
            .iter()
            .filter(|p| p.is_workspace_member && p.has_main_entry)
            .collect();
        if main_members.len() == 1 {
            return Ok(main_members[0]);
        }

        let all_members: Vec<&ResolvedPackage> = self
            .packages
            .iter()
            .filter(|p| p.is_workspace_member)
            .collect();
        if all_members.len() == 1 {
            return Ok(all_members[0]);
        }

        if main_members.is_empty() {
            let names: Vec<&str> = all_members.iter().map(|p| p.name.as_str()).collect();
            return Err(format!(
                "no executable workspace member with `fn main()` found (members: {}); pass `--package <name>`",
                names.join(", ")
            ));
        }

        let names: Vec<&str> = main_members.iter().map(|p| p.name.as_str()).collect();
        Err(format!(
            "multiple executable workspace members found ({}); pass `--package <name>` or set `default-member` in `[workspace]`",
            names.join(", ")
        ))
    }

    /// Builds a deterministic `Avocet.lock` model from this resolved graph.
    pub fn to_lockfile(&self) -> Lockfile {
        let mut pkgs: Vec<LockedPackage> = self
            .packages
            .iter()
            .map(|p| LockedPackage {
                name: p.name.clone(),
                version: p.version.clone(),
                source: p.source.lock_source_string(),
                rev: match &p.source {
                    PackageSource::Git { rev, .. } => Some(rev.clone()),
                    PackageSource::Path(_) => None,
                },
                checksum: p.checksum.clone(),
                dependencies: p.dependencies.clone(),
            })
            .collect();
        pkgs.sort_by(|a, b| a.name.cmp(&b.name));
        Lockfile {
            lockfile_version: LOCKFILE_VERSION,
            packages: pkgs,
        }
    }

    /// Writes `Avocet.lock` next to the root `Avocet.toml` and returns its path.
    pub fn write_lockfile(&self) -> Result<PathBuf, String> {
        let lock_path = self.root_dir.join(LOCKFILE_NAME);
        let serialized = self.to_lockfile().to_toml_string();
        fs::write(&lock_path, serialized)
            .map_err(|e| format!("failed to write '{}': {e}", lock_path.display()))?;
        Ok(lock_path)
    }

    /// Formats a human-readable ASCII dependency tree for `avocet pkg tree`.
    pub fn format_tree(&self) -> String {
        let by_name: HashMap<&str, &ResolvedPackage> =
            self.packages.iter().map(|p| (p.name.as_str(), p)).collect();
        let mut out = String::new();
        for (idx, member) in self.workspace_members.iter().enumerate() {
            if idx > 0 {
                out.push('\n');
            }
            if let Some(pkg) = by_name.get(member.as_str()) {
                let _ = writeln!(
                    out,
                    "{} v{} ({})",
                    pkg.name,
                    pkg.version,
                    pkg.source.short_label()
                );
                let mut visited = BTreeSet::new();
                visited.insert(pkg.name.as_str());
                format_tree_children(pkg, &by_name, "", &mut visited, &mut out);
            }
        }
        out
    }
}

#[derive(Clone, Debug)]
pub struct ResolvedModule {
    pub package: String,
    pub name: String,
    pub path: PathBuf,
}

impl ResolvedPackage {
    pub fn entry_module(&self) -> ResolvedModule {
        ResolvedModule {
            package: self.name.clone(),
            name: self.module_name.clone(),
            path: self.entry_file.clone(),
        }
    }

    pub fn submodule(&self, module: &str) -> Option<ResolvedModule> {
        if !valid_module_path(module) {
            return None;
        }
        let root = self.entry_file.parent()?;
        let relative: PathBuf = module.split('.').collect();
        let path = root.join(relative).with_extension("avo");
        if path == self.entry_file {
            return Some(self.entry_module());
        }
        path.is_file().then(|| ResolvedModule {
            package: self.name.clone(),
            name: format!("{}.{module}", self.module_name),
            path,
        })
    }

    pub fn module_name_for_file(&self, file: &Path) -> Option<String> {
        if file == self.entry_file {
            return Some(self.module_name.clone());
        }
        let relative = file.strip_prefix(self.entry_file.parent()?).ok()?;
        let without_ext = relative.with_extension("");
        let path = without_ext.to_str()?.replace(['/', '\\'], ".");
        valid_module_path(&path).then(|| format!("{}.{path}", self.module_name))
    }
}

fn valid_module_path(path: &str) -> bool {
    path.split('.').all(|segment| {
        let mut chars = segment.chars();
        chars.next().is_some_and(|c| c == '_' || c.is_alphabetic())
            && chars.all(|c| c == '_' || c.is_alphanumeric())
    })
}

fn format_tree_children<'a>(
    pkg: &'a ResolvedPackage,
    by_name: &HashMap<&'a str, &'a ResolvedPackage>,
    prefix: &str,
    visited: &mut BTreeSet<&'a str>,
    out: &mut String,
) {
    let total = pkg.dependencies.len();
    for (i, dep_name) in pkg.dependencies.iter().enumerate() {
        let is_last = i + 1 == total;
        let branch = if is_last { "└── " } else { "├── " };
        let next_prefix = format!("{prefix}{}", if is_last { "    " } else { "│   " });
        if let Some(dep) = by_name.get(dep_name.as_str()) {
            let already = !visited.insert(dep.name.as_str());
            let dup = if already { " (*)" } else { "" };
            let _ = writeln!(
                out,
                "{prefix}{branch}{} v{} ({}){dup}",
                dep.name,
                dep.version,
                dep.source.short_label()
            );
            if !already {
                format_tree_children(dep, by_name, &next_prefix, visited, out);
            }
        }
    }
}

/// Deterministic `Avocet.lock` lockfile representation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lockfile {
    pub lockfile_version: u32,
    pub packages: Vec<LockedPackage>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockedPackage {
    pub name: String,
    pub version: String,
    pub source: String,
    pub rev: Option<String>,
    pub checksum: String,
    pub dependencies: Vec<String>,
}

impl Lockfile {
    pub fn to_toml_string(&self) -> String {
        let mut out = String::new();
        out.push_str("# This file is automatically generated by `avocet pkg`.\n");
        out.push_str("# It is intended to be checked into version control.\n\n");
        let _ = writeln!(out, "lockfile_version = {}", self.lockfile_version);

        for pkg in &self.packages {
            out.push_str("\n[[package]]\n");
            let _ = writeln!(out, "name = \"{}\"", escape_toml_str(&pkg.name));
            let _ = writeln!(out, "version = \"{}\"", escape_toml_str(&pkg.version));
            let _ = writeln!(out, "source = \"{}\"", escape_toml_str(&pkg.source));
            if let Some(rev) = &pkg.rev {
                let _ = writeln!(out, "rev = \"{}\"", escape_toml_str(rev));
            }
            let _ = writeln!(out, "checksum = \"{}\"", escape_toml_str(&pkg.checksum));
            let deps: Vec<String> = pkg
                .dependencies
                .iter()
                .map(|d| format!("\"{}\"", escape_toml_str(d)))
                .collect();
            let _ = writeln!(out, "dependencies = [{}]", deps.join(", "));
        }
        out
    }

    pub fn parse(input: &str) -> Result<Self, String> {
        let mut lockfile_version = LOCKFILE_VERSION;
        let mut packages: Vec<LockedPackage> = Vec::new();
        let mut current: Option<LockedPackage> = None;

        for (line_no, raw) in logical_toml_lines(input).into_iter().enumerate() {
            let line = raw.trim();
            if line.is_empty() {
                continue;
            }
            if line == "[[package]]" {
                if let Some(pkg) = current.take() {
                    packages.push(pkg);
                }
                current = Some(LockedPackage {
                    name: String::new(),
                    version: String::new(),
                    source: String::new(),
                    rev: None,
                    checksum: String::new(),
                    dependencies: Vec::new(),
                });
                continue;
            }
            let (key, val_raw) = split_key_value(line).ok_or_else(|| {
                format!("Avocet.lock line {}: expected `key = value`", line_no + 1)
            })?;
            if let Some(pkg) = &mut current {
                match key {
                    "name" => pkg.name = parse_toml_string(val_raw)?,
                    "version" => pkg.version = parse_toml_string(val_raw)?,
                    "source" => pkg.source = parse_toml_string(val_raw)?,
                    "rev" => pkg.rev = Some(parse_toml_string(val_raw)?),
                    "checksum" => pkg.checksum = parse_toml_string(val_raw)?,
                    "dependencies" => pkg.dependencies = parse_toml_string_array(val_raw)?,
                    other => {
                        return Err(format!(
                            "Avocet.lock line {}: unknown package field '{other}'",
                            line_no + 1
                        ));
                    }
                }
            } else if key == "lockfile_version" {
                lockfile_version = val_raw.trim().parse::<u32>().map_err(|_| {
                    format!(
                        "Avocet.lock line {}: invalid lockfile_version '{val_raw}'",
                        line_no + 1
                    )
                })?;
            }
        }

        if let Some(pkg) = current {
            packages.push(pkg);
        }

        Ok(Self {
            lockfile_version,
            packages,
        })
    }
}

impl Manifest {
    pub fn load(path: &Path) -> Result<Self, String> {
        let content = fs::read_to_string(path)
            .map_err(|e| format!("failed to read manifest '{}': {e}", path.display()))?;
        Self::parse(&content).map_err(|e| format!("invalid manifest '{}': {e}", path.display()))
    }

    pub fn parse(input: &str) -> Result<Self, String> {
        #[derive(Clone, Debug)]
        enum Section {
            Root,
            Package,
            Workspace,
            Dependencies,
            DependencySubtable(String),
        }

        let mut manifest = Manifest::default();
        let mut section = Section::Root;

        for (idx, raw) in logical_toml_lines(input).into_iter().enumerate() {
            let line = raw.trim();
            if line.is_empty() {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                let header = line[1..line.len() - 1].trim();
                section = match header {
                    "package" => {
                        manifest.package.get_or_insert_with(PackageMeta::default);
                        Section::Package
                    }
                    "workspace" => {
                        manifest
                            .workspace
                            .get_or_insert_with(WorkspaceMeta::default);
                        Section::Workspace
                    }
                    "dependencies" => Section::Dependencies,
                    h if h.starts_with("dependencies.") => {
                        let dep_name = h.trim_start_matches("dependencies.").trim().to_string();
                        if dep_name.is_empty() {
                            return Err(format!("line {}: empty dependency table name", idx + 1));
                        }
                        manifest.dependencies.entry(dep_name.clone()).or_default();
                        Section::DependencySubtable(dep_name)
                    }
                    other => {
                        return Err(format!("line {}: unsupported section '[{other}]'", idx + 1));
                    }
                };
                continue;
            }

            let (key, val_raw) = split_key_value(line)
                .ok_or_else(|| format!("line {}: expected `key = value`", idx + 1))?;

            match &section {
                Section::Root => {
                    return Err(format!(
                        "line {}: unexpected top-level key '{key}' outside a section",
                        idx + 1
                    ));
                }
                Section::Package => {
                    let pkg = manifest.package.get_or_insert_with(PackageMeta::default);
                    match key {
                        "name" => pkg.name = parse_toml_string(val_raw)?,
                        "version" => pkg.version = parse_toml_string(val_raw)?,
                        "edition" => pkg.edition = parse_toml_string(val_raw)?,
                        "entry" => pkg.entry = Some(parse_toml_string(val_raw)?),
                        "exports" => pkg.exports = parse_toml_string_array(val_raw)?,
                        other => {
                            return Err(format!(
                                "line {}: unknown [package] key '{other}'",
                                idx + 1
                            ));
                        }
                    }
                }
                Section::Workspace => {
                    let ws = manifest
                        .workspace
                        .get_or_insert_with(WorkspaceMeta::default);
                    match key {
                        "members" => ws.members = parse_toml_string_array(val_raw)?,
                        "default-member" | "default_member" => {
                            ws.default_member = Some(parse_toml_string(val_raw)?);
                        }
                        other => {
                            return Err(format!(
                                "line {}: unknown [workspace] key '{other}'",
                                idx + 1
                            ));
                        }
                    }
                }
                Section::Dependencies => {
                    let spec = parse_dep_value(val_raw)?;
                    manifest.dependencies.insert(key.to_string(), spec);
                }
                Section::DependencySubtable(dep_name) => {
                    let spec = manifest.dependencies.entry(dep_name.clone()).or_default();
                    apply_dep_field(spec, key, val_raw)?;
                }
            }
        }

        if let Some(pkg) = &manifest.package
            && pkg.name.is_empty()
        {
            return Err("[package] section is missing required field `name`".to_string());
        }
        if let Some(pkg) = &manifest.package {
            for module in &pkg.exports {
                if !valid_module_path(module) {
                    return Err(format!(
                        "invalid module path '{module}' in '[package].exports'"
                    ));
                }
            }
        }
        if manifest.package.is_none() && manifest.workspace.is_none() {
            return Err("manifest must define `[package]` and/or `[workspace]`".to_string());
        }
        Ok(manifest)
    }

    pub fn to_toml_string(&self) -> String {
        let mut out = String::new();
        if let Some(pkg) = &self.package {
            out.push_str("[package]\n");
            let _ = writeln!(out, "name = \"{}\"", escape_toml_str(&pkg.name));
            let _ = writeln!(out, "version = \"{}\"", escape_toml_str(&pkg.version));
            let _ = writeln!(out, "edition = \"{}\"", escape_toml_str(&pkg.edition));
            if let Some(entry) = &pkg.entry {
                let _ = writeln!(out, "entry = \"{}\"", escape_toml_str(entry));
            }
            if !pkg.exports.is_empty() {
                let exports: Vec<_> = pkg
                    .exports
                    .iter()
                    .map(|module| format!("\"{}\"", escape_toml_str(module)))
                    .collect();
                let _ = writeln!(out, "exports = [{}]", exports.join(", "));
            }
        }
        if let Some(ws) = &self.workspace {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str("[workspace]\n");
            let members: Vec<String> = ws
                .members
                .iter()
                .map(|m| format!("\"{}\"", escape_toml_str(m)))
                .collect();
            let _ = writeln!(out, "members = [{}]", members.join(", "));
            if let Some(def) = &ws.default_member {
                let _ = writeln!(out, "default-member = \"{}\"", escape_toml_str(def));
            }
        }
        if !self.dependencies.is_empty() || self.package.is_some() {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str("[dependencies]\n");
            for (name, spec) in &self.dependencies {
                let _ = writeln!(out, "{name} = {}", spec.format_toml_inline());
            }
        }
        out
    }
}

/// Walks up from `start` (file or directory) to find the nearest `Avocet.toml`.
pub fn discover_manifest(start: &Path) -> Result<PathBuf, String> {
    let candidate = if start.is_file() {
        if start.file_name().and_then(|s| s.to_str()) == Some(MANIFEST_FILE) {
            return Ok(start.to_path_buf());
        }
        start.parent().unwrap_or(start)
    } else {
        start
    };

    let abs = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("failed to read current directory: {e}"))?
            .join(candidate)
    };

    for dir in abs.ancestors() {
        let m = dir.join(MANIFEST_FILE);
        if m.is_file() {
            return Ok(m);
        }
    }

    Err(format!(
        "could not find `{MANIFEST_FILE}` in '{}' or any parent directory",
        start.display()
    ))
}

/// Initializes a new Avocet package directory with `Avocet.toml` and `src/main.avo` (or `src/lib.avo`).
pub fn init_package(dir: &Path, name: Option<&str>, is_lib: bool) -> Result<PathBuf, String> {
    fs::create_dir_all(dir)
        .map_err(|e| format!("failed to create directory '{}': {e}", dir.display()))?;
    let manifest_path = dir.join(MANIFEST_FILE);
    if manifest_path.exists() {
        return Err(format!(
            "`{MANIFEST_FILE}` already exists at '{}'",
            manifest_path.display()
        ));
    }

    let inferred_name = dir
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("avocet_pkg");
    let pkg_name = name.unwrap_or(inferred_name).replace(' ', "_");

    let manifest = Manifest {
        package: Some(PackageMeta {
            name: pkg_name.clone(),
            version: "0.1.0".to_string(),
            edition: "2026".to_string(),
            entry: None,
            exports: Vec::new(),
        }),
        workspace: None,
        dependencies: BTreeMap::new(),
    };
    fs::write(&manifest_path, manifest.to_toml_string())
        .map_err(|e| format!("failed to write '{}': {e}", manifest_path.display()))?;

    let src_dir = dir.join("src");
    fs::create_dir_all(&src_dir)
        .map_err(|e| format!("failed to create '{}': {e}", src_dir.display()))?;
    let entry_path = if is_lib {
        src_dir.join("lib.avo")
    } else {
        src_dir.join("main.avo")
    };
    if !entry_path.exists() {
        let starter = if is_lib {
            format!(
                "pub fn add(a: i64, b: i64) -> i64 {{\n    return a + b\n}}\n\ntest \"{pkg_name} add\" {{\n    assert add(2, 3) == 5\n}}\n"
            )
        } else {
            format!(
                "pub fn answer() -> i64 {{\n    return 42\n}}\n\npub fn main() {{\n    print(answer())\n}}\n\ntest \"{pkg_name} answer\" {{\n    assert answer() == 42\n}}\n"
            )
        };
        fs::write(&entry_path, starter)
            .map_err(|e| format!("failed to write '{}': {e}", entry_path.display()))?;
    }

    Ok(manifest_path)
}

/// Publishes a package snapshot and a deterministic version record to a local directory
/// registry. The registry layout is `packages/<name>/<version>/` plus
/// `index/<name>/<version>.toml`.
pub fn publish_local_package(
    manifest_path: &Path,
    registry_root: &Path,
) -> Result<(String, String, String), String> {
    let manifest_path = discover_manifest(manifest_path)?;
    let manifest = Manifest::load(&manifest_path)?;
    let package = manifest
        .package
        .as_ref()
        .ok_or_else(|| "cannot publish a virtual workspace; pass a package manifest".to_string())?;
    validate_registry_component("package name", &package.name)?;
    validate_registry_component("package version", &package.version)?;

    let package_root = manifest_path.parent().ok_or_else(|| {
        format!(
            "manifest '{}' has no parent directory",
            manifest_path.display()
        )
    })?;
    let published_dir = registry_root
        .join("packages")
        .join(&package.name)
        .join(&package.version);
    let index_dir = registry_root.join("index").join(&package.name);
    let index_file = index_dir.join(format!("{}.toml", package.version));
    if published_dir.exists() || index_file.exists() {
        return Err(format!(
            "{} {} is already published in registry '{}'",
            package.name,
            package.version,
            registry_root.display()
        ));
    }

    let packages_parent = published_dir
        .parent()
        .expect("version path has package parent");
    let index_temp = index_dir.join(format!(".{}.{}.tmp", package.version, std::process::id()));
    fs::create_dir_all(packages_parent)
        .and_then(|_| fs::create_dir_all(&index_dir))
        .map_err(|e| {
            format!(
                "failed to create local registry '{}': {e}",
                registry_root.display()
            )
        })?;
    let package_temp = published_dir.with_extension(format!("{}.tmp", std::process::id()));
    let result = (|| {
        let package_root = canonicalize_clean(package_root)?;
        let packages_parent = canonicalize_clean(packages_parent)?;
        if let Ok(relative) = packages_parent.strip_prefix(&package_root)
            && !relative
                .components()
                .any(|component| is_package_artifact(component.as_os_str()))
        {
            return Err("registry package directory is inside the package being published".into());
        }
        copy_package_tree(&package_root, &package_temp)?;
        let checksum = compute_package_checksum(&package_temp)?;
        fs::write(
            &index_temp,
            format!(
                "protocol_version = 1\nname = \"{}\"\nversion = \"{}\"\nchecksum = \"{}\"\npackage = \"../../packages/{}/{}\"\n",
                escape_toml_str(&package.name),
                escape_toml_str(&package.version),
                checksum,
                escape_toml_str(&package.name),
                escape_toml_str(&package.version),
            ),
        )
        .map_err(|e| format!("failed to write registry index '{}': {e}", index_temp.display()))?;
        fs::rename(&package_temp, &published_dir).map_err(|e| {
            format!(
                "failed to publish package into '{}': {e}",
                published_dir.display()
            )
        })?;
        if let Err(e) = fs::rename(&index_temp, &index_file) {
            let _ = fs::remove_dir_all(&published_dir);
            return Err(format!(
                "failed to publish registry index '{}': {e}",
                index_file.display()
            ));
        }
        Ok(checksum)
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&package_temp);
        let _ = fs::remove_file(&index_temp);
    }
    let checksum = result?;
    Ok((package.name.clone(), package.version.clone(), checksum))
}

/// Resolves and verifies a package version from the local registry index protocol.
pub fn resolve_local_registry_package(
    registry_root: &Path,
    name: &str,
    version: &str,
) -> Result<PathBuf, String> {
    validate_registry_component("package name", name)?;
    validate_registry_component("package version", version)?;
    let index_path = registry_root
        .join("index")
        .join(name)
        .join(format!("{version}.toml"));
    let index = fs::read_to_string(&index_path).map_err(|e| {
        format!(
            "failed to read registry index '{}': {e}",
            index_path.display()
        )
    })?;
    let mut protocol = None;
    let mut indexed_name = None;
    let mut indexed_version = None;
    let mut expected_checksum = None;
    let mut package_rel = None;
    for line in logical_toml_lines(&index) {
        let Some((key, raw)) = split_key_value(&line) else {
            continue;
        };
        match key {
            "protocol_version" => protocol = raw.parse::<u32>().ok(),
            "name" => indexed_name = Some(parse_toml_string(raw)?),
            "version" => indexed_version = Some(parse_toml_string(raw)?),
            "checksum" => expected_checksum = Some(parse_toml_string(raw)?),
            "package" => package_rel = Some(parse_toml_string(raw)?),
            other => {
                return Err(format!(
                    "unknown registry index field '{other}' in '{}'",
                    index_path.display()
                ));
            }
        }
    }
    if protocol != Some(1)
        || indexed_name.as_deref() != Some(name)
        || indexed_version.as_deref() != Some(version)
    {
        return Err(format!(
            "registry index '{}' has an unsupported protocol or mismatched package identity",
            index_path.display()
        ));
    }
    let expected_checksum = expected_checksum
        .ok_or_else(|| format!("registry index '{}' has no checksum", index_path.display()))?;
    let package_rel = package_rel.ok_or_else(|| {
        format!(
            "registry index '{}' has no package path",
            index_path.display()
        )
    })?;
    let registry_root = canonicalize_clean(registry_root)?;
    let package_dir = canonicalize_clean(
        &index_path
            .parent()
            .expect("index path has a parent")
            .join(package_rel),
    )?;
    if !package_dir.starts_with(&registry_root) {
        return Err(format!(
            "registry index '{}' points outside registry root",
            index_path.display()
        ));
    }
    let package_manifest = Manifest::load(&package_dir.join(MANIFEST_FILE))?;
    let package_meta = package_manifest.package.ok_or_else(|| {
        format!(
            "published package '{}' is a virtual workspace",
            package_dir.display()
        )
    })?;
    if package_meta.name != name || package_meta.version != version {
        return Err(format!(
            "published package at '{}' does not match registry index identity",
            package_dir.display()
        ));
    }
    let actual_checksum = compute_package_checksum(&package_dir)?;
    if actual_checksum != expected_checksum {
        return Err(format!(
            "checksum mismatch for {name} {version}: index has {expected_checksum}, package has {actual_checksum}"
        ));
    }
    Ok(package_dir)
}

fn validate_registry_component(label: &str, value: &str) -> Result<(), String> {
    if value.is_empty()
        || value == "."
        || value == ".."
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+'))
    {
        return Err(format!("invalid {label} '{value}' for local registry path"));
    }
    Ok(())
}

fn copy_package_tree(source: &Path, destination: &Path) -> Result<(), String> {
    fs::create_dir_all(destination).map_err(|e| {
        format!(
            "failed to create package snapshot '{}': {e}",
            destination.display()
        )
    })?;
    for entry in fs::read_dir(source)
        .map_err(|e| format!("failed to read package '{}': {e}", source.display()))?
    {
        let entry = entry.map_err(|e| format!("package directory entry error: {e}"))?;
        let name = entry.file_name();
        if is_package_artifact(&name) {
            continue;
        }
        let from = entry.path();
        let to = destination.join(&name);
        let kind = entry
            .file_type()
            .map_err(|e| format!("failed to inspect '{}': {e}", from.display()))?;
        if kind.is_symlink() {
            return Err(format!("cannot publish symlink '{}'", from.display()));
        }
        if kind.is_dir() {
            copy_package_tree(&from, &to)?;
        } else if kind.is_file() {
            fs::copy(&from, &to).map_err(|e| {
                format!(
                    "failed to copy '{}' into package snapshot: {e}",
                    from.display()
                )
            })?;
        }
    }
    Ok(())
}

fn is_package_artifact(name: &std::ffi::OsStr) -> bool {
    name == ".git" || name == ".avocet" || name == "target"
}

/// Adds or updates a dependency entry in `Avocet.toml`, then resolves and refreshes `Avocet.lock`.
pub fn add_dependency(
    manifest_path: &Path,
    dep_name: &str,
    spec: DependencySpec,
) -> Result<ResolvedWorkspace, String> {
    if spec.path.is_none() && spec.git.is_none() {
        return Err(format!(
            "dependency '{dep_name}' must specify either `--path <dir>` or `--git <url>`"
        ));
    }
    let mut manifest = Manifest::load(manifest_path)?;
    if manifest.package.is_none() {
        return Err(format!(
            "'{}' is a virtual workspace manifest; run `avocet pkg add` inside a member package or pass `--manifest-path <member>/Avocet.toml`",
            manifest_path.display()
        ));
    }
    manifest.dependencies.insert(dep_name.to_string(), spec);
    fs::write(manifest_path, manifest.to_toml_string())
        .map_err(|e| format!("failed to update '{}': {e}", manifest_path.display()))?;

    let resolved = resolve_workspace(manifest_path)?;
    resolved.write_lockfile()?;
    Ok(resolved)
}

/// Resolves a single-package or multi-package workspace manifest into a topologically sorted
/// package graph with verified local/Git sources and SHA-256 content checksums.
pub fn resolve_workspace(manifest_path: &Path) -> Result<ResolvedWorkspace, String> {
    resolve_workspace_with(manifest_path, Resolve::Fetch)
}

/// Resolves the package graph without side effects, for an editor. A Git dependency is
/// taken from its existing checkout under `.avocet/deps` and left out when there is none (its
/// `use` then reports an undefined module until a build fetches it). No checksum is
/// computed, and nothing is cloned, fetched or written.
pub fn resolve_workspace_offline(manifest_path: &Path) -> Result<ResolvedWorkspace, String> {
    resolve_workspace_with(manifest_path, Resolve::Offline)
}

/// Whether resolution may fetch Git dependencies and hash package contents.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Resolve {
    Fetch,
    Offline,
}

fn resolve_workspace_with(
    manifest_path: &Path,
    mode: Resolve,
) -> Result<ResolvedWorkspace, String> {
    let canonical_manifest = canonicalize_clean(manifest_path)?;
    let root_dir = canonical_manifest
        .parent()
        .ok_or_else(|| format!("invalid manifest path '{}'", manifest_path.display()))?
        .to_path_buf();

    let root_manifest = Manifest::load(&canonical_manifest)?;

    struct LoadedPkg {
        name: String,
        version: String,
        entry_file: PathBuf,
        manifest_path: PathBuf,
        exports: Vec<String>,
        has_main_entry: bool,
        source: PackageSource,
        checksum: String,
        dep_names: Vec<String>,
        is_workspace_member: bool,
    }

    struct ResolverState {
        workspace_root: PathBuf,
        mode: Resolve,
        loaded: HashMap<String, LoadedPkg>,
        dir_by_name: HashMap<String, PathBuf>,
    }

    impl ResolverState {
        fn load_recursive(
            &mut self,
            pkg_dir: &Path,
            source: PackageSource,
            is_workspace_member: bool,
            expected_name: Option<&str>,
        ) -> Result<String, String> {
            let pkg_dir = canonicalize_clean(pkg_dir)?;
            let manifest_path = pkg_dir.join(MANIFEST_FILE);
            if !manifest_path.is_file() {
                return Err(format!(
                    "expected `{MANIFEST_FILE}` in dependency directory '{}'",
                    pkg_dir.display()
                ));
            }
            let manifest = Manifest::load(&manifest_path)?;
            let meta = manifest.package.ok_or_else(|| {
                format!(
                    "'{}' does not define a `[package]` section",
                    manifest_path.display()
                )
            })?;
            let pkg_name = meta.name.clone();
            if let Some(exp) = expected_name
                && exp != pkg_name
            {
                return Err(format!(
                    "dependency declared as '{exp}' in manifest, but '{}' declares package name '{pkg_name}'",
                    manifest_path.display()
                ));
            }

            if let Some(existing_dir) = self.dir_by_name.get(&pkg_name) {
                if existing_dir != &pkg_dir {
                    return Err(format!(
                        "conflicting package '{pkg_name}': resolved to both '{}' and '{}'",
                        existing_dir.display(),
                        pkg_dir.display()
                    ));
                }
                if is_workspace_member && let Some(existing) = self.loaded.get_mut(&pkg_name) {
                    existing.is_workspace_member = true;
                }
                return Ok(pkg_name);
            }

            let entry_file = resolve_entry_file(&pkg_dir, meta.entry.as_deref())?;
            let entry_src = fs::read_to_string(&entry_file)
                .map_err(|e| format!("failed to read '{}': {e}", entry_file.display()))?;
            let has_main_entry = entry_src.contains("fn main(") || entry_src.contains("fn main (");
            let checksum = match self.mode {
                Resolve::Fetch => compute_package_checksum(&pkg_dir)?,
                Resolve::Offline => String::new(),
            };

            // Reserve entry before recursing so mutual dependencies don't infinitely recurse
            // during loading (cycle detection runs cleanly in topological sort right after).
            self.dir_by_name.insert(pkg_name.clone(), pkg_dir.clone());
            self.loaded.insert(
                pkg_name.clone(),
                LoadedPkg {
                    name: pkg_name.clone(),
                    version: meta.version.clone(),
                    entry_file,
                    manifest_path,
                    exports: meta.exports,
                    has_main_entry,
                    source,
                    checksum,
                    dep_names: Vec::new(),
                    is_workspace_member,
                },
            );

            let mut dep_names = Vec::new();
            for (dep_name, dep_spec) in &manifest.dependencies {
                let Some((dep_dir, dep_source)) = resolve_dependency_source(
                    &self.workspace_root,
                    &pkg_dir,
                    dep_name,
                    dep_spec,
                    self.mode,
                )?
                else {
                    dep_names.push(dep_name.clone());
                    continue;
                };
                let resolved_name =
                    self.load_recursive(&dep_dir, dep_source, false, Some(dep_name))?;
                dep_names.push(resolved_name);
            }
            dep_names.sort();
            dep_names.dedup();
            if let Some(entry) = self.loaded.get_mut(&pkg_name) {
                entry.dep_names = dep_names;
            }
            Ok(pkg_name)
        }
    }

    let mut state = ResolverState {
        workspace_root: root_dir.clone(),
        mode,
        loaded: HashMap::new(),
        dir_by_name: HashMap::new(),
    };

    let mut workspace_members = Vec::new();
    let mut default_member_name: Option<String> = None;

    if let Some(ws) = &root_manifest.workspace {
        for member_rel in &ws.members {
            let member_dir = root_dir.join(member_rel);
            let rel_norm = normalize_rel_path(&root_dir, &member_dir);
            let member_name =
                state.load_recursive(&member_dir, PackageSource::Path(rel_norm), true, None)?;
            if ws.default_member.as_deref() == Some(member_rel.as_str())
                || ws.default_member.as_deref() == Some(member_name.as_str())
            {
                default_member_name = Some(member_name.clone());
            }
            workspace_members.push(member_name);
        }
    }

    if root_manifest.package.is_some() {
        let root_name =
            state.load_recursive(&root_dir, PackageSource::Path(".".to_string()), true, None)?;
        if !workspace_members.contains(&root_name) {
            workspace_members.push(root_name);
        }
    }

    if workspace_members.is_empty() {
        return Err(format!(
            "manifest '{}' defines no packages or workspace members",
            canonical_manifest.display()
        ));
    }

    // Topological sort with cycle detection (dependencies before dependents).
    #[derive(Copy, Clone, PartialEq, Eq)]
    enum Visit {
        Visiting,
        Visited,
    }

    fn dfs_topo(
        name: &str,
        loaded: &HashMap<String, LoadedPkg>,
        marks: &mut HashMap<String, Visit>,
        stack: &mut Vec<String>,
        order: &mut Vec<String>,
    ) -> Result<(), String> {
        match marks.get(name) {
            Some(Visit::Visited) => return Ok(()),
            Some(Visit::Visiting) => {
                let start = stack.iter().position(|s| s == name).unwrap_or(0);
                let mut cycle: Vec<&str> = stack[start..].iter().map(String::as_str).collect();
                cycle.push(name);
                return Err(format!("dependency cycle detected: {}", cycle.join(" -> ")));
            }
            None => {}
        }

        marks.insert(name.to_string(), Visit::Visiting);
        stack.push(name.to_string());
        if let Some(pkg) = loaded.get(name) {
            for dep in &pkg.dep_names {
                dfs_topo(dep, loaded, marks, stack, order)?;
            }
        }
        stack.pop();
        marks.insert(name.to_string(), Visit::Visited);
        order.push(name.to_string());
        Ok(())
    }

    let mut marks = HashMap::new();
    let mut stack = Vec::new();
    let mut topo_order = Vec::new();
    let mut roots_sorted = workspace_members.clone();
    roots_sorted.sort();
    for root in &roots_sorted {
        dfs_topo(root, &state.loaded, &mut marks, &mut stack, &mut topo_order)?;
    }

    let mut packages = Vec::with_capacity(topo_order.len());
    let mut module_names = BTreeSet::new();
    for name in topo_order {
        if let Some(pkg) = state.loaded.remove(&name) {
            let module_name = pkg.name.replace('-', "_");
            if !module_names.insert(module_name.clone()) {
                return Err(format!(
                    "multiple packages resolve to module name '{module_name}'"
                ));
            }
            packages.push(ResolvedPackage {
                module_name,
                name: pkg.name,
                version: pkg.version,
                entry_file: pkg.entry_file,
                manifest_path: pkg.manifest_path,
                exports: pkg.exports,
                has_main_entry: pkg.has_main_entry,
                source: pkg.source,
                checksum: pkg.checksum,
                dependencies: pkg.dep_names,
                is_workspace_member: pkg.is_workspace_member,
            });
        }
    }

    Ok(ResolvedWorkspace {
        root_dir,
        manifest_path: canonical_manifest,
        workspace_members,
        default_member: default_member_name,
        packages,
    })
}

fn resolve_dependency_source(
    workspace_root: &Path,
    declaring_pkg_dir: &Path,
    dep_name: &str,
    spec: &DependencySpec,
    mode: Resolve,
) -> Result<Option<(PathBuf, PackageSource)>, String> {
    if let Some(rel_path) = &spec.path {
        let target = declaring_pkg_dir.join(rel_path);
        if !target.is_dir() {
            return Err(format!(
                "path dependency '{dep_name}' does not exist at '{}'",
                target.display()
            ));
        }
        let canon = canonicalize_clean(&target)?;
        let rel_norm = normalize_rel_path(workspace_root, &canon);
        return Ok(Some((canon, PackageSource::Path(rel_norm))));
    }

    if let Some(git_url) = &spec.git {
        let (checkout_dir, rev) = match mode {
            Resolve::Fetch => checkout_git_dependency(workspace_root, dep_name, git_url, spec)?,
            Resolve::Offline => {
                let checkout = workspace_root.join(".avocet").join("deps").join(dep_name);
                if !checkout.join(MANIFEST_FILE).is_file() {
                    return Ok(None);
                }
                (canonicalize_clean(&checkout)?, String::new())
            }
        };
        let normalized_url = git_url.replace('\\', "/");
        return Ok(Some((
            checkout_dir,
            PackageSource::Git {
                url: normalized_url,
                reference: spec.git_ref().map(ToOwned::to_owned),
                rev,
            },
        )));
    }

    Err(format!(
        "dependency '{dep_name}' requires a `path` or `git` source (central registry not yet enabled in v0.1.0-beta.1)"
    ))
}

fn checkout_git_dependency(
    workspace_root: &Path,
    dep_name: &str,
    git_url: &str,
    spec: &DependencySpec,
) -> Result<(PathBuf, String), String> {
    let cache_root = workspace_root.join(".avocet").join("deps");
    fs::create_dir_all(&cache_root)
        .map_err(|e| format!("failed to create '{}': {e}", cache_root.display()))?;
    let checkout_dir = cache_root.join(dep_name);

    if !checkout_dir.join(".git").exists() {
        if checkout_dir.exists() {
            remove_dir_all_force(&checkout_dir);
        }
        if Path::new(git_url).is_dir() {
            let local_repo = canonicalize_clean(Path::new(git_url))?;
            clone_local_git_repo(&local_repo, &checkout_dir, dep_name)?;
        } else {
            let out = Command::new("git")
                .args(["-c", "advice.detachedHead=false", "clone", "--quiet"])
                .arg(git_url)
                .arg(&checkout_dir)
                .output()
                .map_err(|e| format!("failed to invoke `git` for dependency '{dep_name}': {e}"))?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                return Err(format!(
                    "`git clone` failed for dependency '{dep_name}' ({git_url}):\n{stderr}"
                ));
            }
        }
    } else if Path::new(git_url).is_dir() {
        // Refresh local Git repository metadata cleanly without spawning MSYS shell helpers.
        let local_repo = canonicalize_clean(Path::new(git_url))?;
        remove_dir_all_force(&checkout_dir);
        clone_local_git_repo(&local_repo, &checkout_dir, dep_name)?;
    } else {
        // Best-effort fetch so remote tags and branches stay up to date.
        let _ = Command::new("git")
            .arg("-C")
            .arg(&checkout_dir)
            .args(["fetch", "--all", "--tags", "--quiet"])
            .output();
    }

    if let Some(target_ref) = spec.git_ref() {
        let out = Command::new("git")
            .arg("-C")
            .arg(&checkout_dir)
            .args([
                "-c",
                "advice.detachedHead=false",
                "checkout",
                "--force",
                "--quiet",
                target_ref,
            ])
            .output()
            .map_err(|e| {
                format!("failed to invoke `git checkout` for dependency '{dep_name}': {e}")
            })?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(format!(
                "`git checkout {target_ref}` failed for dependency '{dep_name}':\n{stderr}"
            ));
        }
    }

    let rev_out = Command::new("git")
        .arg("-C")
        .arg(&checkout_dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .map_err(|e| format!("failed to resolve git revision for '{dep_name}': {e}"))?;
    if !rev_out.status.success() {
        let stderr = String::from_utf8_lossy(&rev_out.stderr);
        return Err(format!(
            "`git rev-parse HEAD` failed for dependency '{dep_name}':\n{stderr}"
        ));
    }
    let rev = String::from_utf8_lossy(&rev_out.stdout).trim().to_string();
    Ok((canonicalize_clean(&checkout_dir)?, rev))
}

/// Clones a local Git repository (regular or bare) by copying its `.git` object/ref database
/// and materializing the working tree with native `git checkout`, avoiding MSYS `sh.exe`
/// upload-pack transport issues on restricted Windows environments.
fn clone_local_git_repo(
    local_repo: &Path,
    checkout_dir: &Path,
    dep_name: &str,
) -> Result<(), String> {
    let src_git_dir = if local_repo.join(".git").is_dir() {
        local_repo.join(".git")
    } else if local_repo.join("HEAD").is_file() {
        local_repo.to_path_buf()
    } else {
        return Err(format!(
            "local git dependency '{dep_name}' at '{}' is not a git repository",
            local_repo.display()
        ));
    };

    let dst_git_dir = checkout_dir.join(".git");
    copy_dir_recursive(&src_git_dir, &dst_git_dir)?;

    let _ = Command::new("git")
        .arg("-C")
        .arg(checkout_dir)
        .args(["config", "core.bare", "false"])
        .output();

    let out = Command::new("git")
        .arg("-C")
        .arg(checkout_dir)
        .args(["checkout", "--force", "--quiet", "HEAD"])
        .output()
        .map_err(|e| format!("failed to checkout local git dependency '{dep_name}': {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "`git checkout HEAD` failed for local git dependency '{dep_name}':\n{stderr}"
        ));
    }
    Ok(())
}

fn remove_dir_all_force(dir: &Path) {
    clear_readonly_recursive(dir);
    let _ = fs::remove_dir_all(dir);
}

fn clear_readonly_recursive(path: &Path) {
    if let Ok(meta) = fs::metadata(path) {
        let mut perms = meta.permissions();
        if perms.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            let _ = fs::set_permissions(path, perms);
        }
    }
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            clear_readonly_recursive(&entry.path());
        }
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("failed to create '{}': {e}", dst.display()))?;
    let entries =
        fs::read_dir(src).map_err(|e| format!("failed to read '{}': {e}", src.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("directory entry error: {e}"))?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if src_path.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else {
            fs::copy(&src_path, &dst_path).map_err(|e| {
                format!(
                    "failed to copy '{}' to '{}': {e}",
                    src_path.display(),
                    dst_path.display()
                )
            })?;
            if let Ok(meta) = fs::metadata(&dst_path) {
                let mut perms = meta.permissions();
                if perms.readonly() {
                    #[allow(clippy::permissions_set_readonly_false)]
                    perms.set_readonly(false);
                    let _ = fs::set_permissions(&dst_path, perms);
                }
            }
        }
    }
    Ok(())
}

fn resolve_entry_file(pkg_dir: &Path, explicit: Option<&str>) -> Result<PathBuf, String> {
    if let Some(entry) = explicit {
        let p = pkg_dir.join(entry);
        if p.is_file() {
            return Ok(p);
        }
        return Err(format!(
            "configured entry file '{}' not found in '{}'",
            entry,
            pkg_dir.display()
        ));
    }
    let main_avo = pkg_dir.join("src").join("main.avo");
    if main_avo.is_file() {
        return Ok(main_avo);
    }
    let lib_avo = pkg_dir.join("src").join("lib.avo");
    if lib_avo.is_file() {
        return Ok(lib_avo);
    }
    Err(format!(
        "package at '{}' has neither `src/main.avo` nor `src/lib.avo` (or set `entry = \"...\"` in `[package]`)",
        pkg_dir.display()
    ))
}

fn canonicalize_clean(path: &Path) -> Result<PathBuf, String> {
    let canon = fs::canonicalize(path)
        .map_err(|e| format!("failed to canonicalize '{}': {e}", path.display()))?;
    #[cfg(windows)]
    {
        let s = canon.to_string_lossy();
        if let Some(stripped) = s.strip_prefix(r"\\?\") {
            return Ok(PathBuf::from(stripped));
        }
    }
    Ok(canon)
}

/// `target` relative to `base`, `/`-separated: `lib` below it, `../shared/lib` beside it
/// (TOOL-3), so `Avocet.lock` stays valid wherever the checkout lives. A target with no
/// relative path from `base` (another drive) stays absolute.
fn normalize_rel_path(base: &Path, target: &Path) -> String {
    if let Ok(rel) = target.strip_prefix(base) {
        let s = rel.to_string_lossy().replace('\\', "/");
        return if s.is_empty() { ".".to_string() } else { s };
    }
    let base_parts: Vec<_> = base.components().collect();
    let target_parts: Vec<_> = target.components().collect();
    let common = base_parts
        .iter()
        .zip(&target_parts)
        .take_while(|(a, b)| a == b)
        .count();
    if common == 0 {
        return target.to_string_lossy().replace('\\', "/");
    }
    let mut parts: Vec<String> = vec!["..".to_string(); base_parts.len() - common];
    parts.extend(
        target_parts[common..]
            .iter()
            .map(|c| c.as_os_str().to_string_lossy().into_owned()),
    );
    parts.join("/")
}

/// Computes a deterministic `"sha256:<64-hex>"` content digest over `Avocet.toml` and every
/// `.avo` file inside `pkg_dir` (sorted by normalized relative path, LF-normalized).
pub fn compute_package_checksum(pkg_dir: &Path) -> Result<String, String> {
    let mut files: Vec<PathBuf> = Vec::new();
    let manifest = pkg_dir.join(MANIFEST_FILE);
    if manifest.is_file() {
        files.push(manifest);
    }
    collect_pkg_avo_files(pkg_dir, &mut files)?;
    files.sort_by_key(|a| normalize_rel_path(pkg_dir, a));

    let mut hasher = Sha256::new();
    for file in files {
        let rel = normalize_rel_path(pkg_dir, &file);
        hasher.update(rel.as_bytes());
        hasher.update(&[0u8]);
        let content = fs::read_to_string(&file)
            .map_err(|e| format!("failed to hash '{}': {e}", file.display()))?;
        let normalized = content.replace("\r\n", "\n");
        hasher.update(normalized.as_bytes());
        hasher.update(&[0u8]);
    }
    Ok(format!("sha256:{}", hasher.finalize_hex()))
}

fn collect_pkg_avo_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("failed to read directory '{}': {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("directory entry error: {e}"))?;
        let path = entry.path();
        if path.is_dir() {
            if is_package_artifact(&entry.file_name()) {
                continue;
            }
            collect_pkg_avo_files(&path, out)?;
        } else if path.extension().and_then(|s| s.to_str()) == Some("avo") {
            out.push(path);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Minimal zero-dependency TOML parser helpers
// ---------------------------------------------------------------------------

fn strip_toml_comment(line: &str) -> &str {
    let mut in_str = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
        } else if ch == '"' {
            in_str = true;
        } else if ch == '#' {
            return &line[..idx];
        }
    }
    line
}

/// Joins multi-line `[...]` and `{...}` TOML values into single logical lines.
fn logical_toml_lines(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut acc = String::new();
    let mut bracket_depth: i32 = 0;
    let mut brace_depth: i32 = 0;

    for raw in input.lines() {
        let cleaned = strip_toml_comment(raw).trim();
        if cleaned.is_empty() && bracket_depth == 0 && brace_depth == 0 {
            continue;
        }
        if !acc.is_empty() {
            acc.push(' ');
        }
        acc.push_str(cleaned);

        let mut in_str = false;
        let mut escaped = false;
        for ch in cleaned.chars() {
            if in_str {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    in_str = false;
                }
            } else {
                match ch {
                    '"' => in_str = true,
                    '[' => bracket_depth += 1,
                    ']' => bracket_depth -= 1,
                    '{' => brace_depth += 1,
                    '}' => brace_depth -= 1,
                    _ => {}
                }
            }
        }

        if bracket_depth <= 0 && brace_depth <= 0 {
            bracket_depth = 0;
            brace_depth = 0;
            out.push(std::mem::take(&mut acc));
        }
    }

    if !acc.is_empty() {
        out.push(acc);
    }
    out
}

fn split_key_value(line: &str) -> Option<(&str, &str)> {
    let eq = line.find('=')?;
    let key = line[..eq].trim().trim_matches('"');
    let val = line[eq + 1..].trim();
    if key.is_empty() || val.is_empty() {
        return None;
    }
    Some((key, val))
}

fn parse_toml_string(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if !(s.starts_with('"') && s.ends_with('"') && s.len() >= 2) {
        return Err(format!("expected double-quoted string, got '{s}'"));
    }
    let inner = &s[1..s.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => return Err("unterminated string escape".to_string()),
            }
        } else {
            out.push(ch);
        }
    }
    Ok(out)
}

fn parse_toml_string_array(raw: &str) -> Result<Vec<String>, String> {
    let s = raw.trim();
    if !(s.starts_with('[') && s.ends_with(']')) {
        return Err(format!("expected array '[...]', got '{s}'"));
    }
    let inner = s[1..s.len() - 1].trim();
    if inner.is_empty() {
        return Ok(Vec::new());
    }
    let mut items = Vec::new();
    for part in split_top_level_commas(inner) {
        let p = part.trim();
        if !p.is_empty() {
            items.push(parse_toml_string(p)?);
        }
    }
    Ok(items)
}

fn parse_dep_value(raw: &str) -> Result<DependencySpec, String> {
    let s = raw.trim();
    if s.starts_with('"') {
        return Ok(DependencySpec {
            version: Some(parse_toml_string(s)?),
            ..DependencySpec::default()
        });
    }
    if !(s.starts_with('{') && s.ends_with('}')) {
        return Err(format!(
            "expected version string or inline table '{{ ... }}', got '{s}'"
        ));
    }
    let inner = s[1..s.len() - 1].trim();
    let mut spec = DependencySpec::default();
    if inner.is_empty() {
        return Ok(spec);
    }
    for part in split_top_level_commas(inner) {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        let (k, v) =
            split_key_value(p).ok_or_else(|| format!("invalid inline dependency field '{p}'"))?;
        apply_dep_field(&mut spec, k, v)?;
    }
    Ok(spec)
}

fn apply_dep_field(spec: &mut DependencySpec, key: &str, val_raw: &str) -> Result<(), String> {
    let val = parse_toml_string(val_raw)?;
    match key {
        "version" => spec.version = Some(val),
        "path" => spec.path = Some(val),
        "git" => spec.git = Some(val),
        "branch" => spec.branch = Some(val),
        "tag" => spec.tag = Some(val),
        "rev" => spec.rev = Some(val),
        other => return Err(format!("unknown dependency key '{other}'")),
    }
    Ok(())
}

fn split_top_level_commas(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut in_str = false;
    let mut escaped = false;
    let mut depth = 0i32;

    for (idx, ch) in s.char_indices() {
        if in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
        } else {
            match ch {
                '"' => in_str = true,
                '[' | '{' => depth += 1,
                ']' | '}' => depth -= 1,
                ',' if depth == 0 => {
                    parts.push(&s[start..idx]);
                    start = idx + 1;
                }
                _ => {}
            }
        }
    }
    parts.push(&s[start..]);
    parts
}

fn escape_toml_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Pure-Rust FIPS 180-4 SHA-256 implementation (zero external crates)
// ---------------------------------------------------------------------------

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bits: u64,
}

impl Sha256 {
    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_bits: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bits = self.total_bits.wrapping_add((data.len() as u64) * 8);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }

    fn finalize_hex(mut self) -> String {
        let bit_len = self.total_bits;
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            for b in &mut self.buf[self.buf_len..64] {
                *b = 0;
            }
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        for b in &mut self.buf[self.buf_len..56] {
            *b = 0;
        }
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);

        let mut hex = String::with_capacity(64);
        for word in self.state {
            let _ = write!(hex, "{word:08x}");
        }
        hex
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_fips_180_4_vectors() {
        let mut h_empty = Sha256::new();
        h_empty.update(b"");
        assert_eq!(
            h_empty.finalize_hex(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );

        let mut h_abc = Sha256::new();
        h_abc.update(b"abc");
        assert_eq!(
            h_abc.finalize_hex(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn manifest_round_trip_workspace_and_dependencies() {
        let src = r#"
# Workspace + package manifest
[package]
name = "demo_app"
version = "0.2.0"
edition = "2026"

[workspace]
members = [
    "packages/math",
    "packages/app",
]
default-member = "packages/app"

[dependencies]
math = { path = "packages/math" }
greeter = { git = "https://example.com/greeter.git", tag = "v0.1.0" }
"#;
        let parsed = Manifest::parse(src).expect("valid manifest");
        assert_eq!(parsed.package.as_ref().unwrap().name, "demo_app");
        assert_eq!(parsed.workspace.as_ref().unwrap().members.len(), 2);
        assert_eq!(
            parsed.dependencies.get("math").unwrap().path.as_deref(),
            Some("packages/math")
        );
        assert_eq!(
            parsed.dependencies.get("greeter").unwrap().tag.as_deref(),
            Some("v0.1.0")
        );

        let reparsed = Manifest::parse(&parsed.to_toml_string()).expect("reparse");
        assert_eq!(parsed, reparsed);
    }

    #[test]
    fn lockfile_round_trip_is_deterministic() {
        let lock = Lockfile {
            lockfile_version: LOCKFILE_VERSION,
            packages: vec![
                LockedPackage {
                    name: "app".to_string(),
                    version: "0.1.0".to_string(),
                    source: "path:packages/app".to_string(),
                    rev: None,
                    checksum: "sha256:abcd".to_string(),
                    dependencies: vec!["math".to_string()],
                },
                LockedPackage {
                    name: "math".to_string(),
                    version: "0.1.0".to_string(),
                    source: "git:https://example.com/math.git#v1.0".to_string(),
                    rev: Some("0123456789abcdef0123456789abcdef01234567".to_string()),
                    checksum: "sha256:1234".to_string(),
                    dependencies: vec![],
                },
            ],
        };
        let text = lock.to_toml_string();
        let parsed = Lockfile::parse(&text).expect("parse lockfile");
        assert_eq!(lock, parsed);
        assert_eq!(text, parsed.to_toml_string());
    }
}
