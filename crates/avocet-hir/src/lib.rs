//! Avocet High-Level Intermediate Representation (HIR), symbol table, and static type checking.

pub mod exhaustiveness;
pub mod hir;
pub mod incremental;
pub mod index;
pub mod infer;
mod lower;
pub mod modules;
pub mod ty;

use std::collections::HashMap;

use avocet_diag::{AiJsonReport, ByteSpan, Diagnostic, Severity, SourceFile};
use avocet_parser::Program;

pub use hir::*;
pub use incremental::{
    CheckedHirModule, HirIncrementalStats, ModuleInterface, ParsedModule, ProjectDeps,
    SourceModule, check_module_hir, hir_incremental_stats, module_export, module_interface,
    parse_module, reset_hir_incremental_stats,
};
pub use index::{
    CallGraphEdge, DepEdgeKind, IndexedImport, IndexedSymbol, ModuleApiIndex, ModuleIndex,
    ProjectApiIndex, ProjectSymbolIndex, SliceContextResponse, SlicedSymbolSummary, SymbolKind,
    SymbolMember, SymbolQueryMatch, SymbolQueryResponse, UsageSite, build_module_index,
    estimate_tokens, module_name_from_path,
};
pub use modules::{ExportedMethod, ModuleExport, ModuleRegistry, ProjectHirResult};
pub use ty::{Ty, int_literal_value};

/// A resolved source reference and the declaration it denotes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Definition {
    pub reference: ByteSpan,
    /// `None` denotes the current source file.
    pub module: Option<String>,
    pub declaration: ByteSpan,
}

/// Records the declarations selected by the type checker. Registry exports must retain spans.
pub fn resolve_definitions(
    source: &SourceFile,
    ast: &Program,
    registry: Option<&ModuleRegistry>,
) -> Vec<Definition> {
    let mut lowerer = lower::Lowerer::new(source, registry);
    lowerer.enable_definitions(ast);
    lowerer.lower_program(ast);
    lowerer.definitions.unwrap_or_default()
}

/// Output of lowering an AST `Program` into typed HIR.
#[derive(Clone, Debug)]
pub struct HirResult {
    pub program: HirProgram,
    pub diagnostics: Vec<Diagnostic>,
}

impl HirResult {
    pub fn has_errors(&self) -> bool {
        self.diagnostics
            .iter()
            .any(|d| d.severity == Severity::Error)
    }

    pub fn to_ai_json_report(&self) -> AiJsonReport {
        AiJsonReport::from_diagnostics(self.diagnostics.clone())
    }
}

/// Builds the module symbol table, checks function-boundary types, and infers local variable types.
pub fn lower_and_check(source: &SourceFile, ast: &Program) -> HirResult {
    let mut lowerer = lower::Lowerer::new(source, None);
    let program = lowerer.lower_program(ast);
    HirResult {
        program,
        diagnostics: lowerer.diagnostics,
    }
}

/// Like [`lower_and_check`], but resolves `use c "header.h"` imports against extra C include
/// directories (searched after the importing file's own directory and before
/// `AVOCET_C_INCLUDE_PATH`).
pub fn lower_and_check_with_c_includes(
    source: &SourceFile,
    ast: &Program,
    c_include_dirs: &[std::path::PathBuf],
) -> HirResult {
    let mut lowerer = lower::Lowerer::new(source, None);
    lowerer.set_c_include_dirs(c_include_dirs.to_vec());
    let program = lowerer.lower_program(ast);
    HirResult {
        program,
        diagnostics: lowerer.diagnostics,
    }
}

/// Lowers and checks a single module against a registry of imported modules.
pub fn lower_with_registry(
    source: &SourceFile,
    ast: &Program,
    registry: &ModuleRegistry,
) -> HirResult {
    let mut lowerer = lower::Lowerer::new(source, Some(registry));
    let program = lowerer.lower_program(ast);
    HirResult {
        program,
        diagnostics: lowerer.diagnostics,
    }
}

