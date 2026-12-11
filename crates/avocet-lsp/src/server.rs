//! Avocet Language Server Protocol (LSP 3.17) server sharing `avocet-mcp::db`'s `salsa` cache.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use avocet_diag::{Diagnostic, SourceFile};
use avocet_hir::{ModuleIndex, ProjectSymbolIndex, module_name_from_path};
use avocet_mcp::db::{
    VirtualDeps, VirtualFile, VirtualImport, analyze_virtual_file, check_virtual_file,
    definition_sites, index_virtual_file, parse_virtual_file, prepare_package_deps,
    update_virtual_deps,
};
use salsa::Setter;
use serde_json::{Value, json};

use crate::features::{
    build_code_actions, build_code_lenses, build_completion, build_document_symbols,
    build_formatting_edits, build_hover, location_json, lsp_symbol_kind, to_lsp_diagnostics,
};
use crate::protocol::{
    LspPosition, LspRange, byte_span_to_lsp_range, json_rpc_error, json_rpc_notification,
    json_rpc_ok, lsp_pos_to_byte_offset, path_to_key, path_to_uri, read_lsp_message,
    uri_to_normalized_path, uri_to_path_buf, write_lsp_message,
};

/// The packages an `Avocet.toml` resolves to, as of the manifests' modification times.
struct ManifestModules {
    /// Every manifest read, with its modification time then: a change re-resolves.
    stamps: Vec<(PathBuf, Option<SystemTime>)>,
    /// Keys of the package entry files, each filed under its package's module name.
    entries: Vec<String>,
    workspace: Option<avocet_pkg::ResolvedWorkspace>,
}

