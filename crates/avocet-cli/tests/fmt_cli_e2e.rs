use std::fs;
use std::process::Command;

#[test]
fn cli_fmt_check_stdout_and_inplace_idempotence() {
    let bin = env!("CARGO_BIN_EXE_avocet");
    let tmp_dir = std::env::temp_dir().join(format!("avocet_fmt_e2e_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(&tmp_dir).unwrap();

    let file_path = tmp_dir.join("sample.avo");
    let messy = "pub  fn  add( x : i64 , y : i64 ) -> i64 { return x+y }\n";
    fs::write(&file_path, messy).unwrap();

    // 1. `--check` fails with exit code 1 on unformatted input
    let check_before = Command::new(bin)
        .args(["fmt", "--check"])
        .arg(&file_path)
        .output()
        .expect("failed to execute avocet fmt --check");
    assert_eq!(check_before.status.code(), Some(1));

    // 2. `--stdout` prints canonical output without modifying file
    let stdout_run = Command::new(bin)
        .args(["fmt", "--stdout"])
        .arg(&file_path)
        .output()
        .expect("failed to execute avocet fmt --stdout");
    assert!(stdout_run.status.success());
    let formatted_stdout = String::from_utf8(stdout_run.stdout).unwrap();
    assert_eq!(
        formatted_stdout,
        "pub fn add(x: i64, y: i64) -> i64 {\n    return x + y\n}\n"
    );
    assert_eq!(fs::read_to_string(&file_path).unwrap(), messy);

    // 3. In-place format rewrites file canonically
    let inplace = Command::new(bin)
        .arg("fmt")
        .arg(&file_path)
        .output()
        .expect("failed to execute avocet fmt");
    assert!(inplace.status.success());
    assert_eq!(fs::read_to_string(&file_path).unwrap(), formatted_stdout);

    // 4. `--check` now succeeds with exit code 0 (idempotent)
    let check_after = Command::new(bin)
        .args(["fmt", "--check"])
        .arg(&file_path)
        .output()
        .expect("failed to execute avocet fmt --check after formatting");
    assert!(check_after.status.success());

    // 5. Broken syntax file fails cleanly with AI-JSON and is untouched
    let broken_path = tmp_dir.join("broken.avo");
    let broken_src = "fn bad(x) { let y = 1 + }\n";
    fs::write(&broken_path, broken_src).unwrap();
    let broken_run = Command::new(bin)
        .args(["fmt", "--error-format", "ai-json"])
        .arg(&broken_path)
        .output()
        .expect("failed to execute avocet fmt on broken file");
    assert_eq!(broken_run.status.code(), Some(1));
    assert_eq!(fs::read_to_string(&broken_path).unwrap(), broken_src);
    let json: serde_json::Value =
        serde_json::from_slice(&broken_run.stdout).expect("valid AI-JSON output");
    assert_eq!(json["status"], "error");

    let _ = fs::remove_dir_all(&tmp_dir);
}
