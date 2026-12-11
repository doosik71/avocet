use std::path::Path;
use std::process::{Command, Output};

const RECIPE: &str = "docs/examples/recipes/14-register-user.avo";

fn avocet() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_avocet"));
    command.current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."));
    command.env("AVOCET_STRICT_ALLOC_AUDIT", "1");
    command
}

fn output_text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn test_program(path: &str) {
    let output = avocet().args(["test", path]).output().unwrap();
    let text = output_text(&output);
    assert!(output.status.success(), "{text}");
    assert!(text.contains("1 passed; 0 failed"), "{text}");
}

#[test]
fn sqlite_register_user_in_jit_and_native_builds() {
    test_program(RECIPE);
    for release in [None, Some("--release")] {
        let output = avocet()
            .arg("run")
            .args(release)
            .arg(RECIPE)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", output_text(&output));
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "registered user 1"
        );
    }
}

#[test]
fn postgres_register_user_when_configured() {
    if std::env::var_os("AVOCET_TEST_POSTGRES_URL").is_none() {
        eprintln!("skipping PostgreSQL integration: AVOCET_TEST_POSTGRES_URL is unset");
        return;
    }
    test_program("tests/db/postgres.avo");
}

#[test]
fn wasip2_reports_database_access_as_unavailable() {
    let output = avocet()
        .args(["build", "--target", "wasm32-wasip2", RECIPE])
        .output()
        .unwrap();
    let text = output_text(&output);
    assert!(!output.status.success(), "{text}");
    assert!(
        text.contains("std.db.") && text.contains("not available on wasm32-wasip2"),
        "{text}"
    );
}
