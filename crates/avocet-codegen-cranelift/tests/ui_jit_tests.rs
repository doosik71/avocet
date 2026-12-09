use std::fs;
use std::path::{Path, PathBuf};

use avocet_diag::{ReportStatus, SourceFile, validate_v1_schema};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate lives under <root>/crates/avocet-codegen-cranelift")
        .to_path_buf()
}

fn run_file(rel: &str) -> avocet_codegen_cranelift::TestRunReport {
    let path = workspace_root().join(rel);
    let content = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    let source = SourceFile::new(rel, content);

    let parsed = avocet_parser::parse(&source);
    assert!(parsed.diagnostics.is_empty(), "parse errors in {rel}");
    let hir = avocet_hir::lower_and_check(&source, &parsed.program);
    assert!(hir.diagnostics.is_empty(), "HIR errors in {rel}");
    let mir = avocet_mir::lower_and_check(&source, &hir.program);
    assert!(mir.diagnostics.is_empty(), "MIR errors in {rel}");

    avocet_codegen_cranelift::run_tests(&source, &mir.program, None)
        .unwrap_or_else(|e| panic!("JIT error in {rel}: {e}"))
}

#[test]
fn jit_executes_all_passing_inline_test_files() {
    let pass_files = [
        "tests/ui/pass/bank_ok.avo",
        "tests/ui/pass/fn_mut_params.avo",
        "tests/ui/pass/if_else_chain.avo",
        "tests/ui/pass/test_and_assert.avo",
        "tests/ui/pass/while_loop.avo",
        "tests/ui/pass/unicode_and_comments.avo",
        "tests/ui/pass/jit_recursion_and_short_circuit.avo",
        "tests/ui/pass/const_global_and_local.avo",
        "tests/ui/pass/float_f64_arithmetic.avo",
        "tests/ui/pass/float_f32_arithmetic.avo",
        "tests/ui/pass/explicit_numeric_casts.avo",
        "tests/ui/pass/float_temperature_contract.avo",
        "tests/ui/pass/const_with_casts.avo",
        "tests/ui/pass/jit_temperature_and_generics.avo",
        "tests/ui/pass/jit_node_fbip_native.avo",
        "tests/ui/pass/jit_load_config_native.avo",
        "tests/ui/pass/std_core_collections.avo",
        "tests/ui/pass/std_arena_graph.avo",
        "tests/ui/pass/std_fs_path_time.avo",
        "tests/ui/pass/remediation_r1_runtime.avo",
        "tests/ui/pass/mvs_value_independence.avo",
        "tests/ui/pass/remediation_r2_cow.avo",
        "tests/ui/pass/remediation_r3_lang.avo",
        "tests/ui/pass/remediation_r3_generic_struct.avo",
    ];

    for rel in pass_files {
        let report = run_file(rel);
        assert!(
            report.passed_count() >= 1,
            "expected at least one passing test in {rel}"
        );
        assert!(
            report.all_passed(),
            "expected all tests to pass in {rel}:\n{}",
            report.format_human()
        );
        let ai_json = report.to_ai_json_report();
        assert_eq!(ai_json.status, ReportStatus::Ok);
        let value = ai_json.to_json_value().unwrap();
        assert_eq!(validate_v1_schema(&value), Ok(()));
    }
}

#[test]
fn jit_bank_contract_emits_e3012_snapshot() {
    let report = run_file("tests/ui/pass/bank_contract.avo");
    assert!(!report.all_passed());
    assert_eq!(report.failed_count(), 1);

    let ai_json = report.to_ai_json_report();
    assert_eq!(ai_json.status, ReportStatus::Error);
    assert_eq!(ai_json.diagnostics.len(), 1);
    assert_eq!(ai_json.diagnostics[0].code, "E3012");

    let value = ai_json.to_json_value().unwrap();
    assert_eq!(validate_v1_schema(&value), Ok(()));

    let mut settings = insta::Settings::clone_current();
    settings.set_snapshot_path(workspace_root().join("tests").join("ui").join("snapshots"));
    settings.set_prepend_module_to_snapshot(false);
    settings.bind(|| {
        insta::assert_json_snapshot!("jit_bank_contract", ai_json);
    });
}

