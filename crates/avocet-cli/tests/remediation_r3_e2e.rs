//! Week 51 (remediation R3-1): language features that `check` accepted now run, with the same
//! output from the JIT (`avocet test`) and from Debug and Release executables.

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
            &["boxed 4 1 x", "small"],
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
    // Generic records stay on the tree path until MEM-8 (Week 53), so only the first fixture
    // runs under the strict allocation audit.
    for (name, strict) in [
        ("remediation_r3_lang.avo", true),
        ("remediation_r3_generic_struct.avo", false),
    ] {
        let mut command = avocet();
        if strict {
            command.env("AVOCET_STRICT_ALLOC_AUDIT", "1");
        }
        let output = command.arg("test").arg(fixture(name)).output().unwrap();
        assert!(output.status.success(), "{name}: {}", text(&output));
        assert!(!text(&output).contains("memory audit failed"), "{name}");
    }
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
