use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use object::{Object, ObjectSymbol};

fn probe(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/ui/pass")
        .join(name)
        .with_extension("avo")
}

fn remove_executable(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        // Windows may briefly retain a handle after the child exits.
        const ERROR_SHARING_VIOLATION: i32 = 32;
        for _ in 0..40 {
            match fs::remove_file(path) {
                Err(error) if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => {
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                result => return result,
            }
        }
    }
    fs::remove_file(path)
}

#[cfg(windows)]
#[test]
fn executable_cleanup_retries_a_sharing_violation() {
    use std::os::windows::fs::OpenOptionsExt;
    use std::time::Duration;

    let path = std::env::temp_dir().join(format!("avocet_r2_locked_{}.exe", std::process::id()));
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(&path)
        .unwrap();
    assert_eq!(fs::remove_file(&path).unwrap_err().raw_os_error(), Some(32));
    let unlock = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        drop(file);
    });
    let removed = remove_executable(&path);
    unlock.join().unwrap();
    removed.unwrap();
}

#[test]
fn native_loop_releases_heap_values_and_preserves_results() {
    verify_memory_program("remediation_r2_memory", "500040388890");
}

#[test]
fn a_million_recursive_records_are_reclaimed_iteratively() {
    verify_memory_program("remediation_r2_deferred", "1000000");
}

#[test]
fn copy_on_write_copies_are_released() {
    // Shared records and lists copied before an update, a record that stores itself and a
    // replaced heap field: every copy and displaced value is released.
    verify_memory_program("remediation_r2_cow", "10014913950000");
}

#[test]
fn unchecked_unique_list_loop_preserves_results() {
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/benchmarks/cpu/cow_loop.avo");
    verify_memory_fixture(&fixture, "30000000");
}

#[test]
fn heap_values_crossing_native_calls_are_released() {
    verify_memory_program("remediation_r2_calls", "1000013888890");
}

#[test]
fn builtin_method_results_are_released() {
    verify_memory_program("remediation_r2_methods", "246888890");
}

#[test]
fn contracted_native_functions_release_heap_values() {
    verify_memory_program("remediation_r2_contracts", "500005500000");
}

#[test]
fn optional_result_and_enum_boxes_are_released() {
    verify_memory_program("remediation_r2_results", "13124075");
}

#[test]
fn match_bindings_and_boxes_are_released() {
    verify_memory_program("remediation_r2_match", "20109782");
}

#[test]
fn generic_instances_and_f64_values_are_released() {
    verify_memory_program("remediation_r2_generics", "20333332");
}

#[test]
fn methods_and_invariant_records_are_released() {
    verify_memory_program("remediation_r2_impls", "44359997");
}

#[test]
fn mut_arguments_and_defer_bodies_are_released() {
    verify_memory_program("remediation_r2_mut", "26000000");
}

#[test]
fn list_loops_and_reused_records_are_released() {
    verify_memory_program("remediation_r2_loops", "38333306");
}

#[test]
fn field_defaults_and_element_updates_are_released() {
    verify_memory_program("remediation_r2_updates", "76999997");
}

#[test]
fn tuples_and_boxed_lists_are_released() {
    verify_memory_program("remediation_r2_tuples", "87392843");
}

#[test]
fn character_loops_and_checked_field_updates_are_released() {
    verify_memory_program("remediation_r2_checked", "64999994");
}

#[test]
fn nested_records_are_released() {
    verify_memory_program("remediation_r2_nested", "29777786");
}

#[test]
fn integer_widths_are_released() {
    verify_memory_program("remediation_r2_widths", "6999999");
}

#[test]
fn std_collections_are_released() {
    verify_memory_program("remediation_r2_collections", "20085000");
}

#[test]
fn std_paths_and_times_are_released() {
    verify_memory_program("remediation_r2_sys", "1820181215");
}

#[test]
fn refutable_loops_are_released() {
    verify_memory_program("remediation_r2_patterns", "11749994");
}

#[test]
fn arena_pools_release_their_values() {
    verify_memory_program("remediation_r2_arena", "14453302");
}

#[test]
fn contracted_updates_are_released() {
    verify_memory_program("remediation_r2_ensures", "3000102");
}

#[test]
fn consumed_receivers_are_released() {
    verify_memory_program("remediation_r2_receivers", "4000101");
}

/// Week 53 (MEM-8-1): path updates, string literal stores, lists of lists, tuples holding a
/// list, enums with record and list payloads, optional-chain loops, FBIP reuse with an
/// optional self field and shadowed pattern bindings are emitted natively and released.
#[test]
fn native_coverage_forms_are_released() {
    verify_memory_program(
        "remediation_r2_coverage",
        "4103-1004-312-279-2512-azb-1259-3270-23-ab01",
    );
}

