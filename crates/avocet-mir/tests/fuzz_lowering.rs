use avocet_diag::SourceFile;
use proptest::prelude::*;

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 512,
        failure_persistence: None,
        .. ProptestConfig::default()
    })]

    #[test]
    fn scalar_contracts_and_mutable_arguments_lower_without_panicking(
        limit in -64i64..64,
        input in -64i64..64,
        operator in prop::sample::select(vec!["+", "-", "*"]),
        call in prop::sample::select(vec!["update(a, b)", "update(a, a)", "update(a, 1)"]),
    ) {
        let source = SourceFile::new(
            "fuzz_lowering.avo",
            format!(
                "fn update(x: mut i64, y: mut i64) -> i64
    requires x >= {limit}
    ensures result == x
{{
    x = x {operator} y
    return x
}}
pub fn main() {{
    let mut a = {input}
    let mut b = 1
    print({call})
}}"
            ),
        );
        let parsed = avocet_parser::parse(&source);
        prop_assert!(!parsed.has_errors(), "{:?}", parsed.diagnostics);
        let hir = avocet_hir::lower_and_check(&source, &parsed.program);
        prop_assert!(hir.diagnostics.is_empty(), "{:?}", hir.diagnostics);
        let diagnostics = avocet_mir::lower_and_check(&source, &hir.program).diagnostics;
        let expected = match call {
            "update(a, a)" => Some("E2041"),
            "update(a, 1)" => Some("E2042"),
            _ => None,
        };
        prop_assert_eq!(diagnostics.first().map(|diag| diag.code.as_str()), expected);
        let report = avocet_diag::AiJsonReport::from_diagnostics(diagnostics);
        prop_assert!(report.to_json_value().is_ok());
    }
}
