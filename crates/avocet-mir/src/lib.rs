//! Avocet Mid-Level Intermediate Representation (MIR) and MVS static safety checks
//! (`E2041` exclusive mutable access and `E2042` immutability violation).

pub mod aliasing;
pub mod async_lower;
pub mod cfg;
mod cfg_builder;
pub mod codegen_support;
pub mod escape;
pub mod fbip;
pub mod ffi_safety;
pub mod incremental;
pub mod inline;
pub mod kernel_safety;
pub mod mir;
mod mvs;
pub mod perceus;
pub mod promote;

use avocet_diag::{AiJsonReport, Diagnostic, Severity, SourceFile};
use avocet_hir::HirProgram;

pub use aliasing::*;
pub use async_lower::{
    AsyncFrameField, AsyncState, AsyncStateMachine, SuspendPoint, TaskScopeSite,
    run_async_and_task_scope_pass, ty_contains_task_capability,
};
pub use cfg::*;
pub use escape::{
    MAX_STACK_LIST_ELEMS, RELEASE_MAX_STACK_LIST_ELEMS, run_escape_analysis_pass,
    run_escape_analysis_pass_with_limit,
};
pub use fbip::run_fbip_and_elision_pass;
pub use ffi_safety::run_ffi_safety_pass;
pub use incremental::{
    CheckedMirModule, FnMirFingerprint, FnMirLoc, MirIncrementalStats,
    compute_program_fingerprints, hash_mir_fn, lower_module_mir, mir_incremental_stats,
    reset_mir_incremental_stats,
};
pub use inline::{InliningStats, MAX_INLINE_EXPR_NODES, MAX_INLINE_STMTS, run_hot_inlining_pass};
pub use kernel_safety::{is_device_scalar, run_kernel_safety_pass};
pub use mir::*;
pub use perceus::{needs_rc, run_perceus_pass};
pub use promote::{
    PromoteFieldStep, PromoteFnSpec, PromoteTypeKind, PromoteVariantStep, PromotedCapture,
    SpawnBoundaryPromotion, promote_fn_name_for_ty, run_atomic_promotion_pass,
};

/// Output of lowering typed HIR into MIR and verifying MVS memory safety rules.
#[derive(Clone, Debug)]
pub struct MirResult {
    pub program: MirProgram,
    pub diagnostics: Vec<Diagnostic>,
}

impl MirResult {
    pub fn has_errors(&self) -> bool {
        self.diagnostics
            .iter()
            .any(|d| d.severity == Severity::Error)
    }

    pub fn to_ai_json_report(&self) -> AiJsonReport {
        AiJsonReport::from_diagnostics(self.diagnostics.clone())
    }
}

/// Lowers typed HIR to MIR and runs MVS exclusive mutable access (`E2041`)
/// and immutability (`E2042`) checks.
pub fn lower_and_check(source: &SourceFile, hir: &HirProgram) -> MirResult {
    let mut builder = mvs::MirBuilder::new(source, hir);
    let mut program = builder.lower_and_verify(hir);
    inline::run_hot_inlining_pass(source, &mut program, true);
    async_lower::run_async_and_task_scope_pass(source, &mut program, &mut builder.diagnostics);
    ffi_safety::run_ffi_safety_pass(source, &program, &mut builder.diagnostics);
    kernel_safety::run_kernel_safety_pass(source, &program, &mut builder.diagnostics);
    perceus::run_perceus_pass(&mut program);
    fbip::run_fbip_and_elision_pass(&mut program);
    promote::run_atomic_promotion_pass(&mut program);
    escape::run_escape_analysis_pass(&mut program);
    MirResult {
        program,
        diagnostics: builder.diagnostics,
    }
}

/// [`lower_and_check`] plus `E4017` (`not_yet_compiled`) for constructs that type-check but that
/// code generation does not implement yet (map literals, closure and function values).
///
/// Front ends that go on to run or build the program (`avocet check`/`test`/`run`/`build`, MCP,
/// LSP) use this, so a program they accept also compiles. Analyses of check-only programs keep
/// using [`lower_and_check`].
pub fn lower_and_check_for_codegen(source: &SourceFile, hir: &HirProgram) -> MirResult {
    let mut result = lower_and_check(source, hir);
    codegen_support::run_codegen_support_pass(source, &result.program, &mut result.diagnostics);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use avocet_diag::SpanRole;

    #[test]
    fn detects_e2041_aliasing_with_primary_conflict_and_clone_patch() {
        let src = SourceFile::new(
            "bank_alias.avo",
            r#"pub fn transfer(from: mut i64, to: mut i64, amount: i64) -> i64
    requires amount > 0
    requires from >= amount
{
    from -= amount
    to += amount
    return to
}

test "aliasing" {
    let mut acc = 1000
    let _r = transfer(acc, acc, 300)
}
"#,
        );
        let parsed = avocet_parser::parse(&src);
        assert!(parsed.diagnostics.is_empty());
        let hir = avocet_hir::lower_and_check(&src, &parsed.program);
        assert!(hir.diagnostics.is_empty());

        let mir = lower_and_check(&src, &hir.program);
        assert_eq!(mir.diagnostics.len(), 1);
        let diag = &mir.diagnostics[0];
        assert_eq!(diag.code, "E2041");
        assert_eq!(diag.category, "aliasing_violation");
        assert_eq!(diag.spans.len(), 2);
        assert_eq!(diag.spans[0].role, SpanRole::Primary);
        assert_eq!(diag.spans[1].role, SpanRole::Conflict);
        assert_eq!(diag.context_symbols.len(), 1);
        assert_eq!(diag.context_symbols[0].name, "transfer");
        assert_eq!(diag.patches.len(), 2);
        assert_eq!(diag.patches[1].strategy, "clone_value");
        assert_eq!(diag.patches[1].edits[0].replacement, "acc.clone()");
    }
}
