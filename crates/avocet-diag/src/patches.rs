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

/// Builds an RFC-0002 `E2041` (`aliasing_violation`) diagnostic for overlapping struct field
/// or array index paths (`p` vs `p.x`, `arr[i]` vs `arr[j]`, `self` vs `self.field`).
pub fn build_path_aliasing_violation(
    source: &SourceFile,
    first_path: &str,
    second_path: &str,
    is_dynamic_index: bool,
    first_arg_span: ByteSpan,
    second_arg_span: ByteSpan,
    callee_symbol: Option<ContextSymbol>,
) -> Diagnostic {
    let second_text = source.slice(second_arg_span).trim();
    let clone_replacement = if second_text.is_empty() {
        format!("{second_path}.clone()")
    } else {
        format!("{second_text}.clone()")
    };

    let message = if is_dynamic_index {
        format!(
            "Potentially overlapping mutable access to '{first_path}' and '{second_path}' via dynamic index in the same call."
        )
    } else if first_path == second_path {
        format!("Place '{first_path}' is passed as 'mut' more than once in the same call.")
    } else {
        format!(
            "Overlapping mutable access to '{first_path}' and '{second_path}' in the same call."
        )
    };

    let mut builder = Diagnostic::builder(ErrorCode::E2041, message)
        .with_span(source.diagnostic_span(
            second_arg_span,
            SpanRole::Primary,
            Some(format!("conflicting mutable access to '{second_path}'")),
            true,
        ))
        .with_span(source.diagnostic_span(
            first_arg_span,
            SpanRole::Conflict,
            Some(format!(
                "first mutable access to '{first_path}' occurs here"
            )),
            false,
        ));

    if let Some(sym) = callee_symbol {
        builder = builder.with_context_symbol(sym);
    }

    let hint = if is_dynamic_index {
        format!(
            "Dynamic indices in '{first_path}' and '{second_path}' may refer to the same element at runtime. Use distinct compile-time indices, split the slice, or clone one element."
        )
    } else {
        format!(
            "'{first_path}' and '{second_path}' refer to overlapping memory locations. Pass disjoint fields/variables or copy one value explicitly."
        )
    };

    builder
        .with_patch(Patch {
            patch_id: "p1".to_string(),
            title: "Use disjoint fields/indices or guard against self-aliasing".to_string(),
            strategy: "semantic_review".to_string(),
            confidence: 0.45,
            safe_auto_apply: false,
            hint: Some(hint),
            edits: Vec::new(),
        })
        .with_patch(Patch {
            patch_id: "p2".to_string(),
            title: "Split the conflicting argument into an independent copy with '.clone()'"
                .to_string(),
            strategy: "clone_value".to_string(),
            confidence: 0.82,
            safe_auto_apply: false,
            hint: None,
            edits: vec![source.text_edit(second_arg_span, clone_replacement)],
        })
        .build()
}

/// Builds an RFC-0001 / RFC-0002 `E2043` (`second_class_reference_escape`) diagnostic when
/// a reference, non-owning view, or `mut`-capturing closure attempts to escape into a struct
/// field, enum payload, or function return value.
pub fn build_reference_escape_violation(
    source: &SourceFile,
    message: impl Into<String>,
    primary_span: ByteSpan,
    primary_label: impl Into<String>,
    secondary: Option<(ByteSpan, String)>,
    suggest_to_owned: bool,
) -> Diagnostic {
    let mut builder =
        Diagnostic::builder(ErrorCode::E2043, message).with_span(source.diagnostic_span(
            primary_span,
            SpanRole::Primary,
            Some(primary_label.into()),
            true,
        ));

    if let Some((sec_span, sec_label)) = secondary {
        builder = builder.with_span(source.diagnostic_span(
            sec_span,
            SpanRole::Secondary,
            Some(sec_label),
            false,
        ));
    }

    if suggest_to_owned {
        let raw = source.slice(primary_span).trim();
        let edits = if raw.is_empty() {
            Vec::new()
        } else {
            vec![source.text_edit(primary_span, format!("{raw}.to_owned()"))]
        };
        builder = builder.with_patch(Patch {
            patch_id: "p1".to_string(),
            title: "Convert non-owning reference/view to an owned value with '.to_owned()'"
                .to_string(),
            strategy: "convert_to_owned".to_string(),
            confidence: 0.90,
            safe_auto_apply: false,
            hint: Some(
                "Avocet enforces second-class references (MVS): store or return an owned value instead of a borrowed reference or view.".to_string(),
            ),
            edits,
        });
    } else {
        builder = builder.with_patch(Patch {
            patch_id: "p1".to_string(),
            title: "Use an owned value type instead of a second-class reference".to_string(),
            strategy: "use_owned_value".to_string(),
            confidence: 0.85,
            safe_auto_apply: false,
            hint: Some(
                "References in Avocet are second-class citizens valid only at call boundaries; replace reference/view types or escaping 'mut' captures with owned values.".to_string(),
            ),
            edits: Vec::new(),
        });
    }

    builder.build()
}

