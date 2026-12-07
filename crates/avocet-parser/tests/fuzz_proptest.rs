//! Property-based fuzzing suite (`proptest`) verifying zero panics across 100,000+ random
//! inputs through `avocet-lexer`, `avocet-parser`, and `avocet_parser::format_source`.

use avocet_diag::SourceFile;
use proptest::prelude::*;

const AVOCET_TOKENS: &[&str] = &[
    "pub",
    "async",
    "fn",
    "let",
    "mut",
    "const",
    "struct",
    "enum",
    "trait",
    "impl",
    "use",
    "as",
    "return",
    "if",
    "else",
    "match",
    "for",
    "in",
    "while",
    "defer",
    "requires",
    "ensures",
    "invariant",
    "old",
    "test",
    "assert",
    "and",
    "or",
    "not",
    "true",
    "false",
    "none",
    "await",
    "self",
    "Self",
    "Ok",
    "Err",
    "Some",
    "i64",
    "f64",
    "str",
    "bool",
    "x",
    "y",
    "T",
    "_",
    "0",
    "42",
    "3.14",
    "\"hi\"",
    "\"{x}\"",
    "\"{x:.2}\"",
    "\"unterminated",
    "(",
    ")",
    "{",
    "}",
    "[",
    "]",
    "<",
    ">",
    ",",
    ":",
    ".",
    "->",
    "=>",
    "?",
    "??",
    "|",
    "||",
    "=",
    "+=",
    "-=",
    "*=",
    "/=",
    "==",
    "!=",
    "<=",
    ">=",
    "+",
    "-",
    "*",
    "/",
    "%",
    ";",
    "::",
    "&&",
    "!",
    "&",
    "'a",
    "null",
    "try",
    "catch",
    "class",
    "\n",
    " ",
];

fn token_soup_strategy() -> impl Strategy<Value = String> {
    prop::collection::vec(prop::sample::select(AVOCET_TOKENS), 0..24)
        .prop_map(|parts| parts.join(" "))
}

fn structured_fragment_strategy() -> impl Strategy<Value = String> {
    let decl_kind = prop::sample::select(&[
        "fn f(x: i64) -> i64 { ",
        "pub async fn g(a: mut f64) -> Result<i64, str> { ",
        "struct S<T> { pub v: T\n invariant v >= 0 ",
        "enum E { A, B(i64), C { x: str } ",
        "trait Tr { fn m(self) -> str ",
        "impl Tr for S { fn m(self) -> str { ",
        "test \"t\" { ",
        "use a.b as c\n",
        "const K: i64 = ",
    ]);
    (decl_kind, token_soup_strategy()).prop_map(|(prefix, tail)| format!("{prefix}{tail}"))
}

fn verify_no_panic_and_fmt_idempotence(input: &str) {
    let source = SourceFile::new("fuzz.avo", input);
    let parsed = avocet_parser::parse(&source);
    let report = parsed.to_ai_json_report();
    // Serializing AI-JSON report must never panic
    let _ = report.to_json_value().expect("AI-JSON must serialize");

    // Whenever a random input happens to parse cleanly, formatter MUST be idempotent!
    if !parsed.has_errors() {
        let fmt1 = avocet_parser::format_program(&parsed.program);
        let src2 = SourceFile::new("fuzz_fmt.avo", fmt1.clone());
        let parsed2 = avocet_parser::parse(&src2);
        if !parsed2.has_errors() {
            let fmt2 = avocet_parser::format_program(&parsed2.program);
            assert_eq!(
                fmt1, fmt2,
                "formatter not idempotent on:\n{input}\n->\n{fmt1}"
            );
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 25_000,
        failure_persistence: None,
        .. ProptestConfig::default()
    })]

    #[test]
    fn fuzz_arbitrary_unicode_strings_never_panic(s in ".{0,64}") {
        verify_no_panic_and_fmt_idempotence(&s);
    }

    #[test]
    fn fuzz_ascii_punctuation_and_delimiters_never_panic(s in "[a-zA-Z0-9_ \t\r\n(){}\\[\\]<>.,:;?!&|+\\-*/%=\"'\\\\]{0,80}") {
        verify_no_panic_and_fmt_idempotence(&s);
    }

    #[test]
    fn fuzz_avocet_token_soup_never_panics(s in token_soup_strategy()) {
        verify_no_panic_and_fmt_idempotence(&s);
    }

    #[test]
    fn fuzz_structured_decl_fragments_never_panic(s in structured_fragment_strategy()) {
        verify_no_panic_and_fmt_idempotence(&s);
    }
}
