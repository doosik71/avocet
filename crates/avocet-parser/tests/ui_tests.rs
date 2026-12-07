use std::fs;
use std::path::{Path, PathBuf};

use avocet_diag::{ReportStatus, SourceFile, validate_v1_schema};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate lives under <root>/crates/avocet-parser")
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
fn ui_pass_suite_parses_at_least_20_files_without_errors() {
    let pass_dir = workspace_root().join("tests").join("ui").join("pass");
    let files = collect_avo_files(&pass_dir);
    assert!(
        files.len() >= 20,
        "Week 1 exit criteria requires at least 20 valid UI test files, found {}",
        files.len()
    );

    let mut saw_bank_ok = false;

    for path in &files {
        let file_name = path.file_name().unwrap().to_string_lossy().to_string();
        if file_name == "bank_ok.avo" {
            saw_bank_ok = true;
        }
        let content = fs::read_to_string(path).unwrap();
        let rel_path = format!("tests/ui/pass/{file_name}");
        let source = SourceFile::new(&rel_path, content);
        let parsed = avocet_parser::parse(&source);

        assert!(
            parsed.diagnostics.is_empty(),
            "expected zero diagnostics for {rel_path}, got:\n{}",
            parsed.to_ai_json_report().to_json_pretty().unwrap()
        );
        assert!(
            !parsed.program.items.is_empty(),
            "expected at least one AST item in {rel_path}"
        );

        let report = parsed.to_ai_json_report();
        assert_eq!(report.status, ReportStatus::Ok);
        let json = report.to_json_value().unwrap();
        assert_eq!(
            validate_v1_schema(&json),
            Ok(()),
            "AI-JSON v1.0 schema violation for {rel_path}"
        );
    }

    assert!(saw_bank_ok, "tests/ui/pass/bank_ok.avo must exist");

    // Verify Release 2 (Week 12) exit criteria: at least 100 total UI test `.avo` files.
    let ui_root = workspace_root().join("tests").join("ui");
    let total_ui_files: usize = [
        "pass",
        "modules",
        "fail_syntax",
        "fail_hir",
        "fail_mir",
        "fail_runtime",
    ]
    .iter()
    .map(|sub| collect_avo_files(&ui_root.join(sub)).len())
    .sum();
    assert!(
        total_ui_files >= 100,
        "Release 2 exit criteria requires >= 100 UI test files, found {total_ui_files}"
    );
}

#[test]
fn ui_fail_syntax_suite_emits_e1xxx_ai_json_snapshots() {
    let fail_dir = workspace_root()
        .join("tests")
        .join("ui")
        .join("fail_syntax");
    let files = collect_avo_files(&fail_dir);
    assert!(
        files.len() >= 30,
        "Week 10 exit criteria requires at least 30 broken syntax-error UI test files, found {}",
        files.len()
    );

    let mut settings = insta::Settings::clone_current();
    settings.set_snapshot_path(workspace_root().join("tests").join("ui").join("snapshots"));
    settings.set_prepend_module_to_snapshot(false);

    settings.bind(|| {
        for path in &files {
            let stem = path.file_stem().unwrap().to_string_lossy().to_string();
            let file_name = path.file_name().unwrap().to_string_lossy().to_string();
            let content = fs::read_to_string(path).unwrap();
            let rel_path = format!("tests/ui/fail_syntax/{file_name}");
            let source = SourceFile::new(&rel_path, content);

            let parsed = avocet_parser::parse(&source);
            let report = parsed.to_ai_json_report();

            assert_eq!(
                report.status,
                ReportStatus::Error,
                "expected syntax error(s) in {rel_path}"
            );
            assert!(
                !report.diagnostics.is_empty(),
                "expected non-empty diagnostics in {rel_path}"
            );
            for diag in &report.diagnostics {
                assert!(
                    diag.code.starts_with("E1"),
                    "expected E1xxx diagnostic code in {rel_path}, got {}",
                    diag.code
                );
            }

            let json = report.to_json_value().unwrap();
            assert_eq!(
                validate_v1_schema(&json),
                Ok(()),
                "AI-JSON v1.0 schema violation for {rel_path}"
            );

            insta::assert_json_snapshot!(stem, report);
        }
    });
}