/// Builds an `E2044` (`orphan_task_escape`) diagnostic when a `TaskHandle<T>` or `TaskScope`
/// attempts to escape its enclosing `task.scope(|s| ...)` boundary (structured concurrency ban
/// on orphan tasks).
pub fn build_orphan_task_violation(
    source: &SourceFile,
    message: impl Into<String>,
    primary_span: ByteSpan,
    primary_label: impl Into<String>,
    secondary: Option<(ByteSpan, String)>,
    suggest_await: bool,
) -> Diagnostic {
    let mut builder =
        Diagnostic::builder(ErrorCode::E2044, message).with_span(source.diagnostic_span(
            primary_span,
            SpanRole::Primary,
            Some(primary_label.into()),
            true,
        ));

    if let Some((sec_span, sec_label)) = secondary {
        builder = builder.with_span(source.diagnostic_span(
            sec_span,
            SpanRole::Secondary,
            Some(sec_label),
            false,
        ));
    }

    if suggest_await {
        let raw = source.slice(primary_span).trim();
        let edits = if raw.is_empty() {
            Vec::new()
        } else {
            vec![source.text_edit(primary_span, format!("await {raw}"))]
        };
        builder = builder.with_patch(Patch {
            patch_id: "p1".to_string(),
            title: "Await the task inside 'task.scope' before returning its result".to_string(),
            strategy: "await_in_scope".to_string(),
            confidence: 0.92,
            safe_auto_apply: false,
            hint: Some(
                "Structured concurrency forbids orphan tasks: await every spawned TaskHandle inside its enclosing 'task.scope(|s| ...)'.".to_string(),
            ),
            edits,
        });
    } else {
        builder = builder.with_patch(Patch {
            patch_id: "p1".to_string(),
            title: "Keep 'TaskScope' and 'TaskHandle' confined to 'task.scope(|s| ...)'".to_string(),
            strategy: "confine_task_to_scope".to_string(),
            confidence: 0.88,
            safe_auto_apply: false,
            hint: Some(
                "Spawned tasks must complete before 'task.scope' exits; do not store TaskHandle/TaskScope in structs or outer variables.".to_string(),
            ),
            edits: Vec::new(),
        });
    }

    builder.build()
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

/// Deterministic repair strategy for an `E4001` (`type_mismatch`) diagnostic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TypeMismatchFix {
    /// No deterministic conversion patch applies.
    None,
    /// Explicit numeric cast (`f64(expr)`, `i64(expr)`, ...).
    NumericCast { target_type: String },
    /// Optional value `T?` used where `T` is expected.
    UnwrapOptional {
        default_literal: Option<String>,
        can_try_propagate: bool,
    },
    /// `Result<T, E>` used where `T` is expected.
    UnwrapResult {
        default_literal: Option<String>,
        can_try_propagate: bool,
    },
    /// Plain `T` used where `Result<T, E>` is expected.
    WrapOk,
}

fn wrap_for_postfix(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().all(|ch| ch.is_alphanumeric() || ch == '_') {
        trimmed.to_string()
    } else {
        // Even whitespace-free expressions and expressions whose first and
        // last tokens are parentheses can contain top-level operators.
        format!("({trimmed})")
    }
}

#[cfg(test)]
#[test]
fn propagation_groups_compound_operands() {
    assert_eq!(wrap_for_postfix("maybe_value"), "maybe_value");
    assert_eq!(wrap_for_postfix("left??right"), "(left??right)");
    assert_eq!(wrap_for_postfix("(left) ?? (right)"), "((left) ?? (right))");
}

