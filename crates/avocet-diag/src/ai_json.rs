use std::fmt::Write;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::code::ErrorCode;

/// AI-JSON schema version defined by RFC-0002.
pub const AI_JSON_SCHEMA_VERSION: &str = "1.0";

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReportStatus {
    Ok,
    Error,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SpanRole {
    Primary,
    Conflict,
    Secondary,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub errors: usize,
    pub warnings: usize,
    pub auto_fixable: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticSpan {
    pub role: SpanRole,
    pub file: String,
    pub line: usize,
    pub col_start: usize,
    pub col_end: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextSymbol {
    pub name: String,
    pub signature: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contracts: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextEdit {
    pub file: String,
    pub line_start: usize,
    pub col_start: usize,
    pub line_end: usize,
    pub col_end: usize,
    pub replacement: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Patch {
    pub patch_id: String,
    pub title: String,
    pub strategy: String,
    pub confidence: f32,
    pub safe_auto_apply: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edits: Vec<TextEdit>,
}

impl Patch {
    /// Guidance for a change that needs human review and has no source edits.
    pub fn review_unsupported_operation(title: &str, hint: &str) -> Self {
        Self {
            patch_id: String::new(),
            title: title.into(),
            strategy: "review_unsupported_operation".into(),
            confidence: 0.8,
            safe_auto_apply: false,
            hint: Some(hint.into()),
            edits: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub id: String,
    pub code: String,
    pub severity: Severity,
    pub category: String,
    pub message: String,
    pub spans: Vec<DiagnosticSpan>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_symbols: Vec<ContextSymbol>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub patches: Vec<Patch>,
}

impl Diagnostic {
    pub fn builder(code: ErrorCode, message: impl Into<String>) -> DiagnosticBuilder {
        DiagnosticBuilder {
            code,
            severity: code.severity(),
            category: code.category().to_string(),
            message: message.into(),
            spans: Vec::new(),
            context_symbols: Vec::new(),
            patches: Vec::new(),
        }
    }

    pub fn is_auto_fixable(&self) -> bool {
        self.patches.iter().any(|p| !p.edits.is_empty())
    }
}

/// Ergonomic builder for constructing RFC-0002 diagnostics.
pub struct DiagnosticBuilder {
    code: ErrorCode,
    severity: Severity,
    category: String,
    message: String,
    spans: Vec<DiagnosticSpan>,
    context_symbols: Vec<ContextSymbol>,
    patches: Vec<Patch>,
}

impl DiagnosticBuilder {
    pub fn with_category(mut self, category: impl Into<String>) -> Self {
        self.category = category.into();
        self
    }

    pub fn with_span(mut self, span: DiagnosticSpan) -> Self {
        self.spans.push(span);
        self
    }

    pub fn with_context_symbol(mut self, symbol: ContextSymbol) -> Self {
        self.context_symbols.push(symbol);
        self
    }

    pub fn with_patch(mut self, mut patch: Patch) -> Self {
        if patch.patch_id.is_empty() {
            patch.patch_id = format!("p{}", self.patches.len() + 1);
        }
        self.patches.push(patch);
        self
    }

    pub fn build(self) -> Diagnostic {
        Diagnostic {
            id: String::new(),
            code: self.code.as_str().to_string(),
            severity: self.severity,
            category: self.category,
            message: self.message,
            spans: self.spans,
            context_symbols: self.context_symbols,
            patches: self.patches,
        }
    }
}

/// Top-level AI-JSON v1.0 response object (`--error-format=ai-json`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AiJsonReport {
    pub schema_version: String,
    pub status: ReportStatus,
    pub summary: Summary,
    pub diagnostics: Vec<Diagnostic>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub escalation_recommended: Option<bool>,
}

impl AiJsonReport {
    pub fn from_diagnostics(mut diagnostics: Vec<Diagnostic>) -> Self {
        fn sort_key(d: &Diagnostic) -> (&str, usize, usize) {
            d.spans
                .first()
                .map(|s| (s.file.as_str(), s.line, s.col_start))
                .unwrap_or(("", 0, 0))
        }
        diagnostics.sort_by(|a, b| sort_key(a).cmp(&sort_key(b)));

        let mut errors = 0;
        let mut warnings = 0;
        let mut auto_fixable = 0;

        for (idx, diag) in diagnostics.iter_mut().enumerate() {
            if diag.id.is_empty() {
                diag.id = format!("diag_{:02}", idx + 1);
            }
            match diag.severity {
                Severity::Error => errors += 1,
                Severity::Warning => warnings += 1,
            }
            if diag.is_auto_fixable() {
                auto_fixable += 1;
            }
        }

        let status = if errors > 0 {
            ReportStatus::Error
        } else {
            ReportStatus::Ok
        };

        Self {
            schema_version: AI_JSON_SCHEMA_VERSION.to_string(),
            status,
            summary: Summary {
                errors,
                warnings,
                auto_fixable,
            },
            diagnostics,
            escalation_recommended: None,
        }
    }

    pub fn to_json_pretty(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    pub fn to_json_value(&self) -> Result<Value, serde_json::Error> {
        serde_json::to_value(self)
    }

    /// Formats the diagnostics into a concise human-readable terminal report.
    pub fn format_human(&self) -> String {
        if self.diagnostics.is_empty() {
            return "ok: 0 errors, 0 warnings".to_string();
        }
        let mut out = String::new();
        for diag in &self.diagnostics {
            let sev = match diag.severity {
                Severity::Error => "error",
                Severity::Warning => "warning",
            };
            let _ = writeln!(out, "{sev}[{}]: {}", diag.code, diag.message);
            for span in &diag.spans {
                let _ = writeln!(out, "  --> {}:{}:{}", span.file, span.line, span.col_start);
                if let Some(snippet) = &span.snippet {
                    let _ = writeln!(out, "   | {snippet}");
                }
                if let Some(label) = &span.label {
                    let _ = writeln!(out, "   = {label}");
                }
            }
            for patch in &diag.patches {
                let _ = writeln!(
                    out,
                    "  help ({}, auto={}): {}",
                    patch.patch_id, patch.safe_auto_apply, patch.title
                );
            }
        }
        let _ = write!(
            out,
            "summary: {} error(s), {} warning(s), {} auto-fixable",
            self.summary.errors, self.summary.warnings, self.summary.auto_fixable
        );
        out
    }
}

/// Validates that a JSON value conforms strictly to AI-JSON v1.0 schema (RFC-0002).
pub fn validate_v1_schema(value: &Value) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    let Some(obj) = value.as_object() else {
        return Err(vec!["root must be a JSON object".to_string()]);
    };

    match obj.get("schema_version").and_then(Value::as_str) {
        Some("1.0") => {}
        _ => errors.push("schema_version must be \"1.0\"".to_string()),
    }

    match obj.get("status").and_then(Value::as_str) {
        Some("ok" | "error") => {}
        _ => errors.push("status must be \"ok\" or \"error\"".to_string()),
    }

    match obj.get("summary").and_then(Value::as_object) {
        Some(summary) => {
            for field in ["errors", "warnings", "auto_fixable"] {
                if summary.get(field).and_then(Value::as_u64).is_none() {
                    errors.push(format!("summary.{field} must be a non-negative integer"));
                }
            }
        }
        None => errors.push("summary must be an object".to_string()),
    }

    match obj.get("diagnostics").and_then(Value::as_array) {
        Some(diags) => {
            for (i, diag) in diags.iter().enumerate() {
                validate_diagnostic(diag, i, &mut errors);
            }
        }
        None => errors.push("diagnostics must be an array".to_string()),
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn validate_diagnostic(value: &Value, idx: usize, errors: &mut Vec<String>) {
    let prefix = format!("diagnostics[{idx}]");
    let Some(obj) = value.as_object() else {
        errors.push(format!("{prefix} must be an object"));
        return;
    };
    for field in ["id", "code", "category", "message"] {
        if obj
            .get(field)
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            errors.push(format!("{prefix}.{field} must be a non-empty string"));
        }
    }
    match obj.get("severity").and_then(Value::as_str) {
        Some("error" | "warning") => {}
        _ => errors.push(format!(
            "{prefix}.severity must be \"error\" or \"warning\""
        )),
    }
    match obj.get("spans").and_then(Value::as_array) {
        Some(spans) if !spans.is_empty() => {
            for (j, span) in spans.iter().enumerate() {
                let sp = format!("{prefix}.spans[{j}]");
                let Some(sobj) = span.as_object() else {
                    errors.push(format!("{sp} must be an object"));
                    continue;
                };
                match sobj.get("role").and_then(Value::as_str) {
                    Some("primary" | "conflict" | "secondary") => {}
                    _ => errors.push(format!(
                        "{sp}.role must be \"primary\", \"conflict\", or \"secondary\""
                    )),
                }
                if sobj.get("file").and_then(Value::as_str).is_none() {
                    errors.push(format!("{sp}.file must be a string"));
                }
                for num_field in ["line", "col_start", "col_end"] {
                    if sobj
                        .get(num_field)
                        .and_then(Value::as_u64)
                        .is_none_or(|n| n == 0)
                    {
                        errors.push(format!("{sp}.{num_field} must be a 1-based integer"));
                    }
                }
            }
        }
        _ => errors.push(format!("{prefix}.spans must be a non-empty array")),
    }

    if let Some(patches) = obj.get("patches") {
        match patches.as_array() {
            Some(list) => {
                for (j, patch) in list.iter().enumerate() {
                    let pp = format!("{prefix}.patches[{j}]");
                    let Some(pobj) = patch.as_object() else {
                        errors.push(format!("{pp} must be an object"));
                        continue;
                    };
                    for field in ["patch_id", "title", "strategy"] {
                        if pobj.get(field).and_then(Value::as_str).is_none() {
                            errors.push(format!("{pp}.{field} must be a string"));
                        }
                    }
                    if pobj.get("confidence").and_then(Value::as_f64).is_none() {
                        errors.push(format!("{pp}.confidence must be a number"));
                    }
                    if pobj
                        .get("safe_auto_apply")
                        .and_then(Value::as_bool)
                        .is_none()
                    {
                        errors.push(format!("{pp}.safe_auto_apply must be a boolean"));
                    }
                }
            }
            None => errors.push(format!("{prefix}.patches must be an array")),
        }
    }
}
