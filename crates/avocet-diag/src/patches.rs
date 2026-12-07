//! Deterministic AST-backed diagnostic & patch builders for semantic/MVS errors.

use crate::ai_json::{ContextSymbol, Diagnostic, Patch, SpanRole};
use crate::code::ErrorCode;
use crate::span::{ByteSpan, SourceFile};

/// Builds an RFC-0002 `E2041` (`aliasing_violation`) diagnostic with `primary` + `conflict`
/// spans, callee `context_symbols`, and semantic review + `.clone()` patches.
pub fn build_aliasing_violation(
    source: &SourceFile,
    var_name: &str,
    first_arg_span: ByteSpan,
    second_arg_span: ByteSpan,
    callee_symbol: Option<ContextSymbol>,
) -> Diagnostic {
    let second_text = source.slice(second_arg_span).trim();
    let clone_replacement = if second_text.is_empty() {
        format!("{var_name}.clone()")
    } else {
        format!("{second_text}.clone()")
    };

    let mut builder = Diagnostic::builder(
        ErrorCode::E2041,
        format!("Variable '{var_name}' is passed as 'mut' more than once in the same call."),
    )
    .with_span(source.diagnostic_span(
        second_arg_span,
        SpanRole::Primary,
        Some(format!("second mutable access to '{var_name}'")),
        true,
    ))
    .with_span(source.diagnostic_span(
        first_arg_span,
        SpanRole::Conflict,
        Some(format!("first mutable access to '{var_name}' occurs here")),
        false,
    ));

    if let Some(sym) = callee_symbol {
        builder = builder.with_context_symbol(sym);
    }

    builder
        .with_patch(Patch {
            patch_id: "p1".to_string(),
            title: "Use a distinct target variable or add a self-aliasing guard".to_string(),
            strategy: "semantic_review".to_string(),
            confidence: 0.45,
            safe_auto_apply: false,
            hint: Some(format!(
                "Passing '{var_name}' to multiple 'mut' parameters in the same call is likely a logic bug. Check whether the second argument should be a different variable."
            )),
            edits: Vec::new(),
        })
        .with_patch(Patch {
            patch_id: "p2".to_string(),
            title: "Split the second argument into an independent copy with '.clone()'".to_string(),
            strategy: "clone_value".to_string(),
            confidence: 0.85,
            safe_auto_apply: false,
            hint: None,
            edits: vec![source.text_edit(second_arg_span, clone_replacement)],
        })
        .build()
}

/// Describes how an immutable binding was declared so `E2042` can emit an exact AST patch.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ImmutableBindingPatchSite {
    /// Local `let x = ...`; stores the byte offset immediately after `let ` where `"mut "` can be inserted.
    LetInsertMutAt(usize),
    /// Function parameter `x: T`; stores the byte offset immediately before `T` where `"mut "` can be inserted.
    ParamInsertMutAt(usize),
    /// Compile-time `const` or non-place expression; cannot be made mutable automatically.
    NotPatchable,
}

/// Builds an RFC-0002 `E2042` (`immutability_violation`) diagnostic with declaration span
/// and a deterministic `mut` modifier patch when applicable.
pub fn build_immutability_violation(
    source: &SourceFile,
    var_name: &str,
    mutation_span: ByteSpan,
    mutation_label: impl Into<String>,
    decl_span: Option<ByteSpan>,
    patch_site: ImmutableBindingPatchSite,
    callee_symbol: Option<ContextSymbol>,
) -> Diagnostic {
    let message = match patch_site {
        ImmutableBindingPatchSite::NotPatchable => {
            format!("Cannot mutate immutable binding or value '{var_name}'.")
        }
        _ => format!(
            "Cannot mutate immutable variable '{var_name}'; declare it with 'mut' to allow modification."
        ),
    };

    let mut builder =
        Diagnostic::builder(ErrorCode::E2042, message).with_span(source.diagnostic_span(
            mutation_span,
            SpanRole::Primary,
            Some(mutation_label.into()),
            true,
        ));

    if let Some(dspan) = decl_span {
        builder = builder.with_span(source.diagnostic_span(
            dspan,
            SpanRole::Secondary,
            Some(format!("'{var_name}' is declared immutable here")),
            false,
        ));
    }

    if let Some(sym) = callee_symbol {
        builder = builder.with_context_symbol(sym);
    }

    match patch_site {
        ImmutableBindingPatchSite::LetInsertMutAt(offset) => {
            builder = builder.with_patch(Patch {
                patch_id: "p1".to_string(),
                title: format!("Make local binding '{var_name}' mutable ('let mut {var_name}')"),
                strategy: "add_mut_modifier".to_string(),
                confidence: 0.94,
                safe_auto_apply: true,
                hint: None,
                edits: vec![source.text_edit(ByteSpan::point(offset), "mut ")],
            });
        }
        ImmutableBindingPatchSite::ParamInsertMutAt(offset) => {
            builder = builder.with_patch(Patch {
                patch_id: "p1".to_string(),
                title: format!("Mark parameter '{var_name}' as mutable ('{var_name}: mut ...')"),
                strategy: "add_mut_param".to_string(),
                confidence: 0.88,
                safe_auto_apply: false,
                hint: Some(format!(
                    "Changing parameter '{var_name}' to 'mut' mutates the caller's variable in place."
                )),
                edits: vec![source.text_edit(ByteSpan::point(offset), "mut ")],
            });
        }
        ImmutableBindingPatchSite::NotPatchable => {}
    }

    builder.build()
}

