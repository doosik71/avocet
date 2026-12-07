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
