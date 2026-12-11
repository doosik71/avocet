use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

fn cli() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_avocet"));
    command.current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."));
    command
}

fn temp_dir(label: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "avocet-week69-{label}-{}-{nonce}",
        std::process::id()
    ))
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn doc_generates_standard_library_html_and_llms_index() {
    let output_dir = temp_dir("doc");
    let result = cli()
        .args(["doc", "--stdlib", "--output"])
        .arg(&output_dir)
        .output()
        .unwrap();
    assert_success(&result);

    let index = fs::read_to_string(output_dir.join("index.html")).unwrap();
    let arena = fs::read_to_string(output_dir.join("std_arena.html")).unwrap();
    let core = fs::read_to_string(output_dir.join("std_core.html")).unwrap();
    let collections = fs::read_to_string(output_dir.join("std_collections.html")).unwrap();
    let fs_api = fs::read_to_string(output_dir.join("std_fs.html")).unwrap();
    let llms = fs::read_to_string(output_dir.join("llms.txt")).unwrap();
    assert!(index.contains("std_tensor.html"));
    assert!(index.contains("std_core.html"));
    assert!(core.contains("parse_int"));
    assert!(collections.contains("sort_by"));
    assert!(fs_api.contains("std.fs.read_text"));
    assert!(arena.contains("Invariant"));
    assert!(arena.contains("pub fn insert"));
    assert!(llms.contains("## `std.tensor`"));
    assert!(llms.contains("```avocet"));
    let _ = fs::remove_dir_all(output_dir);
}

#[test]
fn local_registry_publish_add_and_checksum_validation_work() {
    let root = temp_dir("registry");
    let registry = root.join("registry");
    let consumer = root.join("consumer");
    let published_manifest = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/examples/packages/arithmetic/Avocet.toml");

    let publish = cli()
        .args(["pkg", "publish", "--manifest-path"])
        .arg(&published_manifest)
        .args(["--registry"])
        .arg(&registry)
        .output()
        .unwrap();
    assert_success(&publish);

    let init = cli()
        .args(["pkg", "init"])
        .arg(&consumer)
        .args(["--name", "registry_consumer"])
        .output()
        .unwrap();
    assert_success(&init);

    let add = cli()
        .args([
            "pkg",
            "add",
            "arithmetic",
            "--version",
            "0.1.0",
            "--registry",
        ])
        .arg(&registry)
        .args(["--manifest-path"])
        .arg(consumer.join("Avocet.toml"))
        .output()
        .unwrap();
    assert_success(&add);
    let manifest = fs::read_to_string(consumer.join("Avocet.toml")).unwrap();
    let lock = fs::read_to_string(consumer.join("Avocet.lock")).unwrap();
    assert!(manifest.contains("version = \"0.1.0\""));
    assert!(lock.contains("name = \"arithmetic\""));

    fs::write(
        registry.join("packages/arithmetic/0.1.0/src/extended.avo"),
        "pub fn power(a: i64, b: i64) -> i64 { return 0 }\n",
    )
    .unwrap();
    let tampered = cli()
        .args([
            "pkg",
            "add",
            "arithmetic",
            "--version",
            "0.1.0",
            "--registry",
        ])
        .arg(&registry)
        .args(["--manifest-path"])
        .arg(consumer.join("Avocet.toml"))
        .output()
        .unwrap();
    assert!(!tampered.status.success());
    assert!(String::from_utf8_lossy(&tampered.stderr).contains("checksum mismatch"));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn repeated_manifest_build_reuses_cached_output_and_source_edits_invalidate_it() {
    let root = temp_dir("build-cache");
    let init = cli()
        .args(["pkg", "init"])
        .arg(&root)
        .args(["--name", "cached_app"])
        .output()
        .unwrap();
    assert_success(&init);
    let manifest = root.join("Avocet.toml");

    let first = cli()
        .args(["build", "--manifest-path"])
        .arg(&manifest)
        .output()
        .unwrap();
    assert_success(&first);
    assert!(String::from_utf8_lossy(&first.stdout).contains("Built [debug]"));

    let second = cli()
        .args(["build", "--manifest-path"])
        .arg(&manifest)
        .output()
        .unwrap();
    assert_success(&second);
    assert!(String::from_utf8_lossy(&second.stdout).contains("Reused cached [debug]"));

    let entry = root.join("src/main.avo");
    let source = fs::read_to_string(&entry).unwrap();
    fs::write(
        &entry,
        format!("{source}\n// force a new package checksum\n"),
    )
    .unwrap();
    let changed = cli()
        .args(["build", "--manifest-path"])
        .arg(&manifest)
        .output()
        .unwrap();
    assert_success(&changed);
    assert!(String::from_utf8_lossy(&changed.stdout).contains("Built [debug]"));
    let _ = fs::remove_dir_all(root);
}