/// A native loop in one package releases the strings and lists that functions of a package
/// it depends on return.
#[test]
fn values_returned_across_packages_are_released() {
    let avocet = env!("CARGO_BIN_EXE_avocet");
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/workspaces/remediation_r2_modules");
    let root = std::env::temp_dir().join(format!("avocet_r2_modules_{}", std::process::id()));
    for file in [
        "Avocet.toml",
        "geo/Avocet.toml",
        "geo/src/lib.avo",
        "app/Avocet.toml",
        "app/src/main.avo",
    ] {
        let dest = root.join(file);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::copy(fixture.join(file), dest).unwrap();
    }
    let manifest = root.join("Avocet.toml");
    let checked = Command::new(avocet)
        .args(["check", "--dump-mir", "--manifest-path"])
        .arg(&manifest)
        .output()
        .unwrap();
    assert!(checked.status.success(), "{checked:?}");
    let dump = String::from_utf8(checked.stdout).unwrap();
    assert!(dump.contains("drop_reuse(c)"), "{dump}");
    assert!(dump.contains("drop_reuse(self)"), "{dump}");
    assert!(dump.contains("geo.Counter::step(counter)"), "{dump}");
    assert!(!dump.contains("dup(counter)"), "{dump}");
    assert!(dump.contains("dup(original)"), "{dump}");
    let coverage = Command::new(avocet)
        .env("AVOCET_STRICT_ALLOC_AUDIT", "1")
        .args(["check", "--error-format", "ai-json", "--manifest-path"])
        .arg(&manifest)
        .output()
        .unwrap();
    let coverage_report: serde_json::Value = serde_json::from_slice(&coverage.stdout).unwrap();
    assert!(coverage.status.success(), "{coverage_report}");
    assert_eq!(
        coverage_report["summary"]["warnings"], 0,
        "{coverage_report}"
    );
    let inline = Command::new(avocet)
        .env("AVOCET_STRICT_ALLOC_AUDIT", "1")
        .arg("test")
        .arg("--manifest-path")
        .arg(&manifest)
        .output()
        .unwrap();
    assert!(
        inline.status.success(),
        "{}
{}",
        String::from_utf8_lossy(&inline.stdout),
        String::from_utf8_lossy(&inline.stderr),
    );
    // `app` is the package directory, so the executable needs another name.
    let path = root.join(format!("app-bin{}", std::env::consts::EXE_SUFFIX));
    for flags in [&[][..], &["--release"][..]] {
        let build = Command::new(avocet)
            .arg("build")
            .args(flags)
            .arg("--manifest-path")
            .arg(&manifest)
            .args(["-p", "app", "-o"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            build.status.success(),
            "{}",
            String::from_utf8_lossy(&build.stderr)
        );
        let run = Command::new(&path).output().unwrap();
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
        let stdout = String::from_utf8_lossy(&run.stdout);
        assert_eq!(stdout.lines().last().unwrap_or_default().trim(), "15890000");
    }
    let _ = fs::remove_dir_all(&root);
}

/// A violated contract or invariant in a natively lowered function must still fail: the
/// inline test reports the diagnostic and the native executable exits with status 101.
#[test]
fn native_functions_keep_contract_and_invariant_checks() {
    let source = fs::read_to_string(probe("remediation_r2_contracts")).unwrap();
    let invariant = "struct Reading {
    pub celsius: i64
    pub label: str
    invariant celsius >= -273
}

fn make(celsius: i64) -> i64 {
    let label = \"t{celsius}\"
    let reading = Reading { celsius: celsius, label: label }
    return reading.celsius
}

pub fn main() {
    print(make(0 - 300))
}

test \"construction checks the invariant\" {
    assert make(0 - 300) == 0 - 300
}
";
    let cases = [
        (
            "requires",
            source
                .replace("print(audit(1000000, 0))", "print(audit(3, 0 - 2))")
                .replace("audit(1000, 0) == 505500", "audit(3, 0 - 2) == 0"),
            "E3012",
        ),
        (
            "ensures",
            source.replace(
                "ensures result.balance == deposit",
                "ensures result.balance == deposit + 1",
            ),
            "E3013",
        ),
        ("invariant", invariant.to_string(), "E3014"),
    ];
    let avocet = env!("CARGO_BIN_EXE_avocet");
    for (name, text, code) in cases {
        assert_ne!(text, source, "{name}: case was not rewritten");
        let base = std::env::temp_dir().join(format!("avocet_r2_{name}_{}", std::process::id()));
        let input = base.with_extension("avo");
        fs::write(&input, &text).unwrap();
        let inline = Command::new(avocet)
            .arg("test")
            .arg(&input)
            .output()
            .unwrap();
        let report = format!(
            "{}{}",
            String::from_utf8_lossy(&inline.stdout),
            String::from_utf8_lossy(&inline.stderr)
        );
        assert!(!inline.status.success(), "{name}: {report}");
        assert!(report.contains(code), "{name}: expected {code}\n{report}");

        let executable = base.with_extension(if cfg!(windows) { "exe" } else { "" });
        let build = Command::new(avocet)
            .args(["build", "--release", "-o"])
            .arg(&executable)
            .arg(&input)
            .output()
            .unwrap();
        assert!(
            build.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&build.stderr)
        );
        let run = Command::new(&executable).output().unwrap();
        remove_executable(&executable).unwrap();
        fs::remove_file(&input).unwrap();
        assert_eq!(run.status.code(), Some(101), "{name}");
    }
}

