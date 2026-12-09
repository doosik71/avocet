//! Avocet diagnostics, source span mapping, and AI-JSON v1.0 schema serialization.

pub mod ai_json;
pub mod code;
pub mod ffi_patches;
pub mod kernel_patches;
pub mod patches;
pub mod span;

pub use ai_json::{
    AI_JSON_SCHEMA_VERSION, AiJsonReport, ContextSymbol, Diagnostic, DiagnosticBuilder,
    DiagnosticSpan, Patch, ReportStatus, Severity, SpanRole, Summary, TextEdit, validate_v1_schema,
};
pub use code::ErrorCode;
pub use ffi_patches::{
    NullGuardFallback, NullGuardSite, build_ffi_missing_defer, build_ffi_null_unchecked,
    build_ffi_view_escape,
};
pub use kernel_patches::{KernelFix, build_dynamic_rc_in_kernel};
pub use patches::{
    ImmutableBindingPatchSite, MissingMatchArm, TypeMismatchFix, build_aliasing_violation,
    build_assertion_violation, build_contract_weakened_warning, build_division_by_zero,
    build_immutability_violation, build_integer_overflow, build_invariant_violation,
    build_non_exhaustive_match, build_orphan_task_violation, build_path_aliasing_violation,
    build_postcondition_violation, build_precondition_violation, build_reference_escape_violation,
    build_type_mismatch, build_unreachable_match_arm,
};
pub use span::{ByteSpan, LineCol, SourceFile};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_file_maps_utf8_and_crlf_positions() {
        let src = SourceFile::new("demo.avo", "let 한글 = 1\r\nlet x = 2\n");
        let pos_eq = src.content().find('=').unwrap();
        assert_eq!(src.line_col(pos_eq), LineCol { line: 1, col: 8 });
        assert_eq!(src.line_text(1), "let 한글 = 1");

        let pos_x = src.content().find('x').unwrap();
        assert_eq!(src.line_col(pos_x), LineCol { line: 2, col: 5 });
        assert_eq!(src.line_text(2), "let x = 2");
    }

    #[test]
    fn ai_json_report_matches_v1_schema() {
        let src = SourceFile::new("test.avo", "let x = 10;");
        let semi_span = ByteSpan::new(10, 11);
        let diag = Diagnostic::builder(
            ErrorCode::E1010,
            "Semicolons are forbidden in Avocet; remove ';'.",
        )
        .with_span(src.diagnostic_span(
            semi_span,
            SpanRole::Primary,
            Some("unexpected ';'".to_string()),
            true,
        ))
        .with_patch(Patch {
            patch_id: "p1".to_string(),
            title: "Remove trailing semicolon".to_string(),
            strategy: "remove_token".to_string(),
            confidence: 0.99,
            safe_auto_apply: true,
            hint: None,
            edits: vec![src.text_edit(semi_span, "")],
        })
        .build();

        let report = AiJsonReport::from_diagnostics(vec![diag]);
        assert_eq!(report.status, ReportStatus::Error);
        assert_eq!(report.summary.errors, 1);
        assert_eq!(report.summary.auto_fixable, 1);

        let value = report.to_json_value().unwrap();
        assert_eq!(validate_v1_schema(&value), Ok(()));
    }

    #[test]
    fn embedded_ai_json_v1_schema_file_is_valid_json() {
        let raw = include_str!("../../../docs/spec/ai-json-v1.0.schema.json");
        let schema: serde_json::Value = serde_json::from_str(raw).unwrap();
        assert_eq!(
            schema["properties"]["schema_version"]["const"],
            AI_JSON_SCHEMA_VERSION
        );
    }
}