/// Builds an RFC-0002 `E3012` (`contract_unmet`) diagnostic for a runtime `requires` violation.
pub fn build_precondition_violation(
    source: &SourceFile,
    fn_name: &str,
    contract_text: &str,
    contract_span: ByteSpan,
    call_site_span: Option<ByteSpan>,
    callee_symbol: ContextSymbol,
) -> Diagnostic {
    let cond_expr = contract_text
        .strip_prefix("requires")
        .map(str::trim)
        .unwrap_or(contract_text);

    let mut builder = Diagnostic::builder(
        ErrorCode::E3012,
        format!("Precondition '{cond_expr}' failed for call to '{fn_name}'."),
    );

    if let Some(call_span) = call_site_span {
        builder = builder
            .with_span(source.diagnostic_span(
                call_span,
                SpanRole::Primary,
                Some(format!("call to '{fn_name}' violated '{contract_text}'")),
                true,
            ))
            .with_span(source.diagnostic_span(
                contract_span,
                SpanRole::Secondary,
                Some("precondition defined here".to_string()),
                false,
            ));

        let call_pos = source.line_col(call_span.start);
        let line_text = source.line_text(call_pos.line);
        let indent: String = line_text
            .chars()
            .take_while(|c| c.is_whitespace())
            .collect();
        builder = builder.with_patch(Patch {
            patch_id: "p1".to_string(),
            title: format!("Guard call to '{fn_name}' so '{cond_expr}' holds"),
            strategy: "insert_guard".to_string(),
            confidence: 0.92,
            safe_auto_apply: true,
            hint: Some(format!(
                "Ensure '{cond_expr}' is satisfied before calling '{fn_name}'."
            )),
            edits: vec![crate::ai_json::TextEdit {
                file: source.name().to_string(),
                line_start: call_pos.line,
                col_start: 1,
                line_end: call_pos.line,
                col_end: 1,
                replacement: format!("{indent}assert {cond_expr}\n"),
            }],
        });
    } else {
        builder = builder.with_span(source.diagnostic_span(
            contract_span,
            SpanRole::Primary,
            Some(format!("precondition '{cond_expr}' evaluated to false")),
            true,
        ));
    }

    builder.with_context_symbol(callee_symbol).build()
}

/// Builds an RFC-0002 `E3013` (`postcondition_failed`) diagnostic for a runtime `ensures` violation.
pub fn build_postcondition_violation(
    source: &SourceFile,
    fn_name: &str,
    contract_text: &str,
    contract_span: ByteSpan,
    fn_span: ByteSpan,
    fn_symbol: ContextSymbol,
) -> Diagnostic {
    let cond_expr = contract_text
        .strip_prefix("ensures")
        .map(str::trim)
        .unwrap_or(contract_text);

    Diagnostic::builder(
        ErrorCode::E3013,
        format!("Postcondition '{cond_expr}' failed upon returning from '{fn_name}'."),
    )
    .with_span(source.diagnostic_span(
        contract_span,
        SpanRole::Primary,
        Some(format!("postcondition '{cond_expr}' evaluated to false")),
        true,
    ))
    .with_span(source.diagnostic_span(
        fn_span,
        SpanRole::Secondary,
        Some(format!("in function '{fn_name}'")),
        false,
    ))
    .with_context_symbol(fn_symbol)
    .with_patch(Patch {
        patch_id: "p1".to_string(),
        title: format!("Fix implementation of '{fn_name}' to satisfy '{cond_expr}'"),
        strategy: "fix_implementation".to_string(),
        confidence: 0.70,
        safe_auto_apply: false,
        hint: Some(format!(
            "Update the body of '{fn_name}' so '{cond_expr}' holds on return. Do not delete or weaken the 'ensures' clause (W9001)."
        )),
        edits: Vec::new(),
    })
    .build()
}

/// Builds an RFC-0002 `E3099` (`assertion_failed`) diagnostic for a failed inline `assert`.
pub fn build_assertion_violation(
    source: &SourceFile,
    test_name: &str,
    assert_span: ByteSpan,
    message: Option<&str>,
) -> Diagnostic {
    let snippet = source.slice(assert_span).trim();
    let msg = match message {
        Some(m) => format!("Assertion failed in test \"{test_name}\": {m} ({snippet})."),
        None => format!("Assertion failed in test \"{test_name}\": {snippet}."),
    };
    Diagnostic::builder(ErrorCode::E3099, msg)
        .with_span(source.diagnostic_span(
            assert_span,
            SpanRole::Primary,
            Some("assertion evaluated to false".to_string()),
            true,
        ))
        .build()
}
