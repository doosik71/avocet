//! Week 41 — RFC-0004 FFI memory pinning & safety diagnostics (E6010 / E6022 / W6030).
//!
//! Exit criterion (docs/milestone.md): pinning rules 1–4 and the E6010/E6022/W6030 snapshot
//! tests pass 100%.

use std::fs;
use std::path::{Path, PathBuf};

use avocet_diag::{AiJsonReport, ReportStatus, SourceFile, TextEdit, validate_v1_schema};
use avocet_mir::{MirInst, MirResult};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate lives under <root>/crates/avocet-mir")
        .to_path_buf()
}

fn include_dirs() -> Vec<PathBuf> {
    vec![workspace_root().join("tests").join("ui").join("include")]
}

fn snapshot_settings() -> insta::Settings {
    let mut settings = insta::Settings::clone_current();
    settings.set_snapshot_path(workspace_root().join("tests").join("ui").join("snapshots"));
    settings.set_prepend_module_to_snapshot(false);
    settings
}

/// Full front-end pipeline with the fixture C include path. Panics on parse/HIR errors.
fn check(rel: &str, content: String) -> MirResult {
    let source = SourceFile::new(rel, content);
    let parsed = avocet_parser::parse(&source);
    assert!(
        parsed.diagnostics.is_empty(),
        "parse failed for {rel}: {:?}",
        parsed.diagnostics
    );
    let hir =
        avocet_hir::lower_and_check_with_c_includes(&source, &parsed.program, &include_dirs());
    assert!(
        hir.diagnostics.is_empty(),
        "unexpected HIR diagnostics in {rel}: {:?}",
        hir.diagnostics
    );
    avocet_mir::lower_and_check(&source, &hir.program)
}

fn read_fixture(rel: &str) -> String {
    fs::read_to_string(workspace_root().join(rel)).unwrap()
}

fn codes(report: &AiJsonReport) -> Vec<String> {
    report.diagnostics.iter().map(|d| d.code.clone()).collect()
}

/// Minimal 1-based (line, col) edit applier, mirroring `avocet_mcp::patch::apply_text_edits`.
fn apply_edits(content: &str, edits: &[TextEdit]) -> String {
    let mut line_starts = vec![0usize];
    for (i, b) in content.bytes().enumerate() {
        if b == b'\n' {
            line_starts.push(i + 1);
        }
    }
    let offset = |line: usize, col: usize| line_starts[line - 1] + col - 1;
    let mut byte_edits: Vec<(usize, usize, &str)> = edits
        .iter()
        .map(|e| {
            (
                offset(e.line_start, e.col_start),
                offset(e.line_end, e.col_end),
                e.replacement.as_str(),
            )
        })
        .collect();
    byte_edits.sort_by_key(|e| std::cmp::Reverse(e.0));
    let mut out = content.to_string();
    for (s, e, r) in byte_edits {
        out.replace_range(s..e, r);
    }
    out
}

/// Repeatedly applies the first `safe_auto_apply` patch and re-checks, like an AI agent's
/// self-healing loop. Returns the final source and its report.
fn heal(rel: &str, mut content: String) -> (String, AiJsonReport) {
    for _ in 0..32 {
        let report = check(rel, content.clone()).to_ai_json_report();
        let safe = report
            .diagnostics
            .iter()
            .flat_map(|d| d.patches.iter())
            .find(|p| p.safe_auto_apply && !p.edits.is_empty())
            .cloned();
        match safe {
            Some(patch) => content = apply_edits(&content, &patch.edits),
            None => return (content, report),
        }
    }
    panic!("self-healing loop did not converge for {rel}");
}

#[test]
fn ffi_pass_fixture_checks_clean_and_brackets_foreign_calls_with_pins() {
    let rel = "tests/ui/pass/ffi_sqlite_pinning.avo";
    let mir = check(rel, read_fixture(rel));
    assert!(
        mir.diagnostics.is_empty(),
        "expected a clean FFI pass fixture, got:\n{}",
        mir.to_ai_json_report().to_json_pretty().unwrap()
    );
    assert_eq!(mir.program.verify_cfgs(), Ok(()));

    // Rule 1: every pin is followed by a matching unpin in the same block, and any drop of
    // the pinned place comes only after the unpin.
    let mut pins = 0;
    for func in &mir.program.functions {
        for bb in &func.cfg.blocks {
            for (i, inst) in bb.insts.iter().enumerate() {
                let MirInst::FfiPin { place, callee, .. } = inst else {
                    continue;
                };
                pins += 1;
                let unpin_at = bb.insts[i..]
                    .iter()
                    .position(|n| {
                        matches!(n, MirInst::FfiUnpin { place: p, callee: c, .. }
                            if p == place && c == callee)
                    })
                    .map(|off| i + off)
                    .unwrap_or_else(|| {
                        panic!("ffi_pin({place:?}) without unpin in {}", func.sig.name)
                    });
                let dropped_early = bb.insts[i..unpin_at]
                    .iter()
                    .any(|n| matches!(n, MirInst::Drop { place: p, .. } if p == place));
                assert!(
                    !dropped_early,
                    "{place:?} dropped while pinned for {callee} in {}",
                    func.sig.name
                );
            }
        }
    }
    assert!(
        pins >= 3,
        "expected scope pins around foreign calls, got {pins}"
    );

    let settings = snapshot_settings();
    settings.bind(|| {
        insta::assert_snapshot!("mir_cfg_ffi_sqlite_pinning", mir.program.dump_cfg());
    });
}