/// Builds an RFC-0002 `E4001` (`type_mismatch`) diagnostic with exact expected/actual types
/// and deterministic conversion/unwrapping patches when applicable.
pub fn build_type_mismatch(
    source: &SourceFile,
    context: &str,
    expected: &str,
    actual: &str,
    span: ByteSpan,
    fix: TypeMismatchFix,
) -> Diagnostic {
    let raw = source.slice(span).trim();
    let mut message =
        format!("Type mismatch in {context}: expected '{expected}', found '{actual}'.");

    match &fix {
        TypeMismatchFix::NumericCast { target_type } => {
            message.push_str(&format!(
                " Avocet forbids implicit numeric casts; convert explicitly with '{target_type}(...)'."
            ));
        }
        TypeMismatchFix::UnwrapOptional { .. } => {
            message.push_str(" Unwrap optional values with '?? <default>' or '?'.");
        }
        TypeMismatchFix::UnwrapResult { .. } => {
            message
                .push_str(" Propagate 'Result' errors with '?' or provide a fallback with '??'.");
        }
        TypeMismatchFix::WrapOk => {
            message.push_str(" Wrap the success value in 'Ok(...)'.");
        }
        TypeMismatchFix::None => {}
    }

    let mut builder =
        Diagnostic::builder(ErrorCode::E4001, message).with_span(source.diagnostic_span(
            span,
            SpanRole::Primary,
            Some(format!("expected '{expected}', found '{actual}'")),
            true,
        ));

    if !raw.is_empty() {
        let mut next_id = 1usize;
        let mut add_patch = |b: crate::DiagnosticBuilder,
                             title: String,
                             strategy: &str,
                             confidence: f32,
                             safe_auto_apply: bool,
                             hint: Option<String>,
                             replacement: String| {
            let pid = format!("p{next_id}");
            next_id += 1;
            b.with_patch(Patch {
                patch_id: pid,
                title,
                strategy: strategy.to_string(),
                confidence,
                safe_auto_apply,
                hint,
                edits: vec![source.text_edit(span, replacement)],
            })
        };

        match fix {
            TypeMismatchFix::NumericCast { target_type } => {
                let replacement = format!("{target_type}({raw})");
                builder = add_patch(
                    builder,
                    format!("Convert '{actual}' to '{target_type}' using '{target_type}(...)'"),
                    "explicit_numeric_cast",
                    0.96,
                    true,
                    None,
                    replacement,
                );
            }
            TypeMismatchFix::UnwrapOptional {
                default_literal,
                can_try_propagate,
            } => {
                if can_try_propagate {
                    let target = wrap_for_postfix(raw);
                    builder = add_patch(
                        builder,
                        format!("Propagate 'none' with '?' ('{target}?')"),
                        "propagate_try",
                        0.92,
                        true,
                        None,
                        format!("{target}?"),
                    );
                }
                if let Some(def) = default_literal {
                    builder = add_patch(
                        builder,
                        format!("Provide a default fallback with '?? {def}'"),
                        "coalesce_default",
                        0.82,
                        false,
                        Some(format!(
                            "Verify that '{def}' is the right fallback value when '{raw}' is 'none'."
                        )),
                        format!("{raw} ?? {def}"),
                    );
                }
            }
            TypeMismatchFix::UnwrapResult {
                default_literal,
                can_try_propagate,
            } => {
                if can_try_propagate {
                    let target = wrap_for_postfix(raw);
                    builder = add_patch(
                        builder,
                        format!("Propagate error with '?' ('{target}?')"),
                        "propagate_try",
                        0.95,
                        true,
                        None,
                        format!("{target}?"),
                    );
                }
                if let Some(def) = default_literal {
                    builder = add_patch(
                        builder,
                        format!("Provide a fallback value with '?? {def}'"),
                        "coalesce_default",
                        0.78,
                        false,
                        Some(format!(
                            "Using '?? {def}' discards the error payload when '{raw}' is 'Err'."
                        )),
                        format!("{raw} ?? {def}"),
                    );
                }
            }
            TypeMismatchFix::WrapOk => {
                builder = add_patch(
                    builder,
                    format!("Wrap value in 'Ok(...)' ('Ok({raw})')"),
                    "wrap_ok",
                    0.95,
                    true,
                    None,
                    format!("Ok({raw})"),
                );
            }
            TypeMismatchFix::None => {}
        }
    }

    builder.build()
}

/// A single missing pattern arm to insert in a `non_exhaustive_match` (`E4012`) auto-fix patch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MissingMatchArm {
    pub pattern: String,
    pub body: String,
}

