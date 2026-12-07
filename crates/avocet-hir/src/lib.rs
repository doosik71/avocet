//! Avocet High-Level Intermediate Representation (HIR), symbol table, and static type checking.

pub mod hir;
mod lower;
pub mod ty;

use avocet_diag::{AiJsonReport, Diagnostic, Severity, SourceFile};
use avocet_parser::Program;

pub use hir::*;
pub use ty::Ty;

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
    let mut lowerer = lower::Lowerer::new(source);
    let program = lowerer.lower_program(ast);
    HirResult {
        program,
        diagnostics: lowerer.diagnostics,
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
}
