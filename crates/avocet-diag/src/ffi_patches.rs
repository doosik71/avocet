//! RFC-0004 FFI safety diagnostics and deterministic AST patches:
//!
//! - `E6010 (ffi_view_escape)`: an `ffi.View<T>` escapes via return / struct field →
//!   `.to_owned()` copy patch (`safe_auto_apply: true`).
//! - `E6022 (ffi_unchecked_null)`: a nullable C pointer (`ffi.Ptr<T>?`) is used unchecked →
//!   `?? return <fallback>` guard patch.
//! - `W6030 (ffi_missing_defer)`: a C resource creator (`*_open`, `*_create`, `malloc`) or an
//!   `ffi.pin` guard is not released through `defer` → `defer ...` insertion patch.

use crate::ai_json::{Diagnostic, Patch, SpanRole};
use crate::code::ErrorCode;
use crate::span::{ByteSpan, SourceFile};

/// Wraps `raw` in parentheses unless it is a plain postfix chain (`a.b(c)[d]`), so a method
/// suffix such as `.to_owned()` binds to the whole expression.
fn postfix_safe(raw: &str) -> String {
    let mut depth = 0i32;
    let mut needs_parens = false;
    for c in raw.chars() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            c if depth == 0 && (c.is_whitespace() || "+-*/%?<>=!|&".contains(c)) => {
                needs_parens = true;
            }
            _ => {}
        }
    }
    if needs_parens {
        format!("({raw})")
    } else {
        raw.to_string()
    }
}

/// Builds an `E6010` diagnostic. When `to_owned_span` is given, the patch rewrites that
/// expression to `<expr>.to_owned()` and is marked `safe_auto_apply` (the copy is always
/// semantically correct: it only moves the bytes into the Avocet heap).
pub fn build_ffi_view_escape(
    source: &SourceFile,
    message: impl Into<String>,
    primary_span: ByteSpan,
    primary_label: impl Into<String>,
    secondary: Option<(ByteSpan, String)>,
    to_owned_span: Option<ByteSpan>,
) -> Diagnostic {
    let mut builder =
        Diagnostic::builder(ErrorCode::E6010, message).with_span(source.diagnostic_span(
            primary_span,
            SpanRole::Primary,
            Some(primary_label.into()),
            true,
        ));
    if let Some((span, label)) = secondary {
        builder = builder.with_span(source.diagnostic_span(
            span,
            SpanRole::Secondary,
            Some(label),
            false,
        ));
    }

    let raw = to_owned_span
        .map(|s| source.slice(s).trim().to_string())
        .unwrap_or_default();
    let patch = match to_owned_span {
        Some(span) if !raw.is_empty() => Patch {
            patch_id: "p1".to_string(),
            title: "Copy the foreign view into Avocet memory with '.to_owned()'".to_string(),
            strategy: "convert_to_owned".to_string(),
            confidence: 0.96,
            safe_auto_apply: true,
            hint: Some(
                "'ffi.View<T>' borrows memory owned by C/Python and is only valid inside the current scope (RFC-0004 rule 3).".to_string(),
            ),
            edits: vec![source.text_edit(span, format!("{}.to_owned()", postfix_safe(&raw)))],
        },
        _ => Patch {
            patch_id: "p1".to_string(),
            title: "Store or return the owned type 'T' instead of 'ffi.View<T>'".to_string(),
            strategy: "use_owned_value".to_string(),
            confidence: 0.88,
            safe_auto_apply: false,
            hint: Some(
                "Replace 'ffi.View<T>' with 'T' in the declaration and call '.to_owned()' where the view is created.".to_string(),
            ),
            edits: Vec::new(),
        },
    };
    builder.with_patch(patch).build()
}

/// Fallback statement used by an `E6022` guard, chosen from the enclosing function's return
/// type (`return`, `return none`, `return Err(E.Variant)`).
#[derive(Clone, Debug, PartialEq)]
pub struct NullGuardFallback {
    /// Text appended after `??`, e.g. `return none`.
    pub return_text: String,
    /// `true` when the fallback is behavior-preserving enough for automatic application.
    pub safe_auto_apply: bool,
    pub confidence: f32,
}

/// Where the `E6022` guard is inserted.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum NullGuardSite {
    /// Append ` ?? <fallback>` right after a `let` initializer ending at this byte offset.
    AfterInitializer(usize),
    /// Wrap the unchecked use expression itself: `(<expr> ?? <fallback>)`.
    WrapUse(ByteSpan),
}

