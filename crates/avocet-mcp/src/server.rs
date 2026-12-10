//! Built-in MCP (Model Context Protocol) JSON-RPC 2.0 server (stdio & Streamable HTTP).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use avocet_diag::{AiJsonReport, Diagnostic, Patch, ReportStatus, SourceFile};
use avocet_hir::{ModuleIndex, ProjectSymbolIndex, module_name_from_path};
use salsa::Setter;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::COMPACT_SPEC;
use crate::db::{
    VirtualDeps, VirtualFile, VirtualImport, check_virtual_file, index_virtual_file,
    parse_virtual_file, prepare_package_deps, update_virtual_deps,
};
use crate::guardrails::{FileContractBaseline, RepeatErrorTracker, detect_contract_weakening};
use crate::http::{self, HttpServerHandle};
use crate::patch::{apply_text_edits, format_diff};

/// MCP protocol version advertised during `initialize`.
pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Canonical URI for the compile-time embedded compact Avocet language specification.
pub const COMPACT_SPEC_URI: &str = "avocet://spec/compact";

/// Canonical URI for the workspace public API index (structs, functions, contracts, invariants).
pub const PROJECT_API_INDEX_URI: &str = "avocet://project/api-index";

/// Canonical URI for the live aggregated workspace diagnostics stream.
pub const LIVE_DIAGNOSTICS_URI: &str = "avocet://diagnostics/live";

#[derive(Deserialize)]
struct CheckFileArg {
    path: String,
    content: String,
}

#[derive(Deserialize)]
struct CheckArgs {
    files: Vec<CheckFileArg>,
    #[serde(default = "default_true")]
    include_patches: bool,
    /// Must be explicitly `true` (after user confirmation) to accept deleted or weakened contracts.
    #[serde(default)]
    approve_contract_changes: bool,
}

#[derive(Deserialize)]
struct ApplyPatchArgs {
    file: String,
    patch_id: String,
    #[serde(default)]
    run_tests: bool,
}

#[derive(Deserialize)]
struct RunTestsArgs {
    target_files: Vec<String>,
    #[serde(default)]
    filter: Option<String>,
}

#[derive(Deserialize)]
struct QuerySymbolArgs {
    query: String,
    #[serde(default = "default_query_depth")]
    depth: usize,
}

#[derive(Deserialize)]
struct SliceContextArgs {
    file: String,
    symbol_name: String,
    #[serde(default = "default_max_tokens")]
    max_tokens: usize,
}

fn default_true() -> bool {
    true
}

fn default_query_depth() -> usize {
    1
}

fn default_max_tokens() -> usize {
    2000
}

#[derive(Serialize)]
struct FileTestSummary {
    file: String,
    status: ReportStatus,
    passed: usize,
    failed: usize,
    compile_ms: f64,
    total_ms: f64,
    outcomes: Vec<avocet_codegen_cranelift::TestOutcome>,
    diagnostics: AiJsonReport,
}

/// Stateful in-memory Avocet MCP server backed by `salsa` incremental queries.
pub struct McpServer {
    db: salsa::DatabaseImpl,
    files: HashMap<String, VirtualFile>,
    file_deps: HashMap<String, VirtualDeps>,
    module_to_file: HashMap<String, String>,
    workspace_root: Option<PathBuf>,
    last_reports: HashMap<String, AiJsonReport>,
    contract_baselines: HashMap<String, FileContractBaseline>,
    repeat_tracker: RepeatErrorTracker,
    cached_index: Option<Arc<ProjectSymbolIndex>>,
    index_dirty: bool,
    revision: u64,
}

impl Default for McpServer {
    fn default() -> Self {
        Self::new()
    }
}

impl McpServer {
    pub fn new() -> Self {
        Self {
            db: salsa::DatabaseImpl::new(),
            files: HashMap::new(),
            file_deps: HashMap::new(),
            module_to_file: HashMap::new(),
            workspace_root: None,
            last_reports: HashMap::new(),
            contract_baselines: HashMap::new(),
            repeat_tracker: RepeatErrorTracker::default(),
            cached_index: None,
            index_dirty: true,
            revision: 0,
        }
    }

    /// Runs this server over Streamable HTTP synchronously on `bind_addr` (e.g. `"127.0.0.1:8765"`).
    pub fn serve_http(self, bind_addr: &str) -> io::Result<()> {
        http::serve_http_blocking(self, bind_addr)
    }

    /// Spawns this server on a background Streamable HTTP thread (supports `"127.0.0.1:0"`).
    pub fn spawn_http(self, bind_addr: &str) -> io::Result<HttpServerHandle> {
        http::spawn_http(self, bind_addr)
    }

