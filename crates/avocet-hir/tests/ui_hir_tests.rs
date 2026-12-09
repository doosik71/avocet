use std::fs;
use std::path::{Path, PathBuf};

use avocet_diag::{ReportStatus, SourceFile, validate_v1_schema};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate lives under <root>/crates/avocet-hir")
        .to_path_buf()
}

fn collect_avo_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", dir.display()))
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            if path.extension().and_then(|s| s.to_str()) == Some("avo") {
                Some(path)
            } else {
                None
            }
        })
        .collect();
    files.sort();
    files
}

#[test]
fn hir_typechecks_self_contained_pass_files() {
    let pass_dir = workspace_root().join("tests").join("ui").join("pass");
    let self_contained = [
        "bank_ok.avo",
        "bank_alias.avo",
        "bank_contract.avo",
        "fn_minimal.avo",
        "fn_mut_params.avo",
        "contracts_requires_ensures.avo",
        "if_else_chain.avo",
        "arithmetic_precedence.avo",
        "logical_and_comparison.avo",
        "assignments_compound.avo",
        "test_and_assert.avo",
        "while_loop.avo",
        "const_and_use.avo",
        "unicode_and_comments.avo",
        "default_params_and_trailing_comma.avo",
        "const_global_and_local.avo",
        "float_f64_arithmetic.avo",
        "float_f32_arithmetic.avo",
        "explicit_numeric_casts.avo",
        "float_temperature_contract.avo",
        "string_interpolation_basic.avo",
        "string_interpolation_format_spec.avo",
        "string_escaped_braces.avo",
        "const_with_casts.avo",
        "mixed_const_float_interp.avo",
        "struct_temperature_invariant.avo",
        "enum_config_error.avo",
        "struct_user_defaults_and_invariants.avo",
        "enum_struct_variant.avo",
        "struct_nested_field_access.avo",
        "trait_printable_temperature.avo",
        "generics_fn_and_struct.avo",
        "impl_mut_self_method.avo",
        "load_config_result_match.avo",
        "collections_and_optional_coalesce.avo",
        "match_guards_and_lambdas.avo",
        "for_and_defer_control_flow.avo",
        "async_await_and_defer_user.avo",
        "async_scope_dashboard.avo",
        "ebnf_full_coverage.avo",
        "tuple_and_nested_collections.avo",
        "generic_pair_and_trait.avo",
        "optional_try_propagation.avo",
        "bidirectional_inference_and_unification.avo",
        "generic_trait_bounds.avo",
        "defer_and_invariant_cfg.avo",
        "mvs_disjoint_field_and_index.avo",
        "perceus_liveness_and_borrowing.avo",
        "perceus_fbip_and_elision.avo",
        "escape_analysis_stack_promotion.avo",
        "jit_temperature_and_generics.avo",
        "jit_node_fbip_native.avo",
        "jit_load_config_native.avo",
        "async_task_scope_fetch_pair.avo",
        "atomic_rc_promote_spawn.avo",
        "arena_cyclic_graph.avo",
        "mlir_contract_loop_bce.avo",
        "std_core_collections.avo",
        "std_arena_graph.avo",
        "std_fs_path_time.avo",
        "remediation_r1_runtime.avo",
        "remediation_r3_lang.avo",
        "remediation_r3_generic_struct.avo",
    ];

    for file_name in self_contained {
        let path = pass_dir.join(file_name);
        let content = fs::read_to_string(&path).unwrap();
        let rel = format!("tests/ui/pass/{file_name}");
        let source = SourceFile::new(&rel, content);

        let parsed = avocet_parser::parse(&source);
        assert!(parsed.diagnostics.is_empty(), "parse failed for {rel}");

        let hir = avocet_hir::lower_and_check(&source, &parsed.program);
        assert!(
            hir.diagnostics.is_empty(),
            "expected zero HIR diagnostics for {rel}, got:\n{}",
            hir.to_ai_json_report().to_json_pretty().unwrap()
        );
    }

    // Verify all Release 3 (`alpha3_*.avo`) UI files also pass HIR with zero diagnostics.
    let alpha3_files: Vec<PathBuf> = collect_avo_files(&pass_dir)
        .into_iter()
        .filter(|p| {
            p.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.starts_with("alpha3_"))
        })
        .collect();
    assert!(
        alpha3_files.len() >= 80,
        "expected >= 80 alpha3_*.avo UI files, found {}",
        alpha3_files.len()
    );
    for path in alpha3_files {
        let file_name = path.file_name().unwrap().to_string_lossy().to_string();
        let content = fs::read_to_string(&path).unwrap();
        let rel = format!("tests/ui/pass/{file_name}");
        let source = SourceFile::new(&rel, content);
        let parsed = avocet_parser::parse(&source);
        assert!(parsed.diagnostics.is_empty(), "parse failed for {rel}");
        let hir = avocet_hir::lower_and_check(&source, &parsed.program);
        assert!(
            hir.diagnostics.is_empty(),
            "expected zero HIR diagnostics for {rel}, got:\n{}",
            hir.to_ai_json_report().to_json_pretty().unwrap()
        );
    }
}

