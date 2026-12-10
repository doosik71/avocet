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
pub mod monomorph;
mod mvs;
pub mod perceus;
pub mod promote;
mod task_outline;
pub mod uniqueness;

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
pub use ffi_safety::{run_ffi_safety_pass, visit_block_exprs, visit_block_stmts};
pub use incremental::{
    CheckedMirModule, FnMirFingerprint, FnMirLoc, MirIncrementalStats,
    compute_program_fingerprints, hash_mir_fn, lower_module_mir, mir_incremental_stats,
    reset_mir_incremental_stats,
};
pub use inline::{InliningStats, MAX_INLINE_EXPR_NODES, MAX_INLINE_STMTS, run_hot_inlining_pass};
pub use kernel_safety::{is_device_scalar, run_kernel_safety_pass};
pub use mir::*;
pub use monomorph::monomorphize_program;
pub use perceus::{needs_rc, run_perceus_pass};
pub use promote::{
    PromoteFieldStep, PromoteFnSpec, PromoteTypeKind, PromoteVariantStep, PromotedCapture,
    SpawnBoundaryPromotion, promote_fn_name_for_ty, run_atomic_promotion_pass,
};
pub use uniqueness::run_make_unique_pass;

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
    lower_with_imports(source, hir, &std::collections::HashMap::new(), false)
}

fn lower_with_imports(
    source: &SourceFile,
    hir: &HirProgram,
    imported_modes: &std::collections::HashMap<String, Vec<ParamOwnership>>,
    for_codegen: bool,
) -> MirResult {
    let mut builder = mvs::MirBuilder::new(source, hir);
    let mut program = builder.lower_and_verify(hir);
    inline::run_hot_inlining_pass(source, &mut program, true);
    async_lower::run_async_and_task_scope_pass(source, &mut program, &mut builder.diagnostics);
    ffi_safety::run_ffi_safety_pass(source, &program, &mut builder.diagnostics);
    kernel_safety::run_kernel_safety_pass(source, &program, &mut builder.diagnostics);
    monomorphize_with_cfgs(source, &mut program);
    if for_codegen {
        let outlined = task_outline::outline_tasks(&mut program);
        if outlined
            || program
                .functions
                .iter()
                .chain(program.impls.iter().flat_map(|imp| &imp.methods))
                .any(|f| f.sig.is_async)
        {
            rebuild_cfgs(source, &mut program, true);
        }
    }
    perceus::run_perceus_with_imports(&mut program, imported_modes);
    program.owned_imports = imported_modes
        .iter()
        .filter(|(_, modes)| modes.contains(&ParamOwnership::Owned))
        .map(|(name, _)| name.clone())
        .collect();
    fbip::run_fbip_with_imports(&mut program, imported_modes);
    promote::run_atomic_promotion_pass(&mut program);
    escape::run_escape_analysis_pass(&mut program);
    uniqueness::run_make_unique_pass(&mut program);
    MirResult {
        program,
        diagnostics: builder.diagnostics,
    }
}

/// Specializes generic calls, then rebuilds every CFG body from its tree body so callers name
/// the specializations and each specialization is analysed with its concrete types.
/// Programs without generic calls are left untouched.
fn monomorphize_with_cfgs(source: &SourceFile, program: &mut MirProgram) {
    let before = program.functions.len();
    let mono = monomorph::monomorphize_program(program);
    if mono.functions.len() == before {
        return;
    }
    *program = mono;
    rebuild_cfgs(source, program, false);
}

fn rebuild_cfgs(source: &SourceFile, program: &mut MirProgram, native_tasks: bool) {
    let fn_sigs: Vec<avocet_hir::FnSig> = program.functions.iter().map(|f| f.sig.clone()).collect();
    let mut ctx = cfg_builder::CfgLoweringContext::new(
        source,
        &fn_sigs,
        &program.structs,
        &program.enums,
        (&program.imported_structs, &program.imported_enums),
    );
    ctx.native_tasks = native_tasks;
    for f in &mut program.functions {
        let name = f.cfg.name.clone();
        f.cfg = ctx.build_fn_cfg(name, &f.sig, &f.locals, &f.contracts, &f.body);
    }
    for imp in &mut program.impls {
        for m in &mut imp.methods {
            let name = m.cfg.name.clone();
            m.cfg = ctx.build_fn_cfg(name, &m.sig, &m.locals, &m.contracts, &m.body);
        }
    }
    for t in &mut program.tests {
        t.cfg = ctx.build_test_cfg(&t.name, &t.locals, &t.body);
    }
}

/// [`lower_and_check`] plus `E4017` (`not_yet_compiled`) for constructs that type-check but that
/// code generation does not implement yet (map literals, closure and function values).
///
/// Front ends that go on to run or build the program (`avocet check`/`test`/`run`/`build`, MCP,
/// LSP) use this, so a program they accept also compiles. Analyses of check-only programs keep
/// using [`lower_and_check`].
pub fn lower_and_check_for_codegen(source: &SourceFile, hir: &HirProgram) -> MirResult {
    lower_module_for_codegen(source, hir, &std::collections::HashMap::new())
}

/// Lowers a module after its dependencies have inferred the argument modes of their exports.
pub fn lower_module_for_codegen(
    source: &SourceFile,
    hir: &HirProgram,
    imported_modes: &std::collections::HashMap<String, Vec<ParamOwnership>>,
) -> MirResult {
    let mut result = lower_with_imports(source, hir, imported_modes, true);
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
