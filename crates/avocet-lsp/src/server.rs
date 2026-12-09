//! Avocet Language Server Protocol (LSP 3.17) server sharing `avocet-mcp::db`'s `salsa` cache.

use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::sync::Arc;

use avocet_diag::{Diagnostic, SourceFile};
use avocet_hir::{ModuleIndex, ProjectSymbolIndex, module_name_from_path};
use avocet_mcp::db::{
    VirtualDeps, VirtualFile, analyze_virtual_file, check_virtual_file, index_virtual_file,
    parse_virtual_file,
};
use salsa::Setter;
use serde_json::{Value, json};

use crate::features::{
    build_code_actions, build_code_lenses, build_completion, build_definition,
    build_document_symbols, build_formatting_edits, build_hover, to_lsp_diagnostics,
};
use crate::protocol::{
    LspPosition, LspRange, json_rpc_error, json_rpc_notification, json_rpc_ok,
    lsp_pos_to_byte_offset, path_to_uri, read_lsp_message, uri_to_normalized_path, uri_to_path_buf,
    write_lsp_message,
};

/// Stateful LSP 3.17 server sharing the exact same `salsa` incremental query layer as `avocet-mcp`.
pub struct LspServer {
    db: salsa::DatabaseImpl,
    files: HashMap<String, VirtualFile>,
    file_deps: HashMap<String, VirtualDeps>,
    module_to_key: HashMap<String, String>,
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
            key_to_uri: HashMap::new(),
            last_diagnostics: HashMap::new(),
            cached_index: None,
            index_dirty: true,
            shutdown_requested: false,
            exit_received: false,
        }
    }

    /// Recursively pre-indexes all `.avo` files under `root` into the shared `salsa` database.
    pub fn load_workspace_dir(&mut self, root: &Path) -> io::Result<usize> {
        let mut loaded = 0usize;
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
                }
            }
        }
        Ok(loaded)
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
                // Pre-index workspace root if `rootUri` or `workspaceFolders` was supplied.
                if let Some(root_uri) = params.get("rootUri").and_then(Value::as_str) {
                    let root_path = uri_to_path_buf(root_uri);
                    if root_path.is_dir() {
                        let _ = self.load_workspace_dir(&root_path);
                    }
                } else if let Some(folders) =
                    params.get("workspaceFolders").and_then(Value::as_array)
                {
                    for folder in folders {
                        if let Some(furi) = folder.get("uri").and_then(Value::as_str) {
                            let p = uri_to_path_buf(furi);
                            if p.is_dir() {
                                let _ = self.load_workspace_dir(&p);
                            }
                        }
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
            let mod_name = module_name_from_path(&key);
            let vfile = VirtualFile::new(&self.db, key.clone(), content, mod_name.clone());
            self.module_to_key.insert(mod_name, key.clone());
            self.files.insert(key, vfile);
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
        let parsed = parse_virtual_file(&self.db, vfile);
        let mut resolved: Vec<VirtualFile> = Vec::new();
        for imp in &parsed.imports {
            if let Some(dep_key) = self.module_to_key.get(imp)
                && dep_key != file_key
                && let Some(&dep_vf) = self.files.get(dep_key)
                && !resolved.contains(&dep_vf)
            {
                resolved.push(dep_vf);
            }
        }

        if let Some(&existing) = self.file_deps.get(file_key) {
            if existing.deps(&self.db) != &resolved {
                existing.set_deps(&mut self.db).to(resolved);
            }
            existing
        } else {
            let vdeps = VirtualDeps::new(&self.db, resolved);
            self.file_deps.insert(file_key.to_string(), vdeps);
            vdeps
        }
    }

    fn project_index(&mut self) -> Arc<ProjectSymbolIndex> {
        if !self.index_dirty
            && let Some(idx) = &self.cached_index
        {
            return Arc::clone(idx);
        }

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
        self.index_dirty = false;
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
        let analyzed = analyze_virtual_file(&self.db, vfile, vdeps);
        let mod_index = index_virtual_file(&self.db, vfile, vdeps);
        let project_index = self.project_index();
        let source = SourceFile::new(&key, vfile.text(&self.db).clone());

        build_definition(
            uri,
            &source,
            &analyzed.hir_program,
            &mod_index,
            &project_index,
            pos,
            |f| self.resolve_uri_for_key(f),
        )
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

        let Some((key, vfile)) = self.ensure_uri_loaded(uri) else {
            return vec![json_rpc_error(
                req_id,
                -32602,
                format!("Document not loaded: '{uri}'"),
            )];
        };
        let vdeps = self.deps_for(&key, vfile);
        let checked = check_virtual_file(&self.db, vfile, vdeps);
        if !checked.diagnostics.is_empty() {
            let msg = format!(
                "Avocet test aborted: {} compile diagnostic(s) in '{key}'.",
                checked.diagnostics.len()
            );
            return vec![
                json_rpc_notification("window/showMessage", json!({ "type": 1, "message": msg })),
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

        let Some(mir) = checked.mir_program else {
            return vec![json_rpc_error(
                req_id,
                -32603,
                "MIR unavailable for JIT test",
            )];
        };
        let source = SourceFile::new(&key, vfile.text(&self.db).clone());
        match avocet_codegen_cranelift::run_tests(&source, &mir, filter) {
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
