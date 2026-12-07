use std::fs;
use std::path::{Path, PathBuf};

use avocet_diag::{ReportStatus, SourceFile, SpanRole, validate_v1_schema};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate lives under <root>/crates/avocet-mir")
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
fn mir_passes_bank_ok_and_week8_trait_impls_with_zero_diagnostics() {
    let pass_dir = workspace_root().join("tests").join("ui").join("pass");
    for file_name in [
        "bank_ok.avo",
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
    ] {
        let path = pass_dir.join(file_name);
        let content = fs::read_to_string(&path).unwrap();
        let rel = format!("tests/ui/pass/{file_name}");
        let source = SourceFile::new(&rel, content);

        let parsed = avocet_parser::parse(&source);
        assert!(parsed.diagnostics.is_empty(), "parse failed for {rel}");
        let hir = avocet_hir::lower_and_check(&source, &parsed.program);
        assert!(hir.diagnostics.is_empty(), "hir failed for {rel}");
        let mir = avocet_mir::lower_and_check(&source, &hir.program);
        assert!(
            mir.diagnostics.is_empty(),
            "expected zero MIR diagnostics for {rel}, got:\n{}",
            mir.to_ai_json_report().to_json_pretty().unwrap()
        );
        assert_eq!(
            mir.program.verify_cfgs(),
            Ok(()),
            "CFG verification failed for {rel}"
        );
    }

    // Verify all Release 3 (`alpha3_*.avo`) UI files pass MIR + Perceus + CFG verification.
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
        assert!(hir.diagnostics.is_empty(), "hir failed for {rel}");
        let mir = avocet_mir::lower_and_check(&source, &hir.program);
        assert!(
            mir.diagnostics.is_empty(),
            "expected zero MIR diagnostics for {rel}, got:\n{}",
            mir.to_ai_json_report().to_json_pretty().unwrap()
        );
        assert_eq!(
            mir.program.verify_cfgs(),
            Ok(()),
            "CFG verification failed for {rel}"
        );
    }
}

#[test]
fn mir_bank_alias_emits_primary_conflict_and_clone_patch_snapshot() {
    let path = workspace_root()
        .join("tests")
        .join("ui")
        .join("pass")
        .join("bank_alias.avo");
    let content = fs::read_to_string(&path).unwrap();
    let source = SourceFile::new("tests/ui/pass/bank_alias.avo", content);

    let parsed = avocet_parser::parse(&source);
    assert!(parsed.diagnostics.is_empty());
    let hir = avocet_hir::lower_and_check(&source, &parsed.program);
    assert!(hir.diagnostics.is_empty());
    let mir = avocet_mir::lower_and_check(&source, &hir.program);
    let report = mir.to_ai_json_report();

    assert_eq!(report.status, ReportStatus::Error);
    assert_eq!(report.diagnostics.len(), 1);
    let diag = &report.diagnostics[0];
    assert_eq!(diag.code, "E2041");
    assert_eq!(diag.spans[0].role, SpanRole::Primary);
    assert_eq!(diag.spans[1].role, SpanRole::Conflict);
    assert_eq!(diag.patches[1].edits[0].replacement, "acc.clone()");

    let json = report.to_json_value().unwrap();
    assert_eq!(validate_v1_schema(&json), Ok(()));

    let mut settings = insta::Settings::clone_current();
    settings.set_snapshot_path(workspace_root().join("tests").join("ui").join("snapshots"));
    settings.set_prepend_module_to_snapshot(false);
    settings.bind(|| {
        insta::assert_json_snapshot!("mir_bank_alias", report);
    });
}

#[test]
fn ui_fail_mir_suite_emits_e2xxx_ai_json_snapshots() {
    let fail_dir = workspace_root().join("tests").join("ui").join("fail_mir");
    let files = collect_avo_files(&fail_dir);
    assert!(files.len() >= 5);

    let mut settings = insta::Settings::clone_current();
    settings.set_snapshot_path(workspace_root().join("tests").join("ui").join("snapshots"));
    settings.set_prepend_module_to_snapshot(false);

    settings.bind(|| {
        for path in &files {
            let stem = path.file_stem().unwrap().to_string_lossy().to_string();
            let file_name = path.file_name().unwrap().to_string_lossy().to_string();
            let content = fs::read_to_string(path).unwrap();
            let rel = format!("tests/ui/fail_mir/{file_name}");
            let source = SourceFile::new(&rel, content);

            let parsed = avocet_parser::parse(&source);
            assert!(parsed.diagnostics.is_empty(), "parse failed for {rel}");
            let hir = avocet_hir::lower_and_check(&source, &parsed.program);
            assert!(
                hir.diagnostics.is_empty(),
                "unexpected HIR errors in {rel}: {:?}",
                hir.diagnostics
            );

            let mir = avocet_mir::lower_and_check(&source, &hir.program);
            let report = mir.to_ai_json_report();
            assert_eq!(report.status, ReportStatus::Error);
            for diag in &report.diagnostics {
                assert!(
                    diag.code == "E2041"
                        || diag.code == "E2042"
                        || diag.code == "E2043"
                        || diag.code == "E2044",
                    "expected E2041/E2042/E2043/E2044 in {rel}, got {}",
                    diag.code
                );
            }

            let json = report.to_json_value().unwrap();
            assert_eq!(validate_v1_schema(&json), Ok(()));

            insta::assert_json_snapshot!(format!("mir_{stem}"), report);
        }
    });
}

