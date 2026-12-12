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
    // These fixtures also serve parser, HIR or MIR suites. Pin their CLI diagnostics so a
    // previously runnable fixture cannot silently fall out of the strict execution gate.
    let mut check_diagnostics = std::collections::BTreeMap::from([
        ("async_await_and_defer_user.avo", "E4017"),
        ("async_scope_dashboard.avo", "E4017"),
        ("bank_alias.avo", "E2041"),
        ("calls_fields_indices.avo", "E4001"),
        ("collections_and_optional_coalesce.avo", "E4017"),
        ("ebnf_full_coverage.avo", "E4017"),
        ("for_and_defer_control_flow.avo", "E4017"),
        ("let_mut_and_types.avo", "E4001"),
        ("mvs_disjoint_field_and_index.avo", "E4017"),
        ("newline_disambiguation.avo", "E4001"),
    ]);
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

        // This fixture deliberately exercises structural equality in the tree emitter.
        let strict = if name == "structural_eq_conditions.avo" {
            "0"
        } else {
            "1"
        };
        let check = avocet()
            .env("AVOCET_STRICT_ALLOC_AUDIT", strict)
            .args(["check", "--error-format", "ai-json"])
            .arg(&path)
            .output()
            .unwrap();
        let checked = report(&check);
        if let Some(expected) = check_diagnostics.remove(name) {
            assert_eq!(check.status.code(), Some(1), "{name}: {checked}");
            assert!(
                checked["diagnostics"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|d| { d["severity"] == "error" && d["code"] == expected }),
                "{name}: {checked}"
            );
            continue;
        }
        assert!(check.status.success(), "{name}: {checked}");

        let test = avocet()
            .env("AVOCET_STRICT_ALLOC_AUDIT", strict)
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
    assert!(check_diagnostics.is_empty(), "{check_diagnostics:?}");
}

#[test]
fn strict_check_diagnoses_heap_values_in_u64_tree_bodies() {
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/ui/pass/structural_eq_conditions.avo");
    let checked = avocet()
        .env("AVOCET_STRICT_ALLOC_AUDIT", "1")
        .args(["check", "--error-format", "ai-json"])
        .arg(source)
        .output()
        .unwrap();
    let report = report(&checked);
    assert_eq!(checked.status.code(), Some(1), "{report}");
    let diagnostics = report["diagnostics"].as_array().unwrap();
    assert_eq!(diagnostics.len(), 4, "{report}");
    assert!(
        diagnostics.iter().all(|diagnostic| {
            diagnostic["code"] == "E4017"
                && diagnostic["spans"][0]["role"] == "primary"
                && diagnostic["message"]
                    == "Strict allocation auditing cannot track heap values in a body with u64 bindings."
                && diagnostic["patches"][0]["safe_auto_apply"] == false
                && diagnostic["patches"][0]["edits"].is_null()
        }),
        "{report}"
    );
}

#[test]
fn unsupported_map_iteration_has_source_scoped_review_guidance() {
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/ui/pass/for_and_defer_control_flow.avo");
    let checked = avocet()
        .args(["check", "--error-format", "ai-json"])
        .arg(source)
        .output()
        .unwrap();
    let report = report(&checked);
    assert_eq!(checked.status.code(), Some(1), "{report}");
    assert_eq!(report["summary"]["auto_fixable"], 0, "{report}");
    let diag = &report["diagnostics"][0];
    assert_eq!(diag["code"], "E4017", "{report}");
    assert!(
        diag["spans"][0]["snippet"]
            .as_str()
            .unwrap()
            .contains("for (label, weight) in weights"),
        "{report}"
    );
    let guidance = &diag["patches"][0];
    assert_eq!(guidance["safe_auto_apply"], false, "{report}");
    assert!(guidance["edits"].is_null(), "{report}");
    assert!(
        guidance["hint"].as_str().unwrap().contains("list of keys"),
        "{report}"
    );
}

#[test]
fn strict_check_reports_other_heap_bodies_selected_for_the_tree_emitter() {
    let dir = std::env::temp_dir().join(format!("avocet_strict_coverage_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("coverage.avo");
    fs::write(
        &file,
        "fn legacy(d: i64) -> i64 {\n    let value = \"number {d}\"\n    return value.len() / d\n}\n\nfn native(n: i64) -> str {\n    return \"number {n}\"\n}\n",
    )
    .unwrap();
    for (strict, count) in [("1", 1), ("0", 0)] {
        let checked = avocet()
            .env("AVOCET_STRICT_ALLOC_AUDIT", strict)
            .args(["check", "--error-format", "ai-json"])
            .arg(&file)
            .output()
            .unwrap();
        let report = report(&checked);
        assert!(checked.status.success(), "{report}");
        let diagnostics = report["diagnostics"].as_array().unwrap();
        assert_eq!(diagnostics.len(), count, "{report}");
        if let Some(diagnostic) = diagnostics.first() {
            assert_eq!(diagnostic["code"], "W4019", "{report}");
            assert_eq!(diagnostic["severity"], "warning", "{report}");
            assert_eq!(diagnostic["spans"][0]["line"], 1, "{report}");
        }
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn methods_on_locals_named_like_builtin_callees_run_natively() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/ui/pass/locals_named_value_task_py.avo");
    let dir = std::env::temp_dir().join(format!("avocet_r1_names_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let executable = dir.join(format!("main{}", std::env::consts::EXE_SUFFIX));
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
            "{flags:?}: {}",
            String::from_utf8_lossy(&build.stderr)
        );
        let run = Command::new(&executable).output().unwrap();
        assert!(run.status.success(), "{flags:?}: {run:?}");
        assert_eq!(
            String::from_utf8_lossy(&run.stdout).replace("\r\n", "\n"),
            "     255 11111111 000000ff\n3\n3\n  42|2a\n3\n",
            "{flags:?}"
        );
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn check_accepts_std_par_kernels_that_run_reduces() {
    let dir = std::env::temp_dir().join(format!("avocet_r1_par_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("main.avo");
    fs::write(
        &path,
        "pub fn main() {\n    let xs: [f32] = [1.0, 2.0]\n    let ys: [f32] = [3.0, 4.0]\n    let p = std.par.zip_map(xs, ys, |x, y| x * y)\n    let z: f32 = 0.0\n    print(\"{p.fold(z, |a, b| a + b)}\")\n    let q = std.par.map(xs, |x| x * 2.0)\n    print(q.len)\n}\n",
    )
    .unwrap();
    let check = avocet().arg("check").arg(&path).output().unwrap();
    assert!(check.status.success(), "{check:?}");
    let run = avocet().arg("run").arg(&path).output().unwrap();
    assert!(run.status.success(), "{run:?}");
    assert_eq!(
        String::from_utf8_lossy(&run.stdout).replace("\r\n", "\n"),
        "11\n2\n"
    );
    fs::remove_dir_all(dir).unwrap();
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