/// Builds an RFC-0002 `E4012` (`non_exhaustive_match`) diagnostic with a deterministic
/// `safe_auto_apply: true` patch that inserts all missing `match` arms before the closing `}`.
pub fn build_non_exhaustive_match(
    source: &SourceFile,
    scrutinee_ty: &str,
    match_span: ByteSpan,
    missing_arms: &[MissingMatchArm],
) -> Diagnostic {
    let missing_names: Vec<&str> = missing_arms.iter().map(|a| a.pattern.as_str()).collect();
    let missing_list = missing_names.join(", ");

    let mut builder = Diagnostic::builder(
        ErrorCode::E4012,
        format!(
            "Non-exhaustive 'match' on type '{scrutinee_ty}'; missing pattern(s): {missing_list}."
        ),
    )
    .with_span(source.diagnostic_span(
        match_span,
        SpanRole::Primary,
        Some(format!("missing pattern(s): {missing_list}")),
        true,
    ));

    if !missing_arms.is_empty() && match_span.end > match_span.start {
        let close_brace_pos = match_span.end.saturating_sub(1);
        let close_lc = source.line_col(close_brace_pos);
        let close_line = source.line_text(close_lc.line);
        let base_indent: String = close_line
            .chars()
            .take_while(|c| c.is_whitespace())
            .collect();
        let arm_indent = format!("{base_indent}    ");

        // Determine whether closing `}` is on its own line or inline with previous content.
        let prefix_before_brace: String = close_line
            .chars()
            .take(close_lc.col.saturating_sub(1))
            .collect();
        let mut insertion = String::new();
        if !prefix_before_brace.trim().is_empty() {
            insertion.push('\n');
        }
        for arm in missing_arms {
            insertion.push_str(&format!("{arm_indent}{} => {}\n", arm.pattern, arm.body));
        }

        let insert_offset = if prefix_before_brace.trim().is_empty() {
            // Insert at column 1 of the closing `}` line so indentation stays clean.
            close_brace_pos.saturating_sub(base_indent.len())
        } else {
            insertion.push_str(&base_indent);
            close_brace_pos
        };

        builder = builder.with_patch(Patch {
            patch_id: "p1".to_string(),
            title: format!("Add missing match arm(s): {missing_list}"),
            strategy: "insert_missing_match_arms".to_string(),
            confidence: 0.96,
            safe_auto_apply: true,
            hint: Some(format!(
                "Inserts placeholder arm(s) for {missing_list} to satisfy exhaustive matching."
            )),
            edits: vec![source.text_edit(ByteSpan::point(insert_offset), insertion)],
        });
    }

    builder.build()
}