#[test]
fn jit_runtime_contract_and_assert_failure_snapshots() {
    let fail_dir = workspace_root()
        .join("tests")
        .join("ui")
        .join("fail_runtime");
    let mut files: Vec<PathBuf> = fs::read_dir(&fail_dir)
        .unwrap()
        .filter_map(|e| {
            let p = e.ok()?.path();
            (p.extension().and_then(|s| s.to_str()) == Some("avo")).then_some(p)
        })
        .collect();
    files.sort();
    assert!(files.len() >= 3);

    let mut settings = insta::Settings::clone_current();
    settings.set_snapshot_path(workspace_root().join("tests").join("ui").join("snapshots"));
    settings.set_prepend_module_to_snapshot(false);

    settings.bind(|| {
        for path in &files {
            let stem = path.file_stem().unwrap().to_string_lossy().to_string();
            let file_name = path.file_name().unwrap().to_string_lossy().to_string();
            let rel = format!("tests/ui/fail_runtime/{file_name}");

            let report = run_file(&rel);
            assert!(!report.all_passed(), "expected failure in {rel}");
            let ai_json = report.to_ai_json_report();
            assert_eq!(ai_json.status, ReportStatus::Error);
            for diag in &ai_json.diagnostics {
                assert!(
                    diag.code.starts_with("E3"),
                    "expected E3xxx runtime diagnostic in {rel}, got {}",
                    diag.code
                );
            }
            let value = ai_json.to_json_value().unwrap();
            assert_eq!(validate_v1_schema(&value), Ok(()));

            insta::assert_json_snapshot!(format!("jit_{stem}"), ai_json);
        }
    });
}

#[test]
fn jit_node_fbip_hits_real_perceus_reuse_fast_path() {
    let before = avocet_rt::alloc_stats().reuse_hits;
    let report = run_file("tests/ui/pass/jit_node_fbip_native.avo");
    assert!(
        report.all_passed(),
        "expected jit_node_fbip_native.avo to pass:\n{}",
        report.format_human()
    );
    let after = avocet_rt::alloc_stats().reuse_hits;
    assert!(
        after >= before + 2,
        "expected >= 2 real Perceus FBIP reuse_hits from two increment_head calls (before={before}, after={after})"
    );
}

#[test]
fn jit_executes_all_alpha3_end_to_end_ui_files_with_zero_leaks() {
    let pass_dir = workspace_root().join("tests").join("ui").join("pass");
    let mut alpha3_files: Vec<PathBuf> = fs::read_dir(&pass_dir)
        .unwrap()
        .filter_map(|e| {
            let p = e.ok()?.path();
            let name = p.file_name()?.to_str()?;
            (name.starts_with("alpha3_") && name.ends_with(".avo")).then_some(p)
        })
        .collect();
    alpha3_files.sort();
    assert!(
        alpha3_files.len() >= 80,
        "expected >= 80 alpha3_*.avo JIT UI files, found {}",
        alpha3_files.len()
    );

    let outer = avocet_rt::AuditScope::enter();
    for path in &alpha3_files {
        let file_name = path.file_name().unwrap().to_string_lossy().to_string();
        let rel = format!("tests/ui/pass/{file_name}");
        let report = run_file(&rel);
        assert!(
            report.passed_count() >= 1,
            "expected at least one passing inline test in {rel}"
        );
        assert!(
            report.all_passed(),
            "expected all inline tests to pass in {rel}:\n{}",
            report.format_human()
        );
    }
    let audit = outer.finish();
    assert!(
        audit.is_clean(),
        "expected 0 leaked objects and 0 memory audit violations across all {} alpha3 JIT tests: {audit:?}",
        alpha3_files.len()
    );
}
