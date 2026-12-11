//! Error-recovering recursive descent & Pratt parser for Avocet (`.avo`).

pub mod ast;
pub mod fmt;
mod parser;

use avocet_diag::{AiJsonReport, Diagnostic, SourceFile};

pub use ast::*;
pub use fmt::{format_program, format_source};
pub use parser::foreign_default_alias;

/// Output of lexing and parsing an Avocet source file.
#[derive(Clone, Debug)]
pub struct ParseResult {
    pub program: Program,
    pub diagnostics: Vec<Diagnostic>,
}

impl ParseResult {
    pub fn has_errors(&self) -> bool {
        self.diagnostics
            .iter()
            .any(|d| d.severity == avocet_diag::Severity::Error)
    }

    pub fn to_ai_json_report(&self) -> AiJsonReport {
        AiJsonReport::from_diagnostics(self.diagnostics.clone())
    }
}

/// Lexes and parses an Avocet source file without panicking on syntax errors.
pub fn parse(source: &SourceFile) -> ParseResult {
    let lexed = avocet_lexer::lex(source);
    let mut parser = parser::Parser::new(source, lexed.tokens, lexed.diagnostics);
    let program = parser.parse_program();
    ParseResult {
        program,
        diagnostics: parser.diagnostics,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_withdraw_with_contracts_and_test() {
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
        let parsed = parse(&src);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        assert_eq!(parsed.program.items.len(), 2);
        match &parsed.program.items[0] {
            Item::Fn(f) => {
                assert!(f.is_pub);
                assert_eq!(f.name.name, "withdraw");
                assert_eq!(f.params.len(), 2);
                assert!(f.params[0].is_mut);
                assert_eq!(f.contracts.len(), 4);
                assert_eq!(f.contracts[0].raw_text, "requires amount > 0");
                assert_eq!(
                    f.contracts[2].raw_text,
                    "ensures  balance == old(balance) - amount"
                );
            }
            other => panic!("expected Fn, got {other:?}"),
        }
    }

    #[test]
    fn parses_and_formats_extern_function_signatures() {
        let source = SourceFile::new(
            "stdlib/std/fs.avo",
            "pub extern fn read_text(path: str) -> Result<str, str>\n    ensures result.is_ok\n\nextern async fn read_text_async(path: str) -> Result<str, str>\n",
        );
        let parsed = parse(&source);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        assert_eq!(parsed.program.items.len(), 2);
        match &parsed.program.items[0] {
            Item::ExternFn(function) => {
                assert!(function.is_pub);
                assert_eq!(function.signature.name.name, "read_text");
                assert_eq!(function.signature.contracts.len(), 1);
            }
            other => panic!("expected ExternFn, got {other:?}"),
        }
        let formatted = format_source(&source).unwrap();
        assert!(formatted.contains("pub extern fn read_text(path: str) -> Result<str, str>"));
        assert!(
            formatted.contains("extern async fn read_text_async(path: str) -> Result<str, str>")
        );
        assert_eq!(
            format_source(&SourceFile::new("formatted.avo", formatted.clone())).unwrap(),
            formatted
        );
    }

    #[test]
    fn recovers_without_panicking_on_broken_input() {
        let src = SourceFile::new(
            "broken.avo",
            "fn f(x) { let y = 1 && 2; if a || !b { return null } ",
        );
        let parsed = parse(&src);
        assert!(parsed.has_errors());
        let report = parsed.to_ai_json_report();
        let json = report.to_json_value().unwrap();
        assert_eq!(avocet_diag::validate_v1_schema(&json), Ok(()));
    }
}