/// Builds an `E6022` diagnostic for a nullable C pointer used without a `?` / `??` check.
pub fn build_ffi_null_unchecked(
    source: &SourceFile,
    subject: &str,
    use_span: ByteSpan,
    use_label: impl Into<String>,
    decl_span: Option<ByteSpan>,
    site: NullGuardSite,
    fallback: Option<NullGuardFallback>,
) -> Diagnostic {
    let mut builder = Diagnostic::builder(
        ErrorCode::E6022,
        format!(
            "Nullable C pointer '{subject}' (type 'ffi.Ptr<T>?') is used without a null check; unwrap it with '??' or '?' first."
        ),
    )
    .with_span(source.diagnostic_span(use_span, SpanRole::Primary, Some(use_label.into()), true));
    if let Some(d) = decl_span {
        builder = builder.with_span(source.diagnostic_span(
            d,
            SpanRole::Secondary,
            Some(format!(
                "'{subject}' may be NULL: C pointer returns map to 'ffi.Ptr<T>?'"
            )),
            false,
        ));
    }

    let hint = "C functions may return NULL; Avocet maps every 'T*' result to 'ffi.Ptr<T>?' so the null path is handled explicitly (RFC-0004 §2.1).".to_string();
    let patch = match fallback {
        Some(fb) => {
            let edit = match site {
                NullGuardSite::AfterInitializer(offset) => {
                    source.text_edit(ByteSpan::point(offset), format!(" ?? {}", fb.return_text))
                }
                NullGuardSite::WrapUse(span) => {
                    let raw = source.slice(span).trim();
                    source.text_edit(span, format!("({raw} ?? {})", fb.return_text))
                }
            };
            Patch {
                patch_id: "p1".to_string(),
                title: format!("Guard the NULL case with '?? {}'", fb.return_text),
                strategy: "insert_null_guard".to_string(),
                confidence: fb.confidence,
                safe_auto_apply: fb.safe_auto_apply,
                hint: Some(hint),
                edits: vec![edit],
            }
        }
        None => Patch {
            patch_id: "p1".to_string(),
            title: "Guard the NULL case with '?? return Err(...)' or '?'".to_string(),
            strategy: "insert_null_guard".to_string(),
            confidence: 0.6,
            safe_auto_apply: false,
            hint: Some(format!(
                "{hint} Choose an error value for the NULL path that matches the function's return type."
            )),
            edits: Vec::new(),
        },
    };
    builder.with_patch(patch).build()
}

/// Builds a `W6030` warning for a native resource (or `ffi.pin` guard) acquired without a
/// matching `defer` release.
///
/// - `insert_after`: byte offset after the acquiring statement where the `defer` line goes.
/// - `defer_text`: full statement to insert (e.g. `defer ffi { sqlite.sqlite3_close(db) }`).
/// - `manual_release`: span of a non-deferred release call (skipped by early returns / `?`).
#[allow(clippy::too_many_arguments)]
pub fn build_ffi_missing_defer(
    source: &SourceFile,
    message: impl Into<String>,
    acquire_span: ByteSpan,
    acquire_label: impl Into<String>,
    insert_after: Option<usize>,
    defer_text: Option<String>,
    manual_release: Option<ByteSpan>,
    safe_auto_apply: bool,
) -> Diagnostic {
    let mut builder =
        Diagnostic::builder(ErrorCode::W6030, message).with_span(source.diagnostic_span(
            acquire_span,
            SpanRole::Primary,
            Some(acquire_label.into()),
            true,
        ));
    if let Some(span) = manual_release {
        builder = builder.with_span(source.diagnostic_span(
            span,
            SpanRole::Secondary,
            Some("released here without 'defer': early 'return' / '?' paths leak it".to_string()),
            false,
        ));
    }

    let hint = "Register the release with 'defer' right after acquiring the resource so it runs on normal return, '?' propagation, and task cancellation (RFC-0004 §4).".to_string();
    let patch = match (insert_after, defer_text) {
        (Some(offset), Some(text)) => {
            let line = source.line_col(acquire_span.start).line;
            let indent: String = source
                .line_text(line)
                .chars()
                .take_while(|c| *c == ' ' || *c == '\t')
                .collect();
            Patch {
                patch_id: "p1".to_string(),
                title: format!("Insert '{text}'"),
                strategy: "insert_defer_release".to_string(),
                confidence: if safe_auto_apply { 0.92 } else { 0.8 },
                safe_auto_apply,
                hint: Some(hint),
                edits: vec![source.text_edit(ByteSpan::point(offset), format!("\n{indent}{text}"))],
            }
        }
        _ => Patch {
            patch_id: "p1".to_string(),
            title: "Release the resource with 'defer'".to_string(),
            strategy: "insert_defer_release".to_string(),
            confidence: 0.6,
            safe_auto_apply: false,
            hint: Some(hint),
            edits: Vec::new(),
        },
    };
    builder.with_patch(patch).build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn view_escape_patch_wraps_non_postfix_expressions() {
        assert_eq!(postfix_safe("ffi.c_str_view(p)"), "ffi.c_str_view(p)");
        assert_eq!(postfix_safe("a ?? b"), "(a ?? b)");
        assert_eq!(postfix_safe("f(a + b)"), "f(a + b)");
    }

    #[test]
    fn missing_defer_patch_preserves_indentation() {
        let src = SourceFile::new("w.avo", "fn f() {\n    let p = ffi { c.malloc(8) }\n}\n");
        let start = src.content().find("c.malloc").unwrap();
        let stmt_end = src.content().find(" }\n}").unwrap() + 2;
        let d = build_ffi_missing_defer(
            &src,
            "C resource from 'malloc' is never released with 'defer'.",
            ByteSpan::new(start, start + 11),
            "acquired here",
            Some(stmt_end),
            Some("defer ffi { c.free(p) }".to_string()),
            None,
            false,
        );
        assert_eq!(d.code, "W6030");
        let edit = &d.patches[0].edits[0];
        assert_eq!(edit.replacement, "\n    defer ffi { c.free(p) }");
        assert_eq!(edit.line_start, 2);
    }
}