    /// Recursively loads all `.avo` files under `root` into the in-memory `salsa` database
    /// (skipping build/VCS directories such as `target`, `.git`, and `node_modules`) and
    /// captures their initial contract baselines for the `W9001` guardrail.
    pub fn load_workspace_dir(&mut self, root: &Path) -> io::Result<usize> {
        let root = fs::canonicalize(root)?;
        self.workspace_root = Some(root.clone());
        let mut loaded = 0usize;
        let mut stack = vec![root.clone()];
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
                    let rel = path.strip_prefix(&root).unwrap_or(&path);
                    let key = normalize_path(&rel.to_string_lossy());
                    let vfile = self.upsert_file(&key, content);
                    self.record_initial_baseline(&key, vfile);
                    loaded += 1;
                }
            }
        }
        Ok(loaded)
    }

    fn record_initial_baseline(&mut self, key: &str, vfile: VirtualFile) {
        if self.contract_baselines.contains_key(key) {
            return;
        }
        let parsed = parse_virtual_file(&self.db, vfile);
        let source = SourceFile::new(key, vfile.text(&self.db).clone());
        let baseline = FileContractBaseline::from_ast(&source, &parsed.program);
        self.contract_baselines.insert(key.to_string(), baseline);
    }

    /// Evaluates the `W9001` contract-weakening guardrail for `key` against its stored baseline.
    fn check_contract_guardrail(
        &mut self,
        key: &str,
        vfile: VirtualFile,
        approve_contract_changes: bool,
    ) -> Vec<Diagnostic> {
        let parsed = parse_virtual_file(&self.db, vfile);
        let source = SourceFile::new(key, vfile.text(&self.db).clone());

        if let Some(baseline) = self.contract_baselines.get(key) {
            if approve_contract_changes {
                let updated = FileContractBaseline::from_ast(&source, &parsed.program);
                self.contract_baselines.insert(key.to_string(), updated);
                return Vec::new();
            }

            let warnings = detect_contract_weakening(baseline, &source, &parsed.program);
            if warnings.is_empty() && parsed.diagnostics.is_empty() {
                // Allow valid contract strengthening / additions to become the new baseline.
                let updated = FileContractBaseline::from_ast(&source, &parsed.program);
                self.contract_baselines.insert(key.to_string(), updated);
            }
            warnings
        } else {
            let baseline = FileContractBaseline::from_ast(&source, &parsed.program);
            self.contract_baselines.insert(key.to_string(), baseline);
            Vec::new()
        }
    }

    /// Builds a live workspace-wide diagnostics snapshot for `avocet://diagnostics/live` and
    /// `GET /mcp` SSE streams.
    pub fn live_diagnostics_snapshot(&mut self) -> Value {
        let mut keys: Vec<String> = self.files.keys().cloned().collect();
        keys.sort();

        let mut all_diagnostics: Vec<Diagnostic> = Vec::new();
        let mut per_file: Vec<Value> = Vec::with_capacity(keys.len());

        for key in &keys {
            let report = if let Some(cached) = self.last_reports.get(key) {
                cached.clone()
            } else if let Some(&vfile) = self.files.get(key) {
                let vdeps = self.deps_for(key, vfile);
                let checked = check_virtual_file(&self.db, vfile, vdeps);
                let rep = AiJsonReport::from_diagnostics(checked.diagnostics);
                self.last_reports.insert(key.clone(), rep.clone());
                rep
            } else {
                continue;
            };

            per_file.push(json!({
                "file": key,
                "status": report.status,
                "errors": report.summary.errors,
                "warnings": report.summary.warnings
            }));
            all_diagnostics.extend(report.diagnostics);
        }

        let mut aggregated = AiJsonReport::from_diagnostics(all_diagnostics);
        if aggregated.diagnostics.iter().any(|d| d.code == "W9001") {
            aggregated.escalation_recommended = Some(true);
        }

        json!({
            "uri": LIVE_DIAGNOSTICS_URI,
            "revision": self.revision,
            "files_checked": keys.len(),
            "report": aggregated,
            "per_file": per_file
        })
    }

    /// Returns the current in-memory content of a virtual buffer, if registered.
    pub fn virtual_buffer(&self, path: &str) -> Option<String> {
        let key = normalize_path(path);
        self.files.get(&key).map(|f| f.text(&self.db).clone())
    }

    /// Inserts or updates a virtual file inside the `salsa` incremental database.
    fn upsert_file(&mut self, path: &str, content: String) -> VirtualFile {
        let module = module_name_from_path(&normalize_path(path));
        self.upsert_module_file(path, content, module)
    }

    /// [`Self::upsert_file`] for a file other files `use` as `module`.
    fn upsert_module_file(&mut self, path: &str, content: String, module: String) -> VirtualFile {
        let key = normalize_path(path);
        if let Some(&vfile) = self.files.get(&key) {
            if vfile.text(&self.db) != &content {
                vfile.set_text(&mut self.db).to(content);
                self.index_dirty = true;
            }
            vfile
        } else {
            let vfile = VirtualFile::new(&self.db, key.clone(), content, module.clone());
            let mod_name = module;
            self.module_to_file.insert(mod_name, key.clone());
            self.files.insert(key, vfile);
            self.index_dirty = true;
            vfile
        }
    }

    /// Resolves and updates the direct [`VirtualDeps`] input for `file_key` from its `use` items.
    fn deps_for(&mut self, file_key: &str, vfile: VirtualFile) -> VirtualDeps {
        let root = self
            .workspace_root
            .clone()
            .or_else(|| std::env::current_dir().ok());
        let path = root
            .as_ref()
            .map_or_else(|| PathBuf::from(file_key), |root| root.join(file_key));
        if let Ok(manifest) = avocet_pkg::discover_manifest(&path) {
            let workspace = match avocet_pkg::resolve_workspace_offline(&manifest) {
                Ok(workspace) => workspace,
                Err(reason) => {
                    let errors = parse_virtual_file(&self.db, vfile)
                        .imports
                        .into_iter()
                        .filter(|path| path != "std" && !path.starts_with("std."))
                        .map(|path| (path, reason.clone()))
                        .collect();
                    return update_virtual_deps(
                        &mut self.db,
                        &mut self.file_deps,
                        vfile,
                        Vec::new(),
                        errors,
                    );
                }
            };
            if let Some(owner) = workspace
                .packages
                .iter()
                .find(|pkg| pkg.manifest_path == workspace.manifest_path)
            {
                if let Some(name) = owner.module_name_for_file(&path)
                    && vfile.module(&self.db) != &name
                {
                    vfile.set_module(&mut self.db).to(name);
                    self.index_dirty = true;
                }
                return prepare_package_deps(
                    &mut self.db,
                    &mut self.file_deps,
                    &workspace,
                    owner,
                    vfile,
                    |db, module| {
                        let absolute = normalize_path(&module.path.to_string_lossy());
                        let relative = root
                            .as_ref()
                            .and_then(|root| module.path.strip_prefix(root).ok());
                        let key = relative.map_or_else(
                            || absolute.clone(),
                            |path| normalize_path(&path.to_string_lossy()),
                        );
                        if let Some(&file) =
                            self.files.get(&absolute).or_else(|| self.files.get(&key))
                        {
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
                        self.files.insert(key, file);
                        self.index_dirty = true;
                        Ok(file)
                    },
                );
            }
        }
        let parsed = parse_virtual_file(&self.db, vfile);
        let mut resolved = Vec::new();
        for imp in &parsed.imports {
            if !self.module_to_file.contains_key(imp) {
                self.load_sibling_module(file_key, imp);
            }
            if let Some(dep_key) = self.module_to_file.get(imp)
                && dep_key != file_key
                && let Some(&dep_vf) = self.files.get(dep_key)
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

    /// Loads the file a `use module` of `file_key` names, as a single-file build does (LANG-5):
    /// `a/b.avo` under the directory of `file_key` or of one of its ancestors (the importing
    /// file may itself be a sibling module below the project root).
    fn load_sibling_module(&mut self, file_key: &str, module: &str) {
        if module == "std" || module.starts_with("std.") || module.contains(':') {
            return;
        }
        let relative: std::path::PathBuf = module.split('.').collect();
        let mut dir = Path::new(file_key).parent();
        while let Some(d) = dir {
            let candidate = d.join(&relative).with_extension("avo");
            if candidate.is_file() {
                if let Ok(text) = fs::read_to_string(&candidate) {
                    self.upsert_module_file(&candidate.to_string_lossy(), text, module.to_string());
                }
                return;
            }
            dir = d.parent();
        }
    }

    /// `file` and the files it reaches through `use`, dependencies first.
    fn module_closure(
        &mut self,
        file: VirtualFile,
        deps: VirtualDeps,
    ) -> Vec<(VirtualFile, VirtualDeps)> {
        fn visit(
            server: &mut McpServer,
            file: VirtualFile,
            deps: Option<VirtualDeps>,
            seen: &mut HashSet<VirtualFile>,
            out: &mut Vec<(VirtualFile, VirtualDeps)>,
        ) {
            if !seen.insert(file) {
                return;
            }
            let deps = deps.unwrap_or_else(|| {
                let key = file.path(&server.db).clone();
                server.deps_for(&key, file)
            });
            for dep in deps.imports(&server.db).clone() {
                visit(server, dep.file, dep.deps, seen, out);
            }
            out.push((file, deps));
        }
        let mut out = Vec::new();
        visit(self, file, Some(deps), &mut HashSet::new(), &mut out);
        out
    }

    /// Returns a memoized project-wide symbol index, refreshing only dirty `salsa` modules.
    fn project_index(&mut self) -> Arc<ProjectSymbolIndex> {
        if !self.index_dirty
            && let Some(idx) = &self.cached_index
        {
            return Arc::clone(idx);
        }

        let mut keys: Vec<String> = self.files.keys().cloned().collect();
        keys.sort();
        let mut module_indices: Vec<Arc<ModuleIndex>> = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(&vfile) = self.files.get(&key) {
                let vdeps = self.deps_for(&key, vfile);
                module_indices.push(index_virtual_file(&self.db, vfile, vdeps));
            }
        }

        let index = Arc::new(ProjectSymbolIndex::build(&module_indices));
        self.cached_index = Some(Arc::clone(&index));
        self.index_dirty = false;
        index
    }

    /// Runs the JSON-RPC 2.0 stdio transport loop until EOF.
    ///
    /// Accepts both newline-delimited JSON-RPC (standard MCP stdio) and `Content-Length:` headers.
    pub fn serve_stdio<R: BufRead, W: Write>(
        &mut self,
        mut reader: R,
        mut writer: W,
    ) -> io::Result<()> {
        let mut line = String::new();
        loop {
            line.clear();
            let bytes_read = reader.read_line(&mut line)?;
            if bytes_read == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            let payload = if let Some(rest) = trimmed
                .strip_prefix("Content-Length:")
                .or_else(|| trimmed.strip_prefix("content-length:"))
            {
                let len: usize = rest.trim().parse().unwrap_or(0);
                // Consume remaining header lines up to blank separator line
                loop {
                    line.clear();
                    let n = reader.read_line(&mut line)?;
                    if n == 0 || line.trim().is_empty() {
                        break;
                    }
                }
                let mut buf = vec![0u8; len];
                reader.read_exact(&mut buf)?;
                String::from_utf8_lossy(&buf).into_owned()
            } else {
                trimmed.to_string()
            };

            if let Some(response) = self.handle_raw_message(&payload) {
                let serialized = serde_json::to_string(&response).map_err(io::Error::other)?;
                writeln!(writer, "{serialized}")?;
                writer.flush()?;
            }
        }
        Ok(())
    }

    /// Processes a single JSON-RPC 2.0 message string and returns an optional response value.
    pub fn handle_raw_message(&mut self, raw: &str) -> Option<Value> {
        let req: Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(err) => {
                return Some(json_rpc_error(
                    Value::Null,
                    -32700,
                    format!("Parse error: {err}"),
                ));
            }
        };
        self.handle_request(&req)
    }

    /// Processes a parsed JSON-RPC 2.0 request/notification.
    pub fn handle_request(&mut self, req: &Value) -> Option<Value> {
        let id = req.get("id").cloned();
        let Some(method) = req.get("method").and_then(Value::as_str) else {
            return id.map(|req_id| json_rpc_error(req_id, -32600, "Missing 'method' field"));
        };
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        // Notifications carry no `id` and expect no reply.
        let req_id = id?;

        match method {
            "initialize" => Some(json_rpc_ok(
                req_id,
                json!({
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": {
                        "tools": {},
                        "resources": {}
                    },
                    "serverInfo": {
                        "name": "avocet-mcp",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }),
            )),
            "ping" => Some(json_rpc_ok(req_id, json!({}))),
            "tools/list" => Some(json_rpc_ok(req_id, tool_definitions())),
            "tools/call" => Some(self.handle_tool_call(req_id, &params)),
            "resources/list" => Some(json_rpc_ok(
                req_id,
                json!({
                    "resources": [
                        {
                            "uri": COMPACT_SPEC_URI,
                            "name": "Avocet Language Compact Specification",
                            "description": "Single-source-of-truth compact Avocet language specification (~3.0K tokens) embedded at compile time.",
                            "mimeType": "text/markdown"
                        },
                        {
                            "uri": PROJECT_API_INDEX_URI,
                            "name": "Avocet Project Public API Index",
                            "description": "Structured index of all `pub` structs, enums, traits, functions, methods, contracts, and invariants across the workspace.",
                            "mimeType": "application/json"
                        },
                        {
                            "uri": LIVE_DIAGNOSTICS_URI,
                            "name": "Avocet Live Workspace Diagnostics",
                            "description": "Aggregated real-time AI-JSON v1.0 diagnostics and guardrail alerts across all tracked workspace files.",
                            "mimeType": "application/json"
                        }
                    ]
                }),
            )),
            "resources/read" => {
                let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
                match uri {
                    COMPACT_SPEC_URI => Some(json_rpc_ok(
                        req_id,
                        json!({
                            "contents": [
                                {
                                    "uri": COMPACT_SPEC_URI,
                                    "mimeType": "text/markdown",
                                    "text": COMPACT_SPEC
                                }
                            ]
                        }),
                    )),
                    PROJECT_API_INDEX_URI => {
                        let api_index = self.project_index().public_api_index();
                        let text = serde_json::to_string_pretty(&api_index).unwrap_or_default();
                        Some(json_rpc_ok(
                            req_id,
                            json!({
                                "contents": [
                                    {
                                        "uri": PROJECT_API_INDEX_URI,
                                        "mimeType": "application/json",
                                        "text": text
                                    }
                                ]
                            }),
                        ))
                    }
                    LIVE_DIAGNOSTICS_URI => {
                        let snapshot = self.live_diagnostics_snapshot();
                        let text = serde_json::to_string_pretty(&snapshot).unwrap_or_default();
                        Some(json_rpc_ok(
                            req_id,
                            json!({
                                "contents": [
                                    {
                                        "uri": LIVE_DIAGNOSTICS_URI,
                                        "mimeType": "application/json",
                                        "text": text
                                    }
                                ]
                            }),
                        ))
                    }
                    _ => Some(json_rpc_error(
                        req_id,
                        -32602,
                        format!("Unknown resource URI: '{uri}'"),
                    )),
                }
            }
            other => Some(json_rpc_error(
                req_id,
                -32601,
                format!("Method not found: '{other}'"),
            )),
        }
    }

    fn handle_tool_call(&mut self, req_id: Value, params: &Value) -> Value {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return json_rpc_error(req_id, -32602, "Missing tool 'name'");
        };
        let args = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));

        let result = match name {
            "avocet_check" => self.tool_check(args),
            "avocet_apply_patch" => self.tool_apply_patch(args),
            "avocet_query_symbol" => self.tool_query_symbol(args),
            "avocet_run_tests" => self.tool_run_tests(args),
            "avocet_profile_hal" => crate::hal_profile::profile(args),
            "avocet_slice_context" => self.tool_slice_context(args),
            _ => Err(format!("Unknown tool: '{name}'")),
        };

        match result {
            Ok(payload) => {
                let text = serde_json::to_string_pretty(&payload).unwrap_or_default();
                json_rpc_ok(
                    req_id,
                    json!({
                        "content": [{ "type": "text", "text": text }],
                        "isError": false
                    }),
                )
            }
            Err(err_msg) => json_rpc_ok(
                req_id,
                json!({
                    "content": [{ "type": "text", "text": err_msg }],
                    "isError": true
                }),
            ),
        }
    }

    /// Executes `avocet_check` against in-memory `salsa` virtual buffers.
    pub fn tool_check(&mut self, raw_args: Value) -> Result<Value, String> {
        let args: CheckArgs = serde_json::from_value(raw_args)
            .map_err(|e| format!("Invalid avocet_check arguments: {e}"))?;

        let start = Instant::now();
        let mut all_diagnostics: Vec<Diagnostic> = Vec::new();
        let mut per_file_diags: HashMap<String, Vec<Diagnostic>> = HashMap::new();

        // Upsert all provided virtual buffers first so cross-file `use` imports resolve
        // regardless of file ordering in the request payload.
        let mut batch: Vec<(String, VirtualFile)> = Vec::with_capacity(args.files.len());
        for file_arg in args.files {
            let key = normalize_path(&file_arg.path);
            let vfile = self.upsert_file(&key, file_arg.content);
            batch.push((key, vfile));
        }

        for (key, vfile) in batch {
            let vdeps = self.deps_for(&key, vfile);
            let checked = check_virtual_file(&self.db, vfile, vdeps);
            let mut diags = checked.diagnostics;

            // Enforce RFC-0002 `W9001: contract_weakened` guardrail against established baseline.
            let contract_warnings =
                self.check_contract_guardrail(&key, vfile, args.approve_contract_changes);
            diags.extend(contract_warnings);

            if !args.include_patches {
                for d in &mut diags {
                    d.patches.clear();
                }
            }
            per_file_diags.insert(key, diags.clone());
            all_diagnostics.extend(diags);
        }

        let mut report = AiJsonReport::from_diagnostics(all_diagnostics);
        self.revision += 1;

        // Cache per-file reports with matching deterministic diagnostic IDs for `avocet_apply_patch`
        for (file_key, diags) in per_file_diags {
            self.last_reports
                .insert(file_key, AiJsonReport::from_diagnostics(diags));
        }

        // Repeat-error & W9001 escalation guardrail (RFC-0002 §3)
        if self
            .repeat_tracker
            .record_and_should_escalate(&report.diagnostics)
        {
            report.escalation_recommended = Some(true);
        }

        let latency_ms = start.elapsed().as_secs_f64() * 1000.0;
        let mut value = report
            .to_json_value()
            .map_err(|e| format!("Failed to serialize AI-JSON report: {e}"))?;
        if let Some(obj) = value.as_object_mut() {
            obj.insert("latency_ms".to_string(), json!(round2(latency_ms)));
        }
        Ok(value)
    }

    /// Executes `avocet_apply_patch` on a virtual buffer and immediately re-validates via `salsa`.
    pub fn tool_apply_patch(&mut self, raw_args: Value) -> Result<Value, String> {
        let args: ApplyPatchArgs = serde_json::from_value(raw_args)
            .map_err(|e| format!("Invalid avocet_apply_patch arguments: {e}"))?;

        let start = Instant::now();
        let key = normalize_path(&args.file);

        let vfile = *self.files.get(&key).ok_or_else(|| {
            format!("Virtual buffer not found for '{key}'; run avocet_check first.")
        })?;
        let before = vfile.text(&self.db).clone();

        let patch = self.find_patch(&key, &args.patch_id)?;
        let after = apply_text_edits(&before, &patch.edits)?;
        let diff = format_diff(&key, &before, &after);

        // Update salsa input in memory (no disk write)
        vfile.set_text(&mut self.db).to(after.clone());
        self.index_dirty = true;

        // Re-validate immediately (including W9001 contract-weakening guardrail)
        let vdeps = self.deps_for(&key, vfile);
        let checked = check_virtual_file(&self.db, vfile, vdeps);
        let mut recheck_diags = checked.diagnostics;
        let contract_warnings = self.check_contract_guardrail(&key, vfile, false);
        recheck_diags.extend(contract_warnings);

        let mut recheck_report = AiJsonReport::from_diagnostics(recheck_diags);
        if self
            .repeat_tracker
            .record_and_should_escalate(&recheck_report.diagnostics)
        {
            recheck_report.escalation_recommended = Some(true);
        }
        self.revision += 1;
        self.last_reports
            .insert(key.clone(), recheck_report.clone());

        // Optionally run inline tests via Cranelift JIT if compilation succeeded
        let test_summary = if args.run_tests && recheck_report.status == ReportStatus::Ok {
            if let Some(mir) = checked.mir_program {
                let source = SourceFile::new(&key, after.clone());
                let run = avocet_codegen_cranelift::run_tests(&source, &mir, None)?;
                let diag_report = run.to_ai_json_report();
                Some(FileTestSummary {
                    file: key.clone(),
                    status: diag_report.status,
                    passed: run.passed_count(),
                    failed: run.failed_count(),
                    compile_ms: round2(run.compile_ms),
                    total_ms: round2(run.total_ms),
                    outcomes: run.outcomes,
                    diagnostics: diag_report,
                })
            } else {
                None
            }
        } else {
            None
        };

        let latency_ms = start.elapsed().as_secs_f64() * 1000.0;
        Ok(json!({
            "file": key,
            "patch_id": args.patch_id,
            "applied": true,
            "diff": diff,
            "content": after,
            "check": recheck_report,
            "tests": test_summary,
            "latency_ms": round2(latency_ms)
        }))
    }

    /// Executes `avocet_run_tests` natively via Cranelift JIT using virtual buffers (falling back to disk).
    pub fn tool_run_tests(&mut self, raw_args: Value) -> Result<Value, String> {
        let args: RunTestsArgs = serde_json::from_value(raw_args)
            .map_err(|e| format!("Invalid avocet_run_tests arguments: {e}"))?;

        let start = Instant::now();
        let mut results: Vec<FileTestSummary> = Vec::with_capacity(args.target_files.len());
        let mut total_passed = 0usize;
        let mut total_failed = 0usize;

        for target in args.target_files {
            let key = normalize_path(&target);
            let vfile = if let Some(&existing) = self.files.get(&key) {
                existing
            } else {
                let disk_content = fs::read_to_string(&target)
                    .map_err(|e| format!("Failed to read '{target}': {e}"))?;
                self.upsert_file(&key, disk_content)
            };

            let vdeps = self.deps_for(&key, vfile);
            let checked = check_virtual_file(&self.db, vfile, vdeps);
            if !checked.diagnostics.is_empty() {
                let report = AiJsonReport::from_diagnostics(checked.diagnostics);
                let err_count = report.summary.errors;
                total_failed += err_count;
                results.push(FileTestSummary {
                    file: key,
                    status: ReportStatus::Error,
                    passed: 0,
                    failed: err_count,
                    compile_ms: 0.0,
                    total_ms: 0.0,
                    outcomes: Vec::new(),
                    diagnostics: report,
                });
                continue;
            }

            let mir = checked
                .mir_program
                .ok_or_else(|| format!("MIR unavailable for '{key}'"))?;
            let source = SourceFile::new(&key, vfile.text(&self.db).clone());
            let closure = self.module_closure(vfile, vdeps);
            let run = if closure.len() > 1 {
                // Only the target file's tests run, even when it imports other modules.
                let mut programs = Vec::with_capacity(closure.len());
                for (dep, dep_deps) in closure {
                    if dep == vfile {
                        programs.push((
                            vfile.module(&self.db).clone(),
                            source.clone(),
                            mir.clone(),
                        ));
                        continue;
                    }
                    let dep_key = dep.path(&self.db);
                    let checked_dep = check_virtual_file(&self.db, dep, dep_deps);
                    let mut dep_mir = checked_dep.mir_program.ok_or_else(|| {
                        format!("module '{dep_key}' imported by '{key}' does not compile")
                    })?;
                    dep_mir.tests.clear();
                    let dep_source = SourceFile::new(dep_key, dep.text(&self.db).clone());
                    programs.push((dep.module(&self.db).clone(), dep_source, dep_mir));
                }
                let inputs: Vec<(String, &SourceFile, &avocet_mir::MirProgram)> = programs
                    .iter()
                    .map(|(name, src, m)| (name.clone(), src, m))
                    .collect();
                avocet_codegen_cranelift::run_project_tests(&inputs, args.filter.as_deref())?
            } else {
                avocet_codegen_cranelift::run_tests(&source, &mir, args.filter.as_deref())?
            };
            let diag_report = run.to_ai_json_report();
            total_passed += run.passed_count();
            total_failed += run.failed_count();

            results.push(FileTestSummary {
                file: key,
                status: diag_report.status,
                passed: run.passed_count(),
                failed: run.failed_count(),
                compile_ms: round2(run.compile_ms),
                total_ms: round2(run.total_ms),
                outcomes: run.outcomes,
                diagnostics: diag_report,
            });
        }

        let latency_ms = start.elapsed().as_secs_f64() * 1000.0;
        let overall = if total_failed == 0 { "ok" } else { "error" };
        Ok(json!({
            "status": overall,
            "summary": {
                "passed": total_passed,
                "failed": total_failed
            },
            "results": results,
            "latency_ms": round2(latency_ms)
        }))
    }

    /// Executes `avocet_query_symbol` returning exact signatures, contracts, invariants,
    /// struct/enum/trait members, usage examples, and transitive related symbols (`depth >= 2`).
    pub fn tool_query_symbol(&mut self, raw_args: Value) -> Result<Value, String> {
        let args: QuerySymbolArgs = serde_json::from_value(raw_args)
            .map_err(|e| format!("Invalid avocet_query_symbol arguments: {e}"))?;

        let start = Instant::now();
        // `c::sqlite3.h::sqlite3_open` (Rust-style separators) is `c:sqlite3.h:sqlite3_open`.
        let query = if args.query.starts_with("c::") || args.query.starts_with("py::") {
            args.query.replace("::", ":")
        } else {
            args.query.clone()
        };
        let foreign = if let Some(rest) = query.strip_prefix(avocet_ffi::C_MODULE_PREFIX) {
            Some(self.query_c_symbol(&args.query, rest)?)
        } else if let Some(rest) = query.strip_prefix(avocet_ffi::PY_MODULE_PREFIX) {
            Some(self.query_py_symbol(&args.query, rest)?)
        } else {
            None
        };
        if let Some(mut value) = foreign {
            if let Some(obj) = value.as_object_mut() {
                obj.insert(
                    "latency_ms".to_string(),
                    json!(round2(start.elapsed().as_secs_f64() * 1000.0)),
                );
            }
            return Ok(value);
        }
        let index = self.project_index();
        let resp = index.query(&args.query, args.depth);
        let latency_ms = start.elapsed().as_secs_f64() * 1000.0;

        let mut value = serde_json::to_value(&resp)
            .map_err(|e| format!("Failed to serialize query response: {e}"))?;
        if let Some(obj) = value.as_object_mut() {
            obj.insert("latency_ms".to_string(), json!(round2(latency_ms)));
        }
        Ok(value)
    }

    /// RFC-0004 §5 `avocet_query_symbol("c:<header>:<symbol>")`: scans the C header (next to any
    /// open `.avo` file, the working directory, or `AVOCET_C_INCLUDE_PATH`) and returns the C
    /// declaration with its projected Avocet signature. Also accepts the callee form
    /// `c:sqlite3.h.sqlite3_open` and a bare `c:sqlite3.h` header summary.
    fn query_c_symbol(&self, query: &str, rest: &str) -> Result<Value, String> {
        let (header_name, symbol) = match rest.split_once(':') {
            Some((h, s)) => (h, Some(s)),
            None => match rest.find(".h.") {
                Some(i) => (&rest[..i + 2], Some(&rest[i + 3..])),
                None => (rest, None),
            },
        };
        let symbol = symbol.filter(|s| !s.is_empty());
        let mut dirs: Vec<std::path::PathBuf> = self
            .files
            .keys()
            .filter_map(|k| Path::new(k).parent().map(Path::to_path_buf))
            .collect();
        if let Ok(cwd) = std::env::current_dir() {
            dirs.push(cwd);
        }
        let path = avocet_ffi::resolve_header(header_name, None, &dirs).ok_or_else(|| {
            format!(
                "C header '{header_name}' not found next to open files, in the working directory, or on AVOCET_C_INCLUDE_PATH"
            )
        })?;
        let text = fs::read_to_string(&path)
            .map_err(|e| format!("Failed to read '{}': {e}", path.display()))?;
        let header = avocet_ffi::parse_c_header(&text);
        let alias =
            avocet_parser::foreign_default_alias(avocet_parser::ForeignLang::C, header_name);
        let resolved = path.to_string_lossy().replace('\\', "/");
        match avocet_ffi::describe_c_symbol(&header, symbol, &alias) {
            Some(info) => Ok(json!({
                "query": query,
                "found": true,
                "header": header_name,
                "resolved_path": resolved,
                "import": format!("use c \"{header_name}\" as {alias}"),
                "symbol": info,
            })),
            None => {
                let sym = symbol.unwrap_or_default();
                let prefix: String = sym.chars().take(8).collect();
                let suggestions: Vec<&String> = header
                    .functions
                    .keys()
                    .filter(|n| n.starts_with(&prefix))
                    .take(8)
                    .collect();
                Ok(json!({
                    "query": query,
                    "found": false,
                    "header": header_name,
                    "resolved_path": resolved,
                    "message": format!("'{sym}' is not declared in '{header_name}'"),
                    "suggestions": suggestions,
                }))
            }
        }
    }

    /// RFC-0004 §4 `avocet_query_symbol("py:<module>:<symbol>")` (also `py:numpy.mean`,
    /// `py:numpy:linalg.norm`, or `py:numpy` for a module summary): reads the module's `.pyi`
    /// stubs (next to open files, in the working directory, on `AVOCET_PY_STUB_PATH`, or on the
    /// host interpreter's `sys.path`) and returns the projected Avocet call signature.
    fn query_py_symbol(&self, query: &str, rest: &str) -> Result<Value, String> {
        let (module, symbol) = match rest.split_once(':') {
            Some((m, s)) => (m, Some(s)),
            None => match rest.split_once('.') {
                Some((m, s)) => (m, Some(s)),
                None => (rest, None),
            },
        };
        let symbol = symbol.filter(|s| !s.is_empty());
        let mut dirs: Vec<std::path::PathBuf> = self
            .files
            .keys()
            .filter_map(|k| Path::new(k).parent().map(Path::to_path_buf))
            .collect();
        if let Ok(cwd) = std::env::current_dir() {
            dirs.push(cwd);
        }
        let mut stubs = avocet_ffi::PyStubSet::new(dirs);
        let resolved = stubs
            .file(module)
            .map(|f| f.path.to_string_lossy().replace('\\', "/"))
            .ok_or_else(|| {
                format!(
                    "No .pyi stub for Python module '{module}' next to open files, in the working directory, on AVOCET_PY_STUB_PATH, or on the host interpreter's sys.path (AVOCET_PYTHON)"
                )
            })?;
        let alias = avocet_parser::foreign_default_alias(avocet_parser::ForeignLang::Py, module);
        match avocet_ffi::describe_py_symbol(&mut stubs, module, symbol, &alias) {
            Some(info) => Ok(json!({
                "query": query,
                "found": true,
                "module": module,
                "resolved_path": resolved,
                "import": format!("use py \"{module}\" as {alias}"),
                "symbol": info,
            })),
            None => {
                let sym = symbol.unwrap_or_default();
                let prefix: String = sym.chars().take(4).collect();
                let suggestions: Vec<String> = stubs
                    .file(module)
                    .map(|f| f.public_names())
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|n| n.starts_with(&prefix))
                    .take(8)
                    .collect();
                Ok(json!({
                    "query": query,
                    "found": false,
                    "module": module,
                    "resolved_path": resolved,
                    "message": format!("'{sym}' is not declared in the '{module}' stubs"),
                    "suggestions": suggestions,
                }))
            }
        }
    }

    /// Executes `avocet_slice_context` extracting a target symbol's full definition plus the
    /// minimal call-graph and type dependencies that fit within `max_tokens`.
    pub fn tool_slice_context(&mut self, raw_args: Value) -> Result<Value, String> {
        let args: SliceContextArgs = serde_json::from_value(raw_args)
            .map_err(|e| format!("Invalid avocet_slice_context arguments: {e}"))?;

        let start = Instant::now();
        let key = normalize_path(&args.file);

        // Fall back to loading `args.file` (and any referenced sibling `.avo` files) from disk
        // when the target file has not yet been sent via `avocet_check`.
        if !self.files.contains_key(&key) {
            let disk_path = Path::new(&args.file);
            if disk_path.is_file() {
                let content = fs::read_to_string(disk_path)
                    .map_err(|e| format!("Failed to read '{}': {e}", args.file))?;
                let vfile = self.upsert_file(&key, content);
                // Eagerly resolve direct local sibling imports on disk so cross-file slicing works.
                if let Some(parent) = disk_path.parent() {
                    let parsed = parse_virtual_file(&self.db, vfile);
                    for imp in &parsed.imports {
                        let rel_file = format!("{}.avo", imp.replace('.', "/"));
                        let candidate = parent.join(&rel_file);
                        if candidate.is_file() {
                            let imp_key = normalize_path(&candidate.to_string_lossy());
                            if !self.files.contains_key(&imp_key)
                                && let Ok(imp_src) = fs::read_to_string(&candidate)
                            {
                                self.upsert_file(&imp_key, imp_src);
                            }
                        }
                    }
                }
            }
        }

        let index = self.project_index();
        let slice = index.slice_context(&key, &args.symbol_name, args.max_tokens)?;
        let latency_ms = start.elapsed().as_secs_f64() * 1000.0;

        let mut value = serde_json::to_value(&slice)
            .map_err(|e| format!("Failed to serialize slice response: {e}"))?;
        if let Some(obj) = value.as_object_mut() {
            obj.insert("latency_ms".to_string(), json!(round2(latency_ms)));
        }
        Ok(value)
    }

    fn find_patch(&self, file_key: &str, patch_id: &str) -> Result<Patch, String> {
        let report = self.last_reports.get(file_key).ok_or_else(|| {
            format!("No cached diagnostics for '{file_key}'; run avocet_check first.")
        })?;

        // Support qualified `"diag_01:p1"` as well as short `"p1"`
        if let Some((diag_id, pid)) = patch_id.split_once(':') {
            for diag in &report.diagnostics {
                if diag.id == diag_id
                    && let Some(patch) = diag.patches.iter().find(|p| p.patch_id == pid)
                {
                    return Ok(patch.clone());
                }
            }
        } else {
            for diag in &report.diagnostics {
                if let Some(patch) = diag.patches.iter().find(|p| p.patch_id == patch_id) {
                    return Ok(patch.clone());
                }
            }
        }

        Err(format!(
            "Patch '{patch_id}' not found in cached diagnostics for '{file_key}'."
        ))
    }
}

