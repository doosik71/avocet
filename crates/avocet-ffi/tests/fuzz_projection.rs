use std::path::PathBuf;

use avocet_ffi::{parse_c_header, parse_py_stub};
use proptest::prelude::*;

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 512,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn bounded_foreign_declarations_project_without_panicking(
        fragment in r#"[a-zA-Z0-9_ \t\n(){}\[\],.:=*'"]{0,120}"#,
        prefix in prop::sample::select(vec!["typedef ", "struct S { ", "int f(", "#define N "]),
    ) {
        let _ = parse_c_header(&format!("{prefix}{fragment}\n"));
        let _ = parse_py_stub(
            "example",
            &format!("def f(x: {fragment}) -> int: ...\n"),
            false,
            PathBuf::from("example.pyi"),
        );
    }
}
