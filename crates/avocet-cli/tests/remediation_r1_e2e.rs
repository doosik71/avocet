use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn avocet() -> Command {
    Command::new(env!("CARGO_BIN_EXE_avocet"))
}

fn report(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid AI-JSON ({e}):\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

#[test]
fn checked_ui_fixtures_can_execute_inline_tests() {
    let pass = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/ui/pass");
    for entry in fs::read_dir(pass).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap();
        // These require system headers or a Python installation. The FFI suites exercise
        // equivalent fixtures when those dependencies are available.
        if !name.ends_with(".avo")
            || matches!(
                name,
                "ffi_sqlite_pinning.avo" | "jit_ffi_libc.avo" | "jit_ffi_python.avo"
            )
        {
            continue;
        }

        let check = avocet()
            .args(["check", "--error-format", "ai-json"])
            .arg(&path)
            .output()
            .unwrap();
        let checked = report(&check);
        if !check.status.success() {
            assert_eq!(check.status.code(), Some(1), "{name}: {checked}");
            assert!(
                checked["diagnostics"].as_array().unwrap().iter().any(|d| {
                    d["severity"] == "error"
                        && d["code"].as_str().is_some_and(|c| c.starts_with('E'))
                }),
                "{name}: {checked}"
            );
            continue;
        }

        let test = avocet()
            .args(["test", "--error-format", "ai-json"])
            .arg(&path)
            .output()
            .unwrap();
        let tested = report(&test);
        if name == "bank_contract.avo" {
            assert_eq!(test.status.code(), Some(1), "{tested}");
            assert_eq!(tested["diagnostics"][0]["code"], "E3012", "{tested}");
        } else {
            assert!(test.status.success(), "{name}: {tested}");
        }
    }
}

#[test]
fn native_executables_report_zero_divisors_and_invalid_structs() {
    let dir = std::env::temp_dir().join(format!("avocet_r1_aot_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("main.avo");
    let executable = dir.join(if cfg!(windows) { "main.exe" } else { "main" });

    for (body, code) in [
        ("let x = 10 / zero()\n    print(x)", "E3020"),
        ("let x = 10 % zero()\n    print(x)", "E3020"),
        ("let mut x = 10\n    x /= zero()\n    print(x)", "E3020"),
        ("let x = Gauge { level: -1 }\n    print(x.level)", "E3014"),
        ("let mut x = Gauge { level: 1 }\n    x.level = -1", "E3014"),
        (
            "let x = Gauge { level: 1 }\n    let y = update(x)\n    print(y.level)",
            "E3014",
        ),
    ] {
        fs::write(
            &path,
            format!("fn zero() -> i64 {{ return 0 }}\nstruct Gauge {{\n    pub level: i64\n    invariant level >= 0\n}}\nfn update(g: Gauge) -> Gauge {{ return Gauge {{ level: g.level - 2 }} }}\npub fn main() {{\n    {body}\n}}\n"),
        ).unwrap();
        for flags in [&[][..], &["--release"][..]] {
            let build = avocet()
                .arg("build")
                .args(flags)
                .arg("-o")
                .arg(&executable)
                .arg(&path)
                .output()
                .unwrap();
            assert!(
                build.status.success(),
                "build {body}: {}",
                String::from_utf8_lossy(&build.stderr)
            );
            let run = Command::new(&executable).output().unwrap();
            let stderr = String::from_utf8_lossy(&run.stderr);
            assert_eq!(run.status.code(), Some(101), "{body}: {stderr}");
            assert!(stderr.contains(code), "{body}: {stderr}");
        }
    }
    fs::remove_dir_all(dir).unwrap();
}