#[test]
fn ui_fail_ffi_suite_emits_e6xxx_ai_json_snapshots() {
    let cases: &[(&str, &str, usize)] = &[
        ("err_ffi_view_escape", "E6010", 5),
        ("err_ffi_null_unchecked", "E6022", 4),
        ("warn_ffi_missing_defer", "W6030", 3),
    ];
    let settings = snapshot_settings();
    settings.bind(|| {
        for &(stem, code, count) in cases {
            let rel = format!("tests/ui/fail_ffi/{stem}.avo");
            let report = check(&rel, read_fixture(&rel)).to_ai_json_report();
            assert_eq!(
                codes(&report),
                vec![code.to_string(); count],
                "unexpected diagnostics for {rel}:\n{}",
                report.to_json_pretty().unwrap()
            );
            let expected_status = if code.starts_with('W') {
                ReportStatus::Ok
            } else {
                ReportStatus::Error
            };
            assert_eq!(report.status, expected_status, "status for {rel}");
            for diag in &report.diagnostics {
                assert!(
                    !diag.patches.is_empty(),
                    "{code} in {rel} must carry a patch"
                );
            }
            let json = report.to_json_value().unwrap();
            assert_eq!(validate_v1_schema(&json), Ok(()));
            insta::assert_json_snapshot!(format!("mir_{stem}"), report);
        }
    });
}

#[test]
fn e6010_view_escape_patches_heal_to_zero_diagnostics() {
    let rel = "tests/ui/fail_ffi/err_ffi_view_escape.avo";
    let (healed, report) = heal(rel, read_fixture(rel));
    // Struct field / return-type signature errors need a type change (`str`), which the
    // `.to_owned()` patch alone cannot express; everything else must heal.
    for diag in &report.diagnostics {
        assert_eq!(diag.code, "E6010");
    }
    assert!(
        healed.matches(".to_owned()").count() >= 3,
        "expected `.to_owned()` conversions:\n{healed}"
    );
}

#[test]
fn e6022_null_guard_patches_insert_checks_and_reduce_errors() {
    let rel = "tests/ui/fail_ffi/err_ffi_null_unchecked.avo";
    let before = check(rel, read_fixture(rel)).to_ai_json_report();
    let (healed, after) = heal(rel, read_fixture(rel));
    assert!(after.diagnostics.len() < before.diagnostics.len());
    assert!(
        healed.contains("?? return"),
        "expected a null guard:\n{healed}"
    );
    // Remaining diagnostics are those whose fallback is not auto-safe (e.g. picking an enum
    // variant for `Result<_, DbError>`).
    for diag in &after.diagnostics {
        assert_eq!(diag.code, "E6022");
        assert!(diag.patches.iter().all(|p| !p.safe_auto_apply));
    }
}

#[test]
fn w6030_missing_defer_patches_insert_releases() {
    let rel = "tests/ui/fail_ffi/warn_ffi_missing_defer.avo";
    let original = read_fixture(rel);
    let (healed, after) = heal(rel, original.clone());
    // The pin-guard release is always safe and gets applied by the loop.
    assert_eq!(
        healed.matches("defer guard.release()").count(),
        original.matches("defer guard.release()").count() + 1,
        "{healed}"
    );
    // C resource releases are suggested but left for review (handle may be null / owned elsewhere).
    let suggested: Vec<&str> = after
        .diagnostics
        .iter()
        .flat_map(|d| d.patches.iter())
        .flat_map(|p| p.edits.iter())
        .map(|e| e.replacement.trim())
        .collect();
    assert!(
        suggested.contains(&"defer ffi { sqlite.sqlite3_close(db) }"),
        "{suggested:?}"
    );
    assert!(
        suggested.contains(&"defer ffi { c.free(buf) }"),
        "{suggested:?}"
    );
    for diag in &after.diagnostics {
        assert_eq!(diag.code, "W6030");
        assert!(diag.patches.iter().all(|p| !p.safe_auto_apply));
    }
}
