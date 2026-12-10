//! Native language regressions from the remediation milestones, exercised through `avocet check`,
//! JIT tests, and Debug and Release executables.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn avocet() -> Command {
    Command::new(env!("CARGO_BIN_EXE_avocet"))
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/ui/pass")
        .join(name)
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("avocet_r3_{name}_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Builds `source` in Debug and in Release and runs both executables.
fn run_native(source: &Path, dir: &Path) -> Vec<(&'static str, Output)> {
    let executable = dir.join(if cfg!(windows) { "main.exe" } else { "main" });
    let mut runs = Vec::new();
    for (profile, flags) in [("debug", &[][..]), ("release", &["--release"][..])] {
        let build = avocet()
            .arg("build")
            .args(flags)
            .arg("-o")
            .arg(&executable)
            .arg(source)
            .output()
            .unwrap();
        assert!(build.status.success(), "{profile} build: {}", text(&build));
        runs.push((profile, Command::new(&executable).output().unwrap()));
    }
    runs
}

#[test]
fn native_async_frames_resume_in_jit_debug_and_release() {
    let source = fixture("remediation_r4_async_poll.avo");
    let check = avocet().arg("check").arg(&source).output().unwrap();
    assert!(check.status.success(), "{}", text(&check));
    let jit = avocet()
        .env("AVOCET_STRICT_ALLOC_AUDIT", "1")
        .arg("test")
        .arg(&source)
        .output()
        .unwrap();
    assert!(jit.status.success(), "{}", text(&jit));
    let dir = scratch("async_poll");
    for (profile, run) in run_native(&source, &dir) {
        assert!(run.status.success(), "{profile}: {}", text(&run));
        assert_eq!(
            String::from_utf8_lossy(&run.stdout).trim(),
            "94",
            "{profile}"
        );
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn check_reports_operations_unavailable_in_an_async_frame() {
    let dir = scratch("async_unsupported");
    let source = dir.join("unsupported.avo");
    fs::write(
        &source,
        "async fn divide(a: i64, b: i64) -> i64 {\n    return a / b\n}\n",
    )
    .unwrap();
    let check = avocet()
        .args(["check", "--error-format", "ai-json"])
        .arg(&source)
        .output()
        .unwrap();
    let report: serde_json::Value = serde_json::from_slice(&check.stdout).unwrap();
    assert_eq!(check.status.code(), Some(1), "{report}");
    assert_eq!(report["diagnostics"][0]["code"], "E4017", "{report}");
    assert_eq!(report["diagnostics"][0]["spans"][0]["line"], 1, "{report}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn week51_programs_print_the_same_lines_in_debug_and_release() {
    let cases: [(&str, &[&str]); 2] = [
        (
            "remediation_r3_lang.avo",
            &[
                "maybe 5 5",
                "either 41 3",
                "u8 255",
                "range -2 9",
                "nested 1 deep 5",
                "keys 13 0",
                "tuple 2 two 1 one",
            ],
        ),
        (
            "remediation_r3_generic_struct.avo",
            &["boxed 4 1 x", "small", "value 42", "checked 4"],
        ),
    ];
    let dir = scratch("native");
    for (name, expected) in cases {
        for (profile, run) in run_native(&fixture(name), &dir) {
            assert!(run.status.success(), "{name} ({profile}): {}", text(&run));
            let stdout = String::from_utf8_lossy(&run.stdout);
            let lines: Vec<&str> = stdout.lines().collect();
            assert_eq!(lines, expected, "{name} ({profile})");
        }
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn week51_inline_tests_pass_on_the_jit() {
    for name in [
        "remediation_r3_lang.avo",
        "remediation_r3_generic_struct.avo",
    ] {
        let output = avocet()
            .env("AVOCET_STRICT_ALLOC_AUDIT", "1")
            .arg("test")
            .arg(fixture(name))
            .output()
            .unwrap();
        assert!(output.status.success(), "{name}: {}", text(&output));
        assert!(!text(&output).contains("memory audit failed"), "{name}");
    }
}

#[test]
fn generic_record_invariants_trap_on_construction_and_assignment() {
    let dir = scratch("generic_invariants");
    let source = dir.join("main.avo");
    let header = "struct Checked<T> {\n    value: T\n    count: i64\n    invariant count >= 0\n}\n";
    for body in [
        "let x = Checked<str> { value: \"x\", count: -1 }",
        "let mut x = Checked<str> { value: \"x\", count: 1 }\n    x.count = -1",
    ] {
        fs::write(
            &source,
            format!("{header}fn main() {{\n    {body}\n}}\ntest \"invalid\" {{\n    {body}\n}}\n"),
        )
        .unwrap();
        let jit = avocet()
            .env("AVOCET_STRICT_ALLOC_AUDIT", "1")
            .arg("test")
            .arg(&source)
            .output()
            .unwrap();
        assert_eq!(jit.status.code(), Some(1), "{}", text(&jit));
        assert!(text(&jit).contains("E3014"), "{}", text(&jit));
        for (profile, run) in run_native(&source, &dir) {
            assert_eq!(run.status.code(), Some(101), "{profile}: {}", text(&run));
            assert!(text(&run).contains("E3014"), "{profile}: {}", text(&run));
        }
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn sized_integer_overflow_traps_on_the_jit_and_in_executables() {
    let dir = scratch("overflow");
    let source = dir.join("main.avo");
    let helpers = "fn add(a: u8, b: u8) -> u8 {\n    a + b\n}\n\nfn narrow(n: i64) -> i8 {\n    i8(n)\n}\n\nstruct Px {\n    x: u8\n}\n\n";
    for body in [
        "let x: u8 = 250\n    print(\"{add(x, 10)}\")",
        "let mut c: u16 = 65000\n    c += 536\n    print(\"{c}\")",
        "let a: u8 = 3\n    let b: u8 = 4\n    print(\"{a - b}\")",
        "let k: i8 = -128\n    print(\"{-k}\")",
        "print(\"{narrow(200)}\")",
        "let mut p = Px { x: 250 }\n    p.x += 10\n    let v = p.x\n    print(\"{v}\")",
        "let mut t: (u8, i64) = (250, 1)\n    t.0 += 10\n    let v = t.0\n    print(\"{v}\")",
    ] {
        fs::write(&source, format!("{helpers}fn main() {{\n    {body}\n}}\n")).unwrap();
        for (profile, run) in run_native(&source, &dir) {
            let stderr = String::from_utf8_lossy(&run.stderr);
            assert_eq!(run.status.code(), Some(101), "{body} ({profile}): {stderr}");
            assert!(stderr.contains("E3021"), "{body} ({profile}): {stderr}");
        }
    }

    // The JIT reports the operation that overflowed.
    fs::write(
        &source,
        format!(
            "{helpers}test \"overflow\" {{\n    let x: u8 = 250\n    assert add(x, 10) == 4\n}}\n"
        ),
    )
    .unwrap();
    let output = avocet()
        .args(["test", "--error-format", "ai-json"])
        .arg(&source)
        .output()
        .unwrap();
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(1), "{report}");
    assert_eq!(report["diagnostics"][0]["code"], "E3021", "{report}");
    fs::remove_dir_all(dir).unwrap();
}