/// Lowers and type-checks a multi-file Avocet project in dependency order.
///
/// Each entry is `(module_path, source_file, parsed_program)` where `module_path` uses dot
/// notation matching `use` statements (e.g. `"geometry.temp"` or `"temp"`).
pub fn lower_project(modules: &[(String, &SourceFile, &Program)]) -> ProjectHirResult {
    let order = modules::toposort_module_indices(modules);
    let mut registry = ModuleRegistry::new();
    let mut lowered_modules = HashMap::with_capacity(modules.len());
    let mut diagnostics = Vec::new();

    for idx in order {
        let (mod_path, source, ast) = &modules[idx];
        let res = lower_with_registry(source, ast, &registry);
        diagnostics.extend(res.diagnostics);
        let export = ModuleExport::from_hir(mod_path.clone(), &res.program);
        registry.register(export);
        lowered_modules.insert(mod_path.clone(), res.program);
    }

    ProjectHirResult {
        modules: lowered_modules,
        registry,
        diagnostics,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typechecks_bank_ok_and_infers_locals() {
        let src = SourceFile::new(
            "bank_ok.avo",
            r#"
pub fn withdraw(balance: mut i64, amount: i64) -> i64
    requires amount > 0
    requires balance >= amount
    ensures  balance == old(balance) - amount
    ensures  result == balance
{
    balance -= amount
    return balance
}

test "withdraw updates balance" {
    let mut b = 1000
    assert withdraw(b, 400) == 600
    assert b == 600
}
"#,
        );
        let parsed = avocet_parser::parse(&src);
        assert!(parsed.diagnostics.is_empty());

        let hir = lower_and_check(&src, &parsed.program);
        assert!(hir.diagnostics.is_empty(), "{:?}", hir.diagnostics);
        assert_eq!(hir.program.functions.len(), 1);
        assert_eq!(hir.program.tests.len(), 1);
        assert_eq!(hir.program.tests[0].locals[0].ty, Ty::I64);
    }

    #[test]
    fn rejects_implicit_numeric_cast_and_type_mismatch() {
        let src = SourceFile::new(
            "mismatch.avo",
            r#"
fn bad(x: i64, y: f64) -> f64 {
    let z: i64 = true
    return x + y
}
"#,
        );
        let parsed = avocet_parser::parse(&src);
        let hir = lower_and_check(&src, &parsed.program);
        let codes: Vec<&str> = hir.diagnostics.iter().map(|d| d.code.as_str()).collect();
        assert!(codes.contains(&"E4001"), "expected E4001, got {codes:?}");
    }

    #[test]
    fn rejects_equality_on_types_without_value_equality() {
        let src = SourceFile::new(
            "eq_unsupported.avo",
            r#"
struct Point {
    x: i64
    y: i64
}

enum Color {
    Red
    Blue
}

fn bad(
    a: Point,
    b: Point,
    c1: Color,
    c2: Color,
    t1: (i64, i64),
    t2: (i64, i64),
    op1: Point?,
    op2: Point?,
    r1: Result<Point, str>,
    m1: {str: i64},
    m2: {str: i64},
    f1: fn(i64) -> i64,
    f2: fn(i64) -> i64,
    ps1: [Point],
    ps2: [Point],
    nested1: [[i64]],
    nested2: [[i64]],
) -> bool {
    let _s_eq = a == b
    let _s_ne = a != b
    let _e_eq = c1 == c2
    let _t_eq = t1 == t2
    let _o_eq = op1 == op2
    let _r_eq = r1 == Ok(a)
    let _r_rhs = Err("err") == Ok(a)
    let _m_eq = m1 == m2
    let _f_eq = f1 == f2
    let _ps_eq = ps1 == ps2
    let _n_eq = nested1 == nested2
    return _s_eq
}
"#,
        );
        let parsed = avocet_parser::parse(&src);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let hir = lower_and_check(&src, &parsed.program);
        assert_eq!(
            hir.diagnostics.len(),
            11,
            "expected 11 E4001 errors, got:\n{:#?}",
            hir.diagnostics
        );
        assert!(
            hir.diagnostics.iter().all(|d| d.code.as_str() == "E4001"),
            "expected only E4001 diagnostics, got {:?}",
            hir.diagnostics
        );
    }

    #[test]
    fn reports_unknown_fields_on_lists_maps_and_strings() {
        let source = SourceFile::new(
            "collection_fields.avo",
            r#"
fn check_fields(items: [i64], entries: {str: i64}, text: str) {
    assert items.len == items.len()
    assert entries.len == 0
    assert text.len == 0
    assert [1, 2, 3].invalid_symbol == 3
    assert entries.invalid_symbol == 0
    assert text.invalid_symbol == 0
}
"#,
        );
        let parsed = avocet_parser::parse(&source);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let hir = lower_and_check(&source, &parsed.program);
        assert_eq!(hir.diagnostics.len(), 3, "{:?}", hir.diagnostics);
        for diagnostic in &hir.diagnostics {
            assert_eq!(diagnostic.code.as_str(), "E4008");
            assert!(
                diagnostic
                    .message
                    .starts_with("Unknown field 'invalid_symbol'")
            );
        }
    }

    #[test]
    fn allows_value_equality_and_none_comparisons() {
        let src = SourceFile::new(
            "eq_allowed.avo",
            r#"
use std.time

struct Point {
    x: i64
    y: i64
}

enum Color {
    Red
    Blue
}

fn ok(
    op: Point?,
    oc: Color?,
    ot: (i64, i64)?,
    oi: i64?,
    r: Result<i64, str>,
    xs: [i64],
    ys: [i64],
    ss1: [str],
    ss2: [str],
    d1: time.Duration,
    d2: time.Duration,
    id1: std.arena.Id<Point>,
    id2: std.arena.Id<Point>,
) -> bool {
    let _a = op == none
    let _b = op != none
    let _c = none == oc
    let _d = none != ot
    let _e = oi == Some(1)
    let _f = r == Ok(1)
    let _g = Ok(1) == Ok(1)
    let _h = xs == ys
    let _i = ss1 != ss2
    let _j = d1 == d2
    let _k = id1 == id2
    let _l = 1 == 1 and "a" != "b" and true == false
    return _a
}
"#,
        );
        let parsed = avocet_parser::parse(&src);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let hir = lower_and_check(&src, &parsed.program);
        assert!(
            hir.diagnostics.is_empty(),
            "expected zero diagnostics, got:\n{:#?}",
            hir.diagnostics
        );
    }
}