#[test]
fn mir_cfg_dump_verifies_lifo_defer_and_invariant_across_all_branches() {
    let pass_dir = workspace_root().join("tests").join("ui").join("pass");

    let mut settings = insta::Settings::clone_current();
    settings.set_snapshot_path(workspace_root().join("tests").join("ui").join("snapshots"));
    settings.set_prepend_module_to_snapshot(false);

    // 1. defer LIFO (normal exit + `?` early return) & struct invariant (entry/construct/field_assign/exit)
    let defer_path = pass_dir.join("defer_and_invariant_cfg.avo");
    let defer_src = SourceFile::new(
        "tests/ui/pass/defer_and_invariant_cfg.avo",
        fs::read_to_string(&defer_path).unwrap(),
    );
    let parsed = avocet_parser::parse(&defer_src);
    assert!(parsed.diagnostics.is_empty());
    let hir = avocet_hir::lower_and_check(&defer_src, &parsed.program);
    assert!(hir.diagnostics.is_empty());
    let mir = avocet_mir::lower_and_check(&defer_src, &hir.program);
    assert!(mir.diagnostics.is_empty());
    assert_eq!(mir.program.verify_cfgs(), Ok(()));

    // Programmatic verification of Temperature.adjust CFG exit paths:
    let adjust_cfg = &mir.program.impls[0].methods[0].cfg;
    let return_blocks: Vec<_> = adjust_cfg
        .blocks
        .iter()
        .filter(|bb| matches!(bb.terminator, avocet_mir::MirTerminator::Return { .. }))
        .collect();
    assert_eq!(
        return_blocks.len(),
        2,
        "expected both `?` early-return and normal return blocks"
    );
    for ret_bb in &return_blocks {
        let defer_order: Vec<usize> = ret_bb
            .insts
            .iter()
            .filter_map(|inst| match inst {
                avocet_mir::MirInst::DeferCleanup { defer_index, .. } => Some(*defer_index),
                _ => None,
            })
            .collect();
        assert!(
            defer_order.len() == 2 && defer_order[0] > defer_order[1],
            "expected strict LIFO defer order in {}, got {:?}",
            ret_bb.label,
            defer_order
        );
        let has_exit_inv = ret_bb.insts.iter().any(|inst| {
            matches!(
                inst,
                avocet_mir::MirInst::ContractCheck {
                    kind: avocet_mir::ContractCheckKind::Invariant {
                        phase: avocet_mir::InvariantPhase::Exit,
                        ..
                    },
                    ..
                }
            )
        });
        assert!(
            has_exit_inv,
            "expected exit invariant check on return block {}",
            ret_bb.label
        );
    }

    let defer_dump = mir.program.dump_cfg();

    // 2. bank_ok.avo contracts (`requires`, `old(...)`, `ensures`) CFG dump
    let bank_path = pass_dir.join("bank_ok.avo");
    let bank_src = SourceFile::new(
        "tests/ui/pass/bank_ok.avo",
        fs::read_to_string(&bank_path).unwrap(),
    );
    let bank_parsed = avocet_parser::parse(&bank_src);
    assert!(bank_parsed.diagnostics.is_empty());
    let bank_hir = avocet_hir::lower_and_check(&bank_src, &bank_parsed.program);
    assert!(bank_hir.diagnostics.is_empty());
    let bank_mir = avocet_mir::lower_and_check(&bank_src, &bank_hir.program);
    assert!(bank_mir.diagnostics.is_empty());
    assert_eq!(bank_mir.program.verify_cfgs(), Ok(()));
    let bank_dump = bank_mir.program.dump_cfg();

    settings.bind(|| {
        insta::assert_snapshot!("mir_cfg_defer_and_invariant", defer_dump);
        insta::assert_snapshot!("mir_cfg_bank_ok", bank_dump);
    });
}
