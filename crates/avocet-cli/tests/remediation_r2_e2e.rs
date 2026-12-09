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

#[test]
fn native_loop_releases_heap_values_and_preserves_results() {
    verify_memory_program("remediation_r2_memory", "500040388890");
}

#[test]
fn a_million_recursive_records_are_reclaimed_iteratively() {
    verify_memory_program("remediation_r2_deferred", "1000000");
}

#[test]
fn heap_values_crossing_native_calls_are_released() {
    verify_memory_program("remediation_r2_calls", "1000013888890");
}

fn verify_memory_program(name: &str, expected: &str) {
    let avocet = env!("CARGO_BIN_EXE_avocet");
    let fixture = probe(name);
    let inline = Command::new(avocet)
        .env("AVOCET_STRICT_ALLOC_AUDIT", "1")
        .arg("test")
        .arg(&fixture)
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
            .arg(&fixture)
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
        fs::remove_file(&path).unwrap();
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
        fs::remove_file(&executable).unwrap();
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