/// Builds an RFC-0002 `W4013` (`unreachable_match_arm`) warning for a dead/redundant match arm.
pub fn build_unreachable_match_arm(
    source: &SourceFile,
    arm_span: ByteSpan,
    covered_by_span: ByteSpan,
    pattern_desc: &str,
) -> Diagnostic {
    Diagnostic::builder(
        ErrorCode::W4013,
        format!("Unreachable match arm '{pattern_desc}'; already covered by an earlier arm."),
    )
    .with_span(source.diagnostic_span(
        arm_span,
        SpanRole::Primary,
        Some("this arm can never be reached".to_string()),
        true,
    ))
    .with_span(source.diagnostic_span(
        covered_by_span,
        SpanRole::Secondary,
        Some("already covered here".to_string()),
        false,
    ))
    .with_patch(Patch {
        patch_id: "p1".to_string(),
        title: format!("Remove unreachable match arm '{pattern_desc}'"),
        strategy: "remove_unreachable_arm".to_string(),
        confidence: 0.90,
        safe_auto_apply: false,
        hint: Some(
            "Check whether this arm should be moved above the catch-all arm or deleted."
                .to_string(),
        ),
        edits: vec![source.text_edit(arm_span, "")],
    })
    .build()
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

/// Builds an `E3014` (`invariant_violated`) diagnostic: a struct `invariant` was false after the
/// value was constructed (`phase == "construct"`) or mutated (`"field_assign"`, `"exit"`).
pub fn build_invariant_violation(
    source: &SourceFile,
    type_name: &str,
    invariant_text: &str,
    invariant_span: ByteSpan,
    site_span: Option<ByteSpan>,
    phase: &str,
) -> Diagnostic {
    let cond = invariant_text
        .strip_prefix("invariant")
        .map(str::trim)
        .unwrap_or(invariant_text);
    let when = match phase {
        "construct" => "when the value was constructed",
        "field_assign" => "after a field assignment",
        _ => "after a mutating method returned",
    };
    let mut builder = Diagnostic::builder(
        ErrorCode::E3014,
        format!("Invariant '{cond}' of '{type_name}' failed {when}."),
    );
    if let Some(site) = site_span {
        builder = builder.with_span(source.diagnostic_span(
            site,
            SpanRole::Primary,
            Some(format!("this leaves '{type_name}' violating '{cond}'")),
            true,
        ));
        builder = builder.with_span(source.diagnostic_span(
            invariant_span,
            SpanRole::Secondary,
            Some("invariant defined here".to_string()),
            false,
        ));
    } else {
        builder = builder.with_span(source.diagnostic_span(
            invariant_span,
            SpanRole::Primary,
            Some("invariant evaluated to false".to_string()),
            true,
        ));
    }
    builder.build()
}

/// Builds an `E3020` (`division_by_zero`) diagnostic for an integer `/` or `%` whose divisor
/// was zero at run time.
pub fn build_division_by_zero(source: &SourceFile, op_span: ByteSpan) -> Diagnostic {
    Diagnostic::builder(ErrorCode::E3020, "Integer division by zero.".to_string())
        .with_span(source.diagnostic_span(
            op_span,
            SpanRole::Primary,
            Some("the divisor is zero here".to_string()),
            true,
        ))
        .build()
}

/// Builds an `E3021` (`integer_overflow`) diagnostic for arithmetic on a sized integer type
/// (`u8`, `i32`, …) or a conversion to one (`u8(n)`) whose value does not fit the declared
/// width; `op_span` covers the operation.
pub fn build_integer_overflow(source: &SourceFile, op_span: ByteSpan, ty: &str) -> Diagnostic {
    Diagnostic::builder(
        ErrorCode::E3021,
        format!("Integer overflow: the value does not fit in '{ty}'."),
    )
    .with_span(source.diagnostic_span(
        op_span,
        SpanRole::Primary,
        Some(format!("this value is outside the range of '{ty}'")),
        true,
    ))
    .build()
}

/// Builds an RFC-0002 `W9001` (`contract_weakened`) guardrail warning when an agent attempts
/// to delete or weaken an existing `requires`, `ensures`, or `invariant` clause.
///
/// Includes a deterministic `restore_contract` patch (`p1`) alongside an explicit
/// `request_user_approval` advisory patch (`p2`).
#[allow(clippy::too_many_arguments)]
pub fn build_contract_weakened_warning(
    source: &SourceFile,
    primary_span: ByteSpan,
    edit_span: ByteSpan,
    symbol_name: &str,
    original_clause: &str,
    weakened_clause: Option<&str>,
    restore_replacement: &str,
    context_symbol: Option<ContextSymbol>,
) -> Diagnostic {
    let (message, label, patch_title) = match weakened_clause {
        Some(new_clause) => (
            format!(
                "Contract clause '{original_clause}' on '{symbol_name}' was weakened to '{new_clause}'; explicit user approval is required."
            ),
            format!("weakened from '{original_clause}'"),
            format!("Restore original contract '{original_clause}'"),
        ),
        None => (
            format!(
                "Contract clause '{original_clause}' on '{symbol_name}' was deleted; explicit user approval is required."
            ),
            format!("missing baseline contract '{original_clause}'"),
            format!("Restore deleted contract '{original_clause}'"),
        ),
    };

    let mut builder = Diagnostic::builder(ErrorCode::W9001, message)
        .with_span(source.diagnostic_span(primary_span, SpanRole::Primary, Some(label), true));

    if let Some(ctx) = context_symbol {
        builder = builder.with_context_symbol(ctx);
    }

    builder
        .with_patch(Patch {
            patch_id: "p1".to_string(),
            title: patch_title,
            strategy: "restore_contract".to_string(),
            confidence: 0.98,
            safe_auto_apply: true,
            hint: Some(format!(
                "Restores '{original_clause}' so '{symbol_name}' preserves its verified specification."
            )),
            edits: vec![source.text_edit(edit_span, restore_replacement)],
        })
        .with_patch(Patch {
            patch_id: "p2".to_string(),
            title: "Request explicit user approval before modifying contract".to_string(),
            strategy: "request_user_approval".to_string(),
            confidence: 0.50,
            safe_auto_apply: false,
            hint: Some(
                "Do not delete or weaken contracts to make errors pass. Ask the user to approve the specification change or fix the caller/body."
                    .to_string(),
            ),
            edits: Vec::new(),
        })
        .build()
}