fn normalize_path(path: &str) -> String {
    path.replace('\\', "/")
}

fn round2(ms: f64) -> f64 {
    (ms * 100.0).round() / 100.0
}

fn json_rpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn json_rpc_error(id: Value, code: i32, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into()
        }
    })
}

fn tool_definitions() -> Value {
    json!({
        "tools": [
            {
                "name": "avocet_check",
                "description": "Validate Avocet (.avo) virtual buffers in memory (parse, HIR type check, MIR MVS aliasing/mutability check) without writing to disk and return RFC-0002 AI-JSON v1.0 diagnostics.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "files": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "path": { "type": "string" },
                                    "content": { "type": "string" }
                                },
                                "required": ["path", "content"]
                            }
                        },
                        "include_patches": {
                            "type": "boolean",
                            "default": true
                        },
                        "approve_contract_changes": {
                            "type": "boolean",
                            "default": false
                        }
                    },
                    "required": ["files"]
                }
            },
            {
                "name": "avocet_apply_patch",
                "description": "Apply a compiler-generated deterministic patch_id (e.g. 'p1' or 'diag_01:p1') to an in-memory virtual buffer, immediately re-validate via salsa, and optionally execute inline tests.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "file": { "type": "string" },
                        "patch_id": { "type": "string" },
                        "run_tests": { "type": "boolean", "default": false }
                    },
                    "required": ["file", "patch_id"]
                }
            },
            {
                "name": "avocet_query_symbol",
                "description": "Query exact signatures, requires/ensures contracts, struct invariants, fields/variants/methods, and usage examples for project or standard library symbols (e.g. 'std.http.get_json', 'bank.withdraw', 'Temperature'), and C header / Python stub symbols projected to Avocet types ('c:sqlite3.h:sqlite3_open', 'c:sqlite3.h:SQLITE_ROW', 'py:numpy:mean', 'py:math:sqrt').",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "depth": { "type": "integer", "minimum": 1, "maximum": 4, "default": 1 }
                    },
                    "required": ["query"]
                }
            },
            {
                "name": "avocet_run_tests",
                "description": "Compile and run inline `test` blocks with runtime requires/old/ensures contract verification via Cranelift JIT directly from in-memory virtual buffers (or disk).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "target_files": {
                            "type": "array",
                            "items": { "type": "string" }
                        },
                        "filter": { "type": "string" }
                    },
                    "required": ["target_files"]
                }
            },
            {
                "name": "avocet_slice_context",
                "description": "Extract the minimal call-graph and type-dependency context required to edit a target symbol within a strict token budget (`max_tokens`), returning compressed signatures, contracts, and the call graph.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "file": { "type": "string" },
                        "symbol_name": { "type": "string" },
                        "max_tokens": { "type": "integer", "minimum": 64, "default": 2000 }
                    },
                    "required": ["file", "symbol_name"]
                }
            },
            {
                "name": "avocet_profile_hal",
                "description": "Analyze JSON lines captured from stderr with AVOCET_HAL_TRACE=1. Summarizes transfer bytes, elapsed time, fallback reasons and identifies repeated GPU readback followed by upload of the same list.",
                "inputSchema": {
                    "type": "object",
                    "properties": {"trace": {"type": "string"}},
                    "required": ["trace"]
                }
            }
        ]
    })
}
