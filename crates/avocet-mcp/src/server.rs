//! Built-in MCP (Model Context Protocol) JSON-RPC 2.0 server over stdio.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, BufRead, Write};
use std::time::Instant;

use avocet_diag::{AiJsonReport, Diagnostic, Patch, ReportStatus, SourceFile};
use salsa::Setter;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::COMPACT_SPEC;
use crate::db::{VirtualFile, check_virtual_file};
use crate::patch::{apply_text_edits, format_diff};

/// MCP protocol version advertised during `initialize`.
pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Canonical URI for the compile-time embedded compact Avocet language specification.
pub const COMPACT_SPEC_URI: &str = "avocet://spec/compact";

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

fn default_true() -> bool {
    true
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
    last_reports: HashMap<String, AiJsonReport>,
    previous_errors: HashSet<(String, String, usize)>,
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
            last_reports: HashMap::new(),
            previous_errors: HashSet::new(),
        }
    }

    /// Returns the current in-memory content of a virtual buffer, if registered.
    pub fn virtual_buffer(&self, path: &str) -> Option<String> {
        let key = normalize_path(path);
        self.files.get(&key).map(|f| f.text(&self.db).clone())
    }

    /// Inserts or updates a virtual file inside the `salsa` incremental database.
    fn upsert_file(&mut self, path: &str, content: String) -> VirtualFile {
        let key = normalize_path(path);
        if let Some(&vfile) = self.files.get(&key) {
            if vfile.text(&self.db) != &content {
                vfile.set_text(&mut self.db).to(content);
            }
            vfile
        } else {
            let vfile = VirtualFile::new(&self.db, key.clone(), content);
            self.files.insert(key, vfile);
            vfile
        }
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
                            "description": "Single-source-of-truth compact Avocet language specification (~2.9K tokens) embedded at compile time.",
                            "mimeType": "text/markdown"
                        }
                    ]
                }),
            )),
            "resources/read" => {
                let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
                if uri == COMPACT_SPEC_URI {
                    Some(json_rpc_ok(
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
                    ))
                } else {
                    Some(json_rpc_error(
                        req_id,
                        -32602,
                        format!("Unknown resource URI: '{uri}'"),
                    ))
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
            "avocet_run_tests" => self.tool_run_tests(args),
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

        for file_arg in args.files {
            let key = normalize_path(&file_arg.path);
            let vfile = self.upsert_file(&key, file_arg.content);
            let checked = check_virtual_file(&self.db, vfile);
            let mut diags = checked.diagnostics;
            if !args.include_patches {
                for d in &mut diags {
                    d.patches.clear();
                }
            }
            per_file_diags.insert(key, diags.clone());
            all_diagnostics.extend(diags);
        }

        let mut report = AiJsonReport::from_diagnostics(all_diagnostics);

        // Cache per-file reports with matching deterministic diagnostic IDs for `avocet_apply_patch`
        for (file_key, diags) in per_file_diags {
            self.last_reports
                .insert(file_key, AiJsonReport::from_diagnostics(diags));
        }

        // Repeat-error guardrail (RFC-0002 §3): detect same `(file, code, line)` twice in a row
        let current_errors: HashSet<(String, String, usize)> = report
            .diagnostics
            .iter()
            .filter_map(|d| {
                let sp = d.spans.first()?;
                Some((sp.file.clone(), d.code.clone(), sp.line))
            })
            .collect();

        if current_errors
            .iter()
            .any(|sig| self.previous_errors.contains(sig))
        {
            report.escalation_recommended = Some(true);
        }
        self.previous_errors = current_errors;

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

        // Re-validate immediately
        let checked = check_virtual_file(&self.db, vfile);
        let recheck_report = AiJsonReport::from_diagnostics(checked.diagnostics);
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

            let checked = check_virtual_file(&self.db, vfile);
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
            let run = avocet_codegen_cranelift::run_tests(&source, &mir, args.filter.as_deref())?;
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
            }
        ]
    })
}