#[test]
fn ui_fail_hir_suite_emits_e4xxx_ai_json_snapshots() {
    let fail_dir = workspace_root().join("tests").join("ui").join("fail_hir");
    let files = collect_avo_files(&fail_dir);
    assert!(!files.is_empty());

    let mut settings = insta::Settings::clone_current();
    settings.set_snapshot_path(workspace_root().join("tests").join("ui").join("snapshots"));
    settings.set_prepend_module_to_snapshot(false);

    settings.bind(|| {
        for path in &files {
            let stem = path.file_stem().unwrap().to_string_lossy().to_string();
            let file_name = path.file_name().unwrap().to_string_lossy().to_string();
            let content = fs::read_to_string(path).unwrap();
            let rel = format!("tests/ui/fail_hir/{file_name}");
            let source = SourceFile::new(&rel, content);

            let parsed = avocet_parser::parse(&source);
            assert!(parsed.diagnostics.is_empty(), "parse failed for {rel}");

            let hir = avocet_hir::lower_and_check(&source, &parsed.program);
            let report = hir.to_ai_json_report();
            assert_eq!(report.status, ReportStatus::Error);
            for diag in &report.diagnostics {
                assert!(
                    diag.code.starts_with("E4") || diag.code.starts_with("W4"),
                    "expected E4xxx/W4xxx diagnostic in {rel}, got {}",
                    diag.code
                );
            }

            let json = report.to_json_value().unwrap();
            assert_eq!(validate_v1_schema(&json), Ok(()));

            insta::assert_json_snapshot!(format!("hir_{stem}"), report);
        }
    });
}

#[test]
fn multi_file_module_import_and_trait_impl_passes_cleanly() {
    let mod_dir = workspace_root().join("tests").join("ui").join("modules");
    let temp_src = SourceFile::new(
        "tests/ui/modules/geometry/temp.avo",
        fs::read_to_string(mod_dir.join("geometry").join("temp.avo")).unwrap(),
    );
    let main_src = SourceFile::new(
        "tests/ui/modules/main_ok.avo",
        fs::read_to_string(mod_dir.join("main_ok.avo")).unwrap(),
    );

    let temp_ast = avocet_parser::parse(&temp_src);
    assert!(
        temp_ast.diagnostics.is_empty(),
        "{:?}",
        temp_ast.diagnostics
    );
    let main_ast = avocet_parser::parse(&main_src);
    assert!(
        main_ast.diagnostics.is_empty(),
        "{:?}",
        main_ast.diagnostics
    );

    // Intentionally pass dependent `main` before `geometry.temp` to verify dependency ordering.
    let project = avocet_hir::lower_project(&[
        ("main".to_string(), &main_src, &main_ast.program),
        ("geometry.temp".to_string(), &temp_src, &temp_ast.program),
    ]);

    assert!(
        !project.has_errors(),
        "expected zero diagnostics across multi-file project, got:\n{}",
        avocet_diag::AiJsonReport::from_diagnostics(project.diagnostics)
            .to_json_pretty()
            .unwrap()
    );
    let main_hir = project.modules.get("main").expect("main module lowered");
    assert_eq!(main_hir.imports.len(), 1);
    assert_eq!(main_hir.impls.len(), 1);
    assert_eq!(
        main_hir.impls[0].trait_name.as_deref(),
        Some("geometry.temp.Printable")
    );
}

#[test]
fn multi_file_module_privacy_and_missing_module_emits_snapshot() {
    let mod_dir = workspace_root().join("tests").join("ui").join("modules");
    let temp_src = SourceFile::new(
        "tests/ui/modules/geometry/temp.avo",
        fs::read_to_string(mod_dir.join("geometry").join("temp.avo")).unwrap(),
    );
    let err_src = SourceFile::new(
        "tests/ui/modules/main_privacy_err.avo",
        fs::read_to_string(mod_dir.join("main_privacy_err.avo")).unwrap(),
    );

    let temp_ast = avocet_parser::parse(&temp_src);
    assert!(temp_ast.diagnostics.is_empty());
    let err_ast = avocet_parser::parse(&err_src);
    assert!(err_ast.diagnostics.is_empty());

    let project = avocet_hir::lower_project(&[
        ("geometry.temp".to_string(), &temp_src, &temp_ast.program),
        ("main".to_string(), &err_src, &err_ast.program),
    ]);

    let report = avocet_diag::AiJsonReport::from_diagnostics(project.diagnostics);
    assert_eq!(report.status, ReportStatus::Error);
    let json = report.to_json_value().unwrap();
    assert_eq!(validate_v1_schema(&json), Ok(()));

    let codes: Vec<&str> = report.diagnostics.iter().map(|d| d.code.as_str()).collect();
    assert!(codes.contains(&"E4002"), "expected E4002, got {codes:?}");
    assert!(codes.contains(&"E4011"), "expected E4011, got {codes:?}");

    let mut settings = insta::Settings::clone_current();
    settings.set_snapshot_path(workspace_root().join("tests").join("ui").join("snapshots"));
    settings.set_prepend_module_to_snapshot(false);
    settings.bind(|| {
        insta::assert_json_snapshot!("hir_module_privacy_and_missing", report);
    });
}
