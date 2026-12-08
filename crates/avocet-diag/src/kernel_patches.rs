//! RFC-0003 §4.3 GPU kernel safety diagnostics (`E5010: dynamic_rc_in_kernel`).
//!
//! A `std.par.*` closure is outlined into a GPU kernel (`gpu.module`) or a SIMD loop body, so it
//! must stay inside the *device-safe subset*: scalar arithmetic over numeric list elements and
//! captured scalars. Heap allocation (strings, lists, structs), Perceus RC traffic on captured
//! heap values, host system calls (`print`), foreign calls, indirect closure calls, and nested
//! parallel calls are rejected at compile time with a deterministic repair patch.

use crate::ai_json::{Diagnostic, Patch, SpanRole};
use crate::code::ErrorCode;
use crate::span::{ByteSpan, SourceFile};

/// What makes a kernel expression unsafe on the device, and the repair the patch proposes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KernelFix {
    /// A scalar read through a captured heap value (`cfg.scale`, `xs.len`): hoist it into a
    /// scalar `let` before the statement that launches the kernel (`safe_auto_apply`).
    HoistScalarCapture {
        /// Byte offset of the first character of the statement containing the `std.par` call.
        stmt_start: usize,
        /// Span of the scalar read inside the kernel (`cfg.scale`).
        read_span: ByteSpan,
        /// Fresh binding name for the hoisted scalar (`cfg_scale`).
        binding: String,
    },
    /// A captured heap value used as a whole (no scalar projection to hoist).
    CapturedHeapValue,
    /// String literal / interpolation / formatting inside the kernel.
    StringFormatting,
    /// List, map, struct, tuple, enum payload, or closure construction inside the kernel.
    HeapAllocation,
    /// The kernel's element type is not numeric (`std.par.map` over `[str]`, `[User]`, ...).
    NonNumericElements,
    /// Host system call (`print`) or a foreign C / Python call.
    HostCall,
    /// Indirect call through a closure value, or a nested `std.par.*` call.
    IndirectCall,
    /// A call to a user function whose body is not device-safe (secondary span points at it).
    UnsafeCallee,
}

/// Builds an `E5010` diagnostic.
///
/// `kernel_span` is the closure passed to `std.par.*` (secondary span); `callee_site` points at
/// the offending construct inside a called user function, when the violation is transitive.
#[allow(clippy::too_many_arguments)]
pub fn build_dynamic_rc_in_kernel(
    source: &SourceFile,
    message: impl Into<String>,
    primary_span: ByteSpan,
    primary_label: impl Into<String>,
    kernel_span: ByteSpan,
    callee_site: Option<(ByteSpan, String)>,
    fix: KernelFix,
) -> Diagnostic {
    let mut builder =
        Diagnostic::builder(ErrorCode::E5010, message).with_span(source.diagnostic_span(
            primary_span,
            SpanRole::Primary,
            Some(primary_label.into()),
            true,
        ));
    builder = builder.with_span(source.diagnostic_span(
        kernel_span,
        SpanRole::Secondary,
        Some("parallel kernel outlined to GPU / SIMD code".to_string()),
        false,
    ));
    if let Some((span, label)) = callee_site {
        builder = builder.with_span(source.diagnostic_span(
            span,
            SpanRole::Secondary,
            Some(label),
            false,
        ));
    }
    builder.with_patch(kernel_patch(source, fix)).build()
}

fn kernel_patch(source: &SourceFile, fix: KernelFix) -> Patch {
    let hint_only = |title: &str, strategy: &str, hint: &str| Patch {
        patch_id: "p1".to_string(),
        title: title.to_string(),
        strategy: strategy.to_string(),
        confidence: 0.8,
        safe_auto_apply: false,
        hint: Some(hint.to_string()),
        edits: Vec::new(),
    };
    match fix {
        KernelFix::HoistScalarCapture {
            stmt_start,
            read_span,
            binding,
        } => {
            let read = source.slice(read_span).trim().to_string();
            let line = source.line_col(stmt_start).line;
            let indent: String = source
                .line_text(line)
                .chars()
                .take_while(|c| *c == ' ' || *c == '\t')
                .collect();
            Patch {
                patch_id: "p1".to_string(),
                title: format!("Hoist '{read}' into a scalar 'let {binding}' before the parallel call"),
                strategy: "hoist_scalar_capture".to_string(),
                confidence: 0.95,
                safe_auto_apply: true,
                hint: Some(
                    "Kernels may capture scalars only: reading the value once on the host keeps the heap object (and its reference count) out of the device code.".to_string(),
                ),
                edits: vec![
                    source.text_edit(
                        ByteSpan::point(stmt_start),
                        format!("let {binding} = {read}\n{indent}"),
                    ),
                    source.text_edit(read_span, binding),
                ],
            }
        }
        KernelFix::CapturedHeapValue => hint_only(
            "Capture only scalar values in the kernel",
            "capture_scalars_only",
            "Read the scalar fields you need into 'let' bindings before the 'std.par' call; heap values (lists, strings, structs) stay on the host.",
        ),
        KernelFix::StringFormatting => hint_only(
            "Move string formatting out of the parallel kernel",
            "move_formatting_out_of_kernel",
            "Compute the numeric results with 'std.par.*', then format them sequentially: 'for v in results { lines.push(\"{v}\") }'.",
        ),
        KernelFix::HeapAllocation => hint_only(
            "Keep the kernel body scalar",
            "keep_kernel_scalar",
            "A kernel returns one scalar per element; build lists, structs, or tuples from the results after the parallel call.",
        ),
        KernelFix::NonNumericElements => hint_only(
            "Use a sequential loop for non-numeric lists",
            "use_sequential_loop",
            "'std.par.*' runs on numeric lists ('[f32]', '[f64]', '[i32]', '[i64]', ...); process lists of strings or structs with a 'for' loop or 'task.scope'.",
        ),
        KernelFix::HostCall => hint_only(
            "Remove host calls from the kernel",
            "remove_host_call",
            "GPU threads cannot call the host ('print', C, or Python); collect the results and perform the side effect after the parallel call.",
        ),
        KernelFix::IndirectCall => hint_only(
            "Inline the computation into the kernel closure",
            "inline_kernel_computation",
            "Kernels cannot call closure values or launch nested parallel work; write the arithmetic directly in the 'std.par' closure.",
        ),
        KernelFix::UnsafeCallee => hint_only(
            "Make the called function scalar-only, or inline its arithmetic",
            "make_callee_device_safe",
            "Functions called from a kernel follow the same device-safe subset: scalar parameters, scalar results, and no heap allocation.",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hoist_patch_inserts_let_with_statement_indentation() {
        let src =
            "fn f(c: Cfg, xs: [f32]) -> [f32] {\n    return std.par.map(xs, |x| x * c.scale)\n}\n";
        let source = SourceFile::new("t.avo", src.to_string());
        let stmt = src.find("return").unwrap();
        let read = src.find("c.scale").unwrap();
        let d = build_dynamic_rc_in_kernel(
            &source,
            "msg",
            ByteSpan::new(read, read + 7),
            "label",
            ByteSpan::new(read - 12, read + 7),
            None,
            KernelFix::HoistScalarCapture {
                stmt_start: stmt,
                read_span: ByteSpan::new(read, read + 7),
                binding: "c_scale".to_string(),
            },
        );
        let p = &d.patches[0];
        assert!(p.safe_auto_apply);
        assert_eq!(p.edits[0].replacement, "let c_scale = c.scale\n    ");
        assert_eq!(p.edits[1].replacement, "c_scale");
    }
}