fn modified(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Stateful LSP 3.17 server sharing the exact same `salsa` incremental query layer as `avocet-mcp`.
pub struct LspServer {
    db: salsa::DatabaseImpl,
    files: HashMap<String, VirtualFile>,
    file_deps: HashMap<String, VirtualDeps>,
    module_to_key: HashMap<String, String>,
    /// Resolved manifests by key: a package's entry file is the module its name gives
    /// (`use shared` → `shared/src/lib.avo`), as in `avocet build`.
    manifests: HashMap<String, ManifestModules>,
    /// Module names fixed by a manifest, by file key; other files are named by their path.
    pinned: HashMap<String, String>,
    /// The manifest key governing each file, or `None` for a file outside any package.
    file_manifest: HashMap<String, Option<String>>,
    key_to_uri: HashMap<String, String>,
    last_diagnostics: HashMap<String, Vec<Diagnostic>>,
    cached_index: Option<Arc<ProjectSymbolIndex>>,
    index_dirty: bool,
    shutdown_requested: bool,
    exit_received: bool,
}

impl Default for LspServer {
    fn default() -> Self {
        Self::new()
    }
}

impl LspServer {
    pub fn new() -> Self {
        Self {
            db: salsa::DatabaseImpl::new(),
            files: HashMap::new(),
            file_deps: HashMap::new(),
            module_to_key: HashMap::new(),
            manifests: HashMap::new(),
            pinned: HashMap::new(),
            file_manifest: HashMap::new(),
            key_to_uri: HashMap::new(),
            last_diagnostics: HashMap::new(),
            cached_index: None,
            index_dirty: true,
            shutdown_requested: false,
            exit_received: false,
        }
    }

    /// Recursively pre-indexes all `.avo` files under `root` into the shared `salsa` database,
    /// with the dependencies of every `Avocet.toml` found there.
    pub fn load_workspace_dir(&mut self, root: &Path) -> io::Result<usize> {
        let mut loaded = 0usize;
        let mut manifests = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir)? {
                let entry = entry?;
                let path = entry.path();
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if path.is_dir() {
                    if name_str.starts_with('.')
                        || matches!(name_str.as_ref(), "target" | "node_modules")
                    {
                        continue;
                    }
                    stack.push(path);
                } else if path.extension().and_then(|s| s.to_str()) == Some("avo")
                    && let Ok(content) = fs::read_to_string(&path)
                {
                    let uri = path_to_uri(&path);
                    self.upsert_uri(&uri, content);
                    loaded += 1;
                } else if name_str == avocet_pkg::MANIFEST_FILE {
                    manifests.push(path);
                }
            }
        }
        for manifest in manifests {
            self.sync_manifest(&manifest);
        }
        Ok(loaded)
    }

    /// Resolves the manifest governing `key` (the nearest `Avocet.toml` above it) when it,
    /// or a manifest it reaches, changed since it was last resolved.
    fn sync_manifest_for(&mut self, key: &str) {
        let manifest = avocet_pkg::discover_manifest(Path::new(key)).ok();
        let manifest_key = manifest.as_deref().map(path_to_key);
        self.file_manifest.insert(key.to_string(), manifest_key);
        if let Some(manifest) = manifest {
            self.sync_manifest(&manifest);
        }
    }

    /// Files each package entry of `manifest` under its package's module name, loading the
    /// dependencies from disk. A manifest that fails to resolve keeps path-based names and
    /// logs why (shown in the extension's output channel).
    fn sync_manifest(&mut self, manifest: &Path) {
        let manifest_key = path_to_key(manifest);
        if let Some(state) = self.manifests.get(&manifest_key)
            && state.stamps.iter().all(|(p, t)| modified(p) == *t)
        {
            return;
        }
        let previous = self
            .manifests
            .remove(&manifest_key)
            .map(|s| s.entries)
            .unwrap_or_default();

        let mut stamps = vec![(manifest.to_path_buf(), modified(manifest))];
        let mut entries = Vec::new();
        let workspace = match avocet_pkg::resolve_workspace_offline(manifest) {
            Ok(workspace) => {
                for pkg in &workspace.packages {
                    let pkg_manifest = &pkg.manifest_path;
                    if path_to_key(pkg_manifest) != manifest_key {
                        let stamp = modified(pkg_manifest);
                        stamps.push((pkg_manifest.clone(), stamp));
                    }
                    let key = path_to_key(&pkg.entry_file);
                    self.pin_module(&key, &pkg.entry_file, &pkg.module_name);
                    entries.push(key);
                }
                Some(workspace)
            }
            Err(err) => {
                eprintln!("avocet-lsp: {}: {err}", manifest.display());
                None
            }
        };

        self.manifests.insert(
            manifest_key,
            ManifestModules {
                stamps,
                entries: entries.clone(),
                workspace,
            },
        );
        for key in previous {
            let still_pinned = self.manifests.values().any(|m| m.entries.contains(&key));
            if !entries.contains(&key) && !still_pinned {
                self.pinned.remove(&key);
                self.set_module(&key, module_name_from_path(&key));
            }
        }
    }

    /// Fixes the module name of the file at `path`, loading it from disk if it is not open.
    fn pin_module(&mut self, key: &str, path: &Path, module: &str) {
        self.pinned.insert(key.to_string(), module.to_string());
        if self.files.contains_key(key) {
            self.set_module(key, module.to_string());
        } else if let Ok(text) = fs::read_to_string(path) {
            self.upsert_uri(&path_to_uri(path), text);
        }
    }

    /// Renames the module the file at `key` is `use`d by.
    fn set_module(&mut self, key: &str, module: String) {
        let Some(&vfile) = self.files.get(key) else {
            return;
        };
        let old = vfile.module(&self.db).clone();
        if old != module {
            if self.module_to_key.get(&old).is_some_and(|k| k == key) {
                self.module_to_key.remove(&old);
            }
            vfile.set_module(&mut self.db).to(module.clone());
            self.index_dirty = true;
        }
        self.register_module(module, key);
    }

    /// Files `key` under `module`, unless a manifest already gave that name to another file.
    fn register_module(&mut self, module: String, key: &str) {
        if let Some(existing) = self.module_to_key.get(&module)
            && existing != key
            && self.pinned.get(existing) == Some(&module)
            && self.pinned.get(key) != Some(&module)
        {
            return;
        }
        self.module_to_key.insert(module, key.to_string());
    }

    /// Outside a package, `use a.b` names the file `a/b.avo` beside the file using it (as in a
    /// single-file `avocet build`) or beside a directory above it. Loads it under that name.
    fn load_sibling_module(&mut self, file_key: &str, module: &str) -> Option<String> {
        let relative: PathBuf = module.split('.').collect();
        let mut dir = Path::new(file_key).parent();
        while let Some(d) = dir {
            let candidate = d.join(&relative).with_extension("avo");
            if candidate.is_file() {
                let key = path_to_key(&candidate);
                if !self.files.contains_key(&key) {
                    let text = fs::read_to_string(&candidate).ok()?;
                    self.upsert_uri(&path_to_uri(&candidate), text);
                }
                if !self.pinned.contains_key(&key) {
                    self.set_module(&key, module.to_string());
                }
                return Some(key);
            }
            dir = d.parent();
        }
        None
    }

    /// Runs the standard LSP `Content-Length` stdio loop until `exit` or EOF.
    pub fn serve_stdio<R: BufRead, W: Write>(
        &mut self,
        mut reader: R,
        mut writer: W,
    ) -> io::Result<()> {
        while let Some(msg) = read_lsp_message(&mut reader)? {
            let outgoing = self.handle_message(&msg);
            for out in outgoing {
                write_lsp_message(&mut writer, &out)?;
            }
            if self.exit_received {
                break;
            }
        }
        Ok(())
    }

    /// Processes a single incoming LSP JSON-RPC request or notification and returns all
    /// outgoing responses and server-initiated notifications (e.g. `publishDiagnostics`).
    pub fn handle_message(&mut self, msg: &Value) -> Vec<Value> {
        let id = msg.get("id").cloned();
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            return id
                .map(|req_id| vec![json_rpc_error(req_id, -32600, "Missing 'method' field")])
                .unwrap_or_default();
        };
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        match method {
            "initialize" => {
                // Index all workspace folders. Older clients may only supply `rootUri`.
                if let Some(folders) = params.get("workspaceFolders").and_then(Value::as_array)
                    && !folders.is_empty()
                {
                    for folder in folders {
                        if let Some(furi) = folder.get("uri").and_then(Value::as_str) {
                            let p = uri_to_path_buf(furi);
                            if p.is_dir() {
                                let _ = self.load_workspace_dir(&p);
                            }
                        }
                    }
                } else if let Some(root_uri) = params.get("rootUri").and_then(Value::as_str) {
                    let root_path = uri_to_path_buf(root_uri);
                    if root_path.is_dir() {
                        let _ = self.load_workspace_dir(&root_path);
                    }
                }

                let result = json!({
                    "capabilities": {
                        "textDocumentSync": {
                            "openClose": true,
                            "change": 1,
                            "save": { "includeText": true }
                        },
                        "hoverProvider": true,
                        "definitionProvider": true,
                        "completionProvider": {
                            "triggerCharacters": [".", ":"]
                        },
                        "codeActionProvider": {
                            "codeActionKinds": ["quickfix"]
                        },
                        "codeLensProvider": {
                            "resolveProvider": false
                        },
                        "documentSymbolProvider": true,
                        "workspaceSymbolProvider": true,
                        "documentFormattingProvider": true,
                        "executeCommandProvider": {
                            "commands": ["avocet.runTest"]
                        }
                    },
                    "serverInfo": {
                        "name": "avocet-lsp",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                });
                id.map(|req_id| vec![json_rpc_ok(req_id, result)])
                    .unwrap_or_default()
            }
            "initialized" => Vec::new(),
            "shutdown" => {
                self.shutdown_requested = true;
                id.map(|req_id| vec![json_rpc_ok(req_id, Value::Null)])
                    .unwrap_or_default()
            }
            "exit" => {
                self.exit_received = true;
                Vec::new()
            }
            "textDocument/didOpen" => {
                if let Some(td) = params.get("textDocument")
                    && let (Some(uri), Some(text)) = (
                        td.get("uri").and_then(Value::as_str),
                        td.get("text").and_then(Value::as_str),
                    )
                {
                    self.upsert_uri(uri, text.to_string());
                    return vec![self.publish_diagnostics_for_uri(uri)];
                }
                Vec::new()
            }
            "textDocument/didChange" => {
                if let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str)
                    && let Some(changes) = params.get("contentChanges").and_then(Value::as_array)
                {
                    let key = uri_to_normalized_path(uri);
                    let mut current = self
                        .files
                        .get(&key)
                        .map(|vf| vf.text(&self.db).clone())
                        .unwrap_or_default();

                    for change in changes {
                        let Some(new_text) = change.get("text").and_then(Value::as_str) else {
                            continue;
                        };
                        if let Some(range_val) = change.get("range")
                            && let Ok(range) = serde_json::from_value::<LspRange>(range_val.clone())
                        {
                            let src = SourceFile::new(&key, current.clone());
                            let start_b = lsp_pos_to_byte_offset(&src, range.start);
                            let end_b = lsp_pos_to_byte_offset(&src, range.end).max(start_b);
                            current.replace_range(start_b..end_b, new_text);
                        } else {
                            current = new_text.to_string();
                        }
                    }

                    self.upsert_uri(uri, current);
                    return vec![self.publish_diagnostics_for_uri(uri)];
                }
                Vec::new()
            }
            "textDocument/didSave" => {
                if let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) {
                    if let Some(text) = params.get("text").and_then(Value::as_str) {
                        self.upsert_uri(uri, text.to_string());
                    }
                    return vec![self.publish_diagnostics_for_uri(uri)];
                }
                Vec::new()
            }
            "textDocument/didClose" => {
                if let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) {
                    let key = uri_to_normalized_path(uri);
                    self.last_diagnostics.remove(&key);
                    return vec![json_rpc_notification(
                        "textDocument/publishDiagnostics",
                        json!({ "uri": uri, "diagnostics": [] }),
                    )];
                }
                Vec::new()
            }
            "textDocument/hover" => {
                let Some(req_id) = id else { return Vec::new() };
                let result = self.handle_hover(&params).unwrap_or(Value::Null);
                vec![json_rpc_ok(req_id, result)]
            }
            "textDocument/definition" => {
                let Some(req_id) = id else { return Vec::new() };
                let result = self.handle_definition(&params).unwrap_or(Value::Null);
                vec![json_rpc_ok(req_id, result)]
            }
            "textDocument/completion" => {
                let Some(req_id) = id else { return Vec::new() };
                let items = self.handle_completion(&params);
                vec![json_rpc_ok(
                    req_id,
                    json!({
                        "isIncomplete": false,
                        "items": items
                    }),
                )]
            }
            "textDocument/codeAction" => {
                let Some(req_id) = id else { return Vec::new() };
                let actions = self.handle_code_action(&params);
                vec![json_rpc_ok(req_id, Value::Array(actions))]
            }
            "textDocument/codeLens" => {
                let Some(req_id) = id else { return Vec::new() };
                let lenses = self.handle_code_lens(&params);
                vec![json_rpc_ok(req_id, Value::Array(lenses))]
            }
            "textDocument/documentSymbol" => {
                let Some(req_id) = id else { return Vec::new() };
                let syms = self.handle_document_symbol(&params);
                vec![json_rpc_ok(req_id, Value::Array(syms))]
            }
            "workspace/symbol" => {
                let Some(req_id) = id else { return Vec::new() };
                let Some(query) = params.get("query").and_then(Value::as_str) else {
                    return vec![json_rpc_error(
                        req_id,
                        -32602,
                        "Expected a symbol query string",
                    )];
                };
                let symbols = self.handle_workspace_symbol(query);
                vec![json_rpc_ok(req_id, Value::Array(symbols))]
            }
            "textDocument/formatting" => {
                let Some(req_id) = id else { return Vec::new() };
                let edits = self.handle_formatting(&params);
                vec![json_rpc_ok(req_id, Value::Array(edits))]
            }
            "workspace/executeCommand" => {
                let Some(req_id) = id else { return Vec::new() };
                self.handle_execute_command(req_id, &params)
            }
            other => {
                if let Some(req_id) = id {
                    vec![json_rpc_error(
                        req_id,
                        -32601,
                        format!("Method not found: '{other}'"),
                    )]
                } else {
                    Vec::new()
                }
            }
        }
    }

    fn upsert_uri(&mut self, uri: &str, content: String) -> VirtualFile {
        let key = uri_to_normalized_path(uri);
        self.key_to_uri.insert(key.clone(), uri.to_string());
        if let Some(&vfile) = self.files.get(&key) {
            if vfile.text(&self.db) != &content {
                vfile.set_text(&mut self.db).to(content);
                self.index_dirty = true;
            }
            vfile
        } else {
            let mod_name = match self.pinned.get(&key) {
                Some(name) => name.clone(),
                None => module_name_from_path(&key),
            };
            let vfile = VirtualFile::new(&self.db, key.clone(), content, mod_name.clone());
            self.files.insert(key.clone(), vfile);
            self.register_module(mod_name, &key);
            self.index_dirty = true;
            vfile
        }
    }

    fn ensure_uri_loaded(&mut self, uri: &str) -> Option<(String, VirtualFile)> {
        let key = uri_to_normalized_path(uri);
        if let Some(&vfile) = self.files.get(&key) {
            return Some((key, vfile));
        }
        let disk = uri_to_path_buf(uri);
        if disk.is_file()
            && let Ok(content) = fs::read_to_string(&disk)
        {
            let vfile = self.upsert_uri(uri, content);
            return Some((key, vfile));
        }
        None
    }

    fn deps_for(&mut self, file_key: &str, vfile: VirtualFile) -> VirtualDeps {
        self.sync_manifest_for(file_key);
        if let Some(Some(manifest_key)) = self.file_manifest.get(file_key)
            && let Some(workspace) = self
                .manifests
                .get(manifest_key)
                .and_then(|m| m.workspace.as_ref())
            && let Some(owner) = workspace
                .packages
                .iter()
                .find(|pkg| path_to_key(&pkg.manifest_path) == *manifest_key)
        {
            if let Some(name) = owner.module_name_for_file(Path::new(file_key))
                && vfile.module(&self.db) != &name
            {
                vfile.set_module(&mut self.db).to(name);
                self.index_dirty = true;
            }
            return prepare_package_deps(
                &mut self.db,
                &mut self.file_deps,
                workspace,
                owner,
                vfile,
                |db, module| {
                    let key = path_to_key(&module.path);
                    if let Some(&file) = self.files.get(&key) {
                        if file.module(db) != &module.name {
                            file.set_module(db).to(module.name);
                            self.index_dirty = true;
                        }
                        return Ok(file);
                    }
                    let text = fs::read_to_string(&module.path).map_err(|err| {
                        format!("Failed to read '{}': {err}", module.path.display())
                    })?;
                    let file = VirtualFile::new(db, key.clone(), text, module.name);
                    self.key_to_uri
                        .insert(key.clone(), path_to_uri(&module.path));
                    self.files.insert(key, file);
                    self.index_dirty = true;
                    Ok(file)
                },
            );
        }
        let parsed = parse_virtual_file(&self.db, vfile);
        let outside_package = matches!(self.file_manifest.get(file_key), Some(None));
        let mut resolved = Vec::new();
        for imp in &parsed.imports {
            // Workspace indexing can discover std reference sources. Built-in imports
            // still use the compiler's standard-library semantics.
            if imp == "std" || imp.starts_with("std.") || imp.contains(':') {
                continue;
            }
            let dep_key = match self.module_to_key.get(imp) {
                Some(k) if outside_package => Some(k.clone()),
                None if outside_package => self.load_sibling_module(file_key, imp),
                _ => None,
            };
            if let Some(dep_key) = dep_key
                && dep_key != file_key
                && let Some(&dep_vf) = self.files.get(&dep_key)
            {
                resolved.push(VirtualImport {
                    written: imp.clone(),
                    file: dep_vf,
                    deps: None,
                });
            }
        }

        update_virtual_deps(
            &mut self.db,
            &mut self.file_deps,
            vfile,
            resolved,
            Vec::new(),
        )
    }

    /// Collects the test project's virtual files in dependency-first order for the JIT.
    fn collect_test_modules(
        &mut self,
        file: VirtualFile,
        deps: Option<VirtualDeps>,
        seen: &mut HashSet<VirtualFile>,
        modules: &mut Vec<(VirtualFile, VirtualDeps)>,
    ) {
        if !seen.insert(file) {
            return;
        }
        let deps = deps.unwrap_or_else(|| {
            let key = file.path(&self.db).clone();
            self.deps_for(&key, file)
        });
        for dep in deps.imports(&self.db).clone() {
            self.collect_test_modules(dep.file, dep.deps, seen, modules);
        }
        modules.push((file, deps));
    }

    fn project_index(&mut self) -> Arc<ProjectSymbolIndex> {
        if !self.index_dirty
            && let Some(idx) = &self.cached_index
        {
            return Arc::clone(idx);
        }

        // Cleared first: a module loaded while indexing (a sibling file) marks it dirty again.
        self.index_dirty = false;
        let mut keys: Vec<String> = self.files.keys().cloned().collect();
        keys.sort();
        let mut mods: Vec<Arc<ModuleIndex>> = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(&vfile) = self.files.get(&key) {
                let vdeps = self.deps_for(&key, vfile);
                mods.push(index_virtual_file(&self.db, vfile, vdeps));
            }
        }

        let idx = Arc::new(ProjectSymbolIndex::build(&mods));
        self.cached_index = Some(Arc::clone(&idx));
        idx
    }

    fn resolve_uri_for_key(&self, file_key: &str) -> String {
        if let Some(u) = self.key_to_uri.get(file_key) {
            return u.clone();
        }
        let norm = file_key.replace('\\', "/");
        if let Some(u) = self.key_to_uri.get(&norm) {
            return u.clone();
        }
        for (k, u) in &self.key_to_uri {
            if k.ends_with(&norm) || norm.ends_with(k.as_str()) {
                return u.clone();
            }
        }
        path_to_uri(Path::new(file_key))
    }

    fn publish_diagnostics_for_uri(&mut self, uri: &str) -> Value {
        let Some((key, vfile)) = self.ensure_uri_loaded(uri) else {
            return json_rpc_notification(
                "textDocument/publishDiagnostics",
                json!({ "uri": uri, "diagnostics": [] }),
            );
        };
        let vdeps = self.deps_for(&key, vfile);
        let checked = check_virtual_file(&self.db, vfile, vdeps);
        let source = SourceFile::new(&key, vfile.text(&self.db).clone());
        let lsp_diags = to_lsp_diagnostics(uri, &source, &checked.diagnostics, |f| {
            self.resolve_uri_for_key(f)
        });
        self.last_diagnostics.insert(key, checked.diagnostics);

        json_rpc_notification(
            "textDocument/publishDiagnostics",
            json!({
                "uri": uri,
                "diagnostics": lsp_diags
            }),
        )
    }

    fn handle_hover(&mut self, params: &Value) -> Option<Value> {
        let uri = params.pointer("/textDocument/uri")?.as_str()?;
        let pos: LspPosition = serde_json::from_value(params.get("position")?.clone()).ok()?;
        let (key, vfile) = self.ensure_uri_loaded(uri)?;
        let vdeps = self.deps_for(&key, vfile);
        let analyzed = analyze_virtual_file(&self.db, vfile, vdeps);
        let mod_index = index_virtual_file(&self.db, vfile, vdeps);
        let project_index = self.project_index();
        let source = SourceFile::new(&key, vfile.text(&self.db).clone());

        build_hover(
            &source,
            &analyzed.hir_program,
            &mod_index,
            &project_index,
            pos,
        )
    }

    fn handle_definition(&mut self, params: &Value) -> Option<Value> {
        let uri = params.pointer("/textDocument/uri")?.as_str()?;
        let pos: LspPosition = serde_json::from_value(params.get("position")?.clone()).ok()?;
        let (key, vfile) = self.ensure_uri_loaded(uri)?;
        let vdeps = self.deps_for(&key, vfile);
        let source = SourceFile::new(&key, vfile.text(&self.db).clone());
        let offset = lsp_pos_to_byte_offset(&source, pos);
        let deps = vdeps.imports(&self.db);

        let parsed = parse_virtual_file(&self.db, vfile);
        if let Some(import) = parsed.program.items.iter().find_map(|item| match item {
            avocet_parser::Item::Use(import)
                if (import.span.start..=import.span.end).contains(&offset) =>
            {
                Some(import)
            }
            _ => None,
        }) {
            if import.foreign.is_some() {
                return None;
            }
            let written = import
                .path
                .segments
                .iter()
                .map(|segment| segment.name.as_str())
                .collect::<Vec<_>>()
                .join(".");
            let target = deps.iter().find(|dep| dep.written == written)?;
            let uri = self.resolve_uri_for_key(target.file.path(&self.db));
            return Some(location_json(&uri, LspRange::default()));
        }

        let definitions = definition_sites(&self.db, vfile, vdeps);
        let definition = definitions
            .iter()
            .find(|site| (site.reference.start..site.reference.end).contains(&offset))
            .or_else(|| definitions.iter().find(|site| site.reference.end == offset))?;
        let Some(module) = &definition.module else {
            return Some(location_json(
                uri,
                byte_span_to_lsp_range(&source, definition.declaration),
            ));
        };
        let target = deps
            .iter()
            .rfind(|dep| dep.file.module(&self.db) == module)?
            .file;
        let target_key = target.path(&self.db);
        let target_source = SourceFile::new(target_key, target.text(&self.db).clone());
        Some(location_json(
            &self.resolve_uri_for_key(target_key),
            byte_span_to_lsp_range(&target_source, definition.declaration),
        ))
    }

    fn handle_completion(&mut self, params: &Value) -> Vec<Value> {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return Vec::new();
        };
        let Ok(pos) = params
            .get("position")
            .cloned()
            .map(serde_json::from_value::<LspPosition>)
            .transpose()
        else {
            return Vec::new();
        };
        let Some(pos) = pos else {
            return Vec::new();
        };
        let Some((key, vfile)) = self.ensure_uri_loaded(uri) else {
            return Vec::new();
        };
        let vdeps = self.deps_for(&key, vfile);
        let analyzed = analyze_virtual_file(&self.db, vfile, vdeps);
        let mod_index = index_virtual_file(&self.db, vfile, vdeps);
        let project_index = self.project_index();
        let source = SourceFile::new(&key, vfile.text(&self.db).clone());

        build_completion(
            &source,
            &analyzed.hir_program,
            &mod_index,
            &project_index,
            pos,
        )
    }

    fn handle_code_action(&mut self, params: &Value) -> Vec<Value> {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return Vec::new();
        };
        let range = params
            .get("range")
            .cloned()
            .and_then(|v| serde_json::from_value::<LspRange>(v).ok())
            .unwrap_or_default();
        let Some((key, vfile)) = self.ensure_uri_loaded(uri) else {
            return Vec::new();
        };

        let diags = if let Some(cached) = self.last_diagnostics.get(&key) {
            cached.clone()
        } else {
            let vdeps = self.deps_for(&key, vfile);
            let checked = check_virtual_file(&self.db, vfile, vdeps);
            self.last_diagnostics
                .insert(key.clone(), checked.diagnostics.clone());
            checked.diagnostics
        };
        let source = SourceFile::new(&key, vfile.text(&self.db).clone());

        build_code_actions(uri, &source, &diags, range, |f| self.resolve_uri_for_key(f))
    }

    fn handle_code_lens(&mut self, params: &Value) -> Vec<Value> {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return Vec::new();
        };
        let Some((key, vfile)) = self.ensure_uri_loaded(uri) else {
            return Vec::new();
        };
        let parsed = parse_virtual_file(&self.db, vfile);
        let source = SourceFile::new(&key, vfile.text(&self.db).clone());
        build_code_lenses(uri, &source, &parsed.program)
    }

    fn handle_document_symbol(&mut self, params: &Value) -> Vec<Value> {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return Vec::new();
        };
        let Some((key, vfile)) = self.ensure_uri_loaded(uri) else {
            return Vec::new();
        };
        let vdeps = self.deps_for(&key, vfile);
        let parsed = parse_virtual_file(&self.db, vfile);
        let mod_index = index_virtual_file(&self.db, vfile, vdeps);
        let source = SourceFile::new(&key, vfile.text(&self.db).clone());
        build_document_symbols(&source, &mod_index, &parsed.program)
    }

    fn handle_workspace_symbol(&mut self, query: &str) -> Vec<Value> {
        let index = self.project_index();
        let query = query.trim().to_lowercase();
        let query: Vec<char> = query.chars().filter(|ch| !ch.is_whitespace()).collect();
        let mut sources = HashMap::new();
        index
            .workspace_symbols()
            .filter_map(|symbol| {
                // Match the typed characters in order so abbreviated names remain searchable.
                let name = symbol.qualified_name.to_lowercase();
                let mut chars = name.chars();
                if !query
                    .iter()
                    .all(|ch| chars.any(|candidate| candidate == *ch))
                {
                    return None;
                }
                let file = self.files.get(&symbol.file)?;
                let source = sources
                    .entry(symbol.file.as_str())
                    .or_insert_with(|| SourceFile::new(&symbol.file, file.text(&self.db).clone()));
                let uri = self.resolve_uri_for_key(&symbol.file);
                Some(json!({
                    "name": symbol.name,
                    "kind": lsp_symbol_kind(symbol.kind),
                    "containerName": symbol.module,
                    "location": location_json(&uri, byte_span_to_lsp_range(source, symbol.span)),
                }))
            })
            .collect()
    }

    fn handle_formatting(&mut self, params: &Value) -> Vec<Value> {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return Vec::new();
        };
        let Some((key, vfile)) = self.ensure_uri_loaded(uri) else {
            return Vec::new();
        };
        let source = SourceFile::new(&key, vfile.text(&self.db).clone());
        build_formatting_edits(&source)
    }

    fn handle_execute_command(&mut self, req_id: Value, params: &Value) -> Vec<Value> {
        let Some(cmd) = params.get("command").and_then(Value::as_str) else {
            return vec![json_rpc_error(req_id, -32602, "Missing command")];
        };
        if cmd != "avocet.runTest" {
            return vec![json_rpc_error(
                req_id,
                -32601,
                format!("Unknown LSP command: '{cmd}'"),
            )];
        }

        let args = params
            .get("arguments")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let Some(uri) = args.first().and_then(Value::as_str) else {
            return vec![json_rpc_error(
                req_id,
                -32602,
                "avocet.runTest requires [uri, test_name?]",
            )];
        };
        let filter = args.get(1).and_then(Value::as_str);

        let Some((_, vfile)) = self.ensure_uri_loaded(uri) else {
            return vec![json_rpc_error(
                req_id,
                -32602,
                format!("Document not loaded: '{uri}'"),
            )];
        };
        let mut modules = Vec::new();
        self.collect_test_modules(vfile, None, &mut HashSet::new(), &mut modules);
        let mut compiled = Vec::with_capacity(modules.len());
        for (file, deps) in modules {
            let key = file.path(&self.db);
            let checked = check_virtual_file(&self.db, file, deps);
            if !checked.diagnostics.is_empty() {
                let msg = format!(
                    "Avocet test aborted: {} compile diagnostic(s) in '{key}'.",
                    checked.diagnostics.len()
                );
                return vec![
                    json_rpc_notification(
                        "window/showMessage",
                        json!({ "type": 1, "message": msg }),
                    ),
                    json_rpc_ok(
                        req_id,
                        json!({
                            "status": "error",
                            "passed": 0,
                            "failed": checked.diagnostics.len()
                        }),
                    ),
                ];
            }

            let Some(mut mir) = checked.mir_program else {
                return vec![json_rpc_error(
                    req_id,
                    -32603,
                    "MIR unavailable for JIT test",
                )];
            };
            if file != vfile {
                mir.tests.clear();
            }
            let source = SourceFile::new(key, file.text(&self.db).clone());
            compiled.push((file.module(&self.db).clone(), source, mir));
        }

        let jit_inputs: Vec<_> = compiled
            .iter()
            .map(|(name, source, mir)| (name.clone(), source, mir))
            .collect();
        match avocet_codegen_cranelift::run_project_tests(&jit_inputs, filter) {
            Ok(run) => {
                let passed = run.passed_count();
                let failed = run.failed_count();
                let status = if failed == 0 { "ok" } else { "error" };
                let msg_type = if failed == 0 { 3 } else { 1 };
                let msg = format!(
                    "Avocet test {}: {} passed, {} failed ({:.2} ms)",
                    filter.unwrap_or("all"),
                    passed,
                    failed,
                    run.total_ms
                );
                vec![
                    json_rpc_notification(
                        "window/showMessage",
                        json!({ "type": msg_type, "message": msg }),
                    ),
                    json_rpc_ok(
                        req_id,
                        json!({
                            "status": status,
                            "passed": passed,
                            "failed": failed,
                            "total_ms": (run.total_ms * 100.0).round() / 100.0,
                            "outcomes": run.outcomes
                        }),
                    ),
                ]
            }
            Err(err) => vec![json_rpc_error(
                req_id,
                -32603,
                format!("Cranelift JIT execution error: {err}"),
            )],
        }
    }
}