/// A test body that only calls native functions is lowered natively too: string literals and
/// heap results it handles are released, and a failed `assert` still reports E3099.
#[test]
fn native_test_bodies_release_values_and_report_assertions() {
    let source = fs::read_to_string(probe("remediation_r2_results")).unwrap();
    let avocet = env!("CARGO_BIN_EXE_avocet");
    let run = |name: &str, tests: &str| {
        let input = std::env::temp_dir()
            .join(format!("avocet_r2_body_{name}_{}", std::process::id()))
            .with_extension("avo");
        fs::write(
            &input,
            format!(
                "{source}
{tests}"
            ),
        )
        .unwrap();
        let output = Command::new(avocet)
            .env("AVOCET_STRICT_ALLOC_AUDIT", "1")
            .arg("test")
            .arg(&input)
            .output()
            .unwrap();
        fs::remove_file(&input).unwrap();
        let report = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        (output.status.success(), report)
    };

    let (passed, report) = run(
        "pass",
        "test \"literal arguments\" {
    let word = \"abc\"
    assert checked_or(word, 1, -1) == 9
    assert checked_or(\"x\", 1, -1) == -1
    assert (first_label(4) ?? \"none\") == \"ITEM-4\"
}
",
    );
    assert!(passed, "{report}");

    let (passed, report) = run(
        "fail",
        "test \"wrong length\" {
    let word = pick(3)
    assert word.len() == 4, \"length mismatch\"
}
",
    );
    assert!(!passed, "{report}");
    assert!(
        report.contains("E3099") && report.contains("length mismatch"),
        "{report}"
    );
    assert!(!report.contains("memory audit failed"), "{report}");
}

fn verify_memory_program(name: &str, expected: &str) {
    verify_memory_fixture(&probe(name), expected);
}

fn verify_memory_fixture(fixture: &Path, expected: &str) {
    let avocet = env!("CARGO_BIN_EXE_avocet");
    let name = fixture.file_stem().unwrap().to_str().unwrap();
    let inline = Command::new(avocet)
        .env("AVOCET_STRICT_ALLOC_AUDIT", "1")
        .arg("test")
        .arg(fixture)
        .output()
        .unwrap();
    assert!(
        inline.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&inline.stdout),
        String::from_utf8_lossy(&inline.stderr),
    );

    let path = std::env::temp_dir().join(format!(
        "avocet_{name}_{}{}",
        std::process::id(),
        std::env::consts::EXE_SUFFIX,
    ));
    for flags in [&[][..], &["--release"][..]] {
        let build = Command::new(avocet)
            .arg("build")
            .args(flags)
            .arg(fixture)
            .arg("-o")
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            build.status.success(),
            "{}",
            String::from_utf8_lossy(&build.stderr)
        );

        let run = Command::new(&path).output().unwrap();
        remove_executable(&path).unwrap();
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
        let stdout = String::from_utf8_lossy(&run.stdout);
        assert_eq!(stdout.lines().last().unwrap_or_default().trim(), expected);
    }
}

#[test]
fn contracted_fbip_leaf_preserves_preconditions_and_reuses_the_unique_argument() {
    let avocet = env!("CARGO_BIN_EXE_avocet");
    let input = probe("remediation_r2_contract_fbip");
    let base = std::env::temp_dir().join(format!("avocet_r2_contract_{}", std::process::id()));
    let obj = base.with_extension("o");
    let object_build = Command::new(avocet)
        .args(["build", "--emit-obj", "-o"])
        .arg(&obj)
        .arg(&input)
        .output()
        .unwrap();
    assert!(
        object_build.status.success(),
        "{}",
        String::from_utf8_lossy(&object_build.stderr)
    );
    let bytes = fs::read(&obj).unwrap();
    fs::remove_file(&obj).unwrap();
    let artifact = object::File::parse(bytes.as_slice()).unwrap();
    assert!(
        artifact
            .symbols()
            .any(|s| s.name().is_ok_and(|name| name.ends_with("_bump_unique")))
    );

    let executable = base.with_extension(if cfg!(windows) { "exe" } else { "" });
    let negative = base.with_extension("avo");
    let source = fs::read_to_string(&input).unwrap();
    fs::write(
        &negative,
        source.replace("print(bump_loop(1))", "print(bump_loop(0))"),
    )
    .unwrap();
    for (source, code, expected) in [(&input, 0, "1000007"), (&negative, 101, "")] {
        let build = Command::new(avocet)
            .args(["build", "--release", "-o"])
            .arg(&executable)
            .arg(source)
            .output()
            .unwrap();
        assert!(
            build.status.success(),
            "{}",
            String::from_utf8_lossy(&build.stderr)
        );
        let run = Command::new(&executable).output().unwrap();
        remove_executable(&executable).unwrap();
        assert_eq!(
            run.status.code(),
            Some(code),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), expected);
    }
    fs::remove_file(negative).unwrap();
}
