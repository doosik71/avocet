//! Mutable value semantics on every execution path: the JIT (native Perceus CFG bodies and the
//! tree translator), the debug AOT executable, the `--release` executable and WebAssembly. An
//! in-place update reaches only the binding it names, however the value was shared, and a
//! record that stores itself holds its old value (no pointer cycle).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate lives under <root>/crates/avocet-cli")
        .to_path_buf()
}

fn temp_path(name: &str, ext: &str) -> PathBuf {
    std::env::temp_dir().join(format!("avocet_mvs_{name}_{}{ext}", std::process::id()))
}

/// What `main` of `tests/ui/pass/mvs_value_independence.avo` prints, one value per line.
const EXPECTED: [&str; 16] = [
    "12", "az", "19", "15", "15", "19", "17", "23", "1101", "1251", "1497", "10099", "18", "2103",
    "212", "3",
];

fn output_lines(output: &std::process::Output) -> Vec<String> {
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .collect()
}

#[test]
fn updates_reach_only_the_binding_they_name_on_every_native_path() {
    let avocet = env!("CARGO_BIN_EXE_avocet");
    let fixture = workspace_root().join("tests/ui/pass/mvs_value_independence.avo");

    // Every body is native, so the strict audit sees each heap value released (MEM-8-1).
    let tests = Command::new(avocet)
        .env("AVOCET_STRICT_ALLOC_AUDIT", "1")
        .arg("test")
        .arg(&fixture)
        .output()
        .unwrap();
    let report = output_lines(&tests).join("\n");
    assert!(report.contains("2 passed; 0 failed"), "{report}");

    let jit = Command::new(avocet)
        .arg("run")
        .arg(&fixture)
        .output()
        .unwrap();
    assert_eq!(output_lines(&jit), EXPECTED);

    let exe = temp_path("independence", std::env::consts::EXE_SUFFIX);
    for flags in [&[][..], &["--release"][..]] {
        let build = Command::new(avocet)
            .arg("build")
            .args(flags)
            .arg(&fixture)
            .arg("-o")
            .arg(&exe)
            .output()
            .unwrap();
        assert!(
            build.status.success(),
            "{flags:?}: {}",
            String::from_utf8_lossy(&build.stderr)
        );
        let run = Command::new(&exe).output().unwrap();
        fs::remove_file(&exe).unwrap();
        assert_eq!(output_lines(&run), EXPECTED, "{flags:?}");
    }
}

#[test]
fn release_llvm_ir_copies_shared_values_through_the_runtime() {
    let avocet = env!("CARGO_BIN_EXE_avocet");
    let fixture = workspace_root().join("tests/ui/pass/mvs_value_independence.avo");
    let exe = temp_path("release_ir", std::env::consts::EXE_SUFFIX);
    let ll = temp_path("release_ir", ".ll");
    let build = Command::new(avocet)
        .args(["build", "--release"])
        .arg(&fixture)
        .arg("-o")
        .arg(&exe)
        .arg("--emit-llvm-ir")
        .arg(&ll)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let ir = fs::read_to_string(&ll).unwrap();
    let _ = fs::remove_file(&exe);
    let _ = fs::remove_file(&ll);
    assert!(
        ir.contains("declare ptr @avocet_cow_record(ptr, i64, i64)"),
        "{ir}"
    );
    assert!(ir.contains("call ptr @avocet_cow_record("), "{ir}");
    assert!(ir.contains("call ptr @avocet_cow_list("), "{ir}");
}

#[test]
fn webassembly_copies_a_shared_record_before_updating_it() {
    let avocet = env!("CARGO_BIN_EXE_avocet");
    let fixture = workspace_root().join("tests/wasm/mvs_cow.avo");
    let wasm = temp_path("cow", ".wasm");
    let build = Command::new(avocet)
        .args(["build", "--target=wasm32-wasip2", "-o"])
        .arg(&wasm)
        .arg(&fixture)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );

    let node_ok = Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    assert!(
        node_ok || std::env::var("CI").is_err(),
        "node.js runtime expected for WASM host verification"
    );
    if node_ok {
        let run = Command::new("node")
            .args([
                "--input-type=module",
                "-e",
                "import fs from 'node:fs';
                 const { instance } = await WebAssembly.instantiate(fs.readFileSync(process.argv[1]), {});
                 const e = instance.exports;
                 console.log(`${e.shared_update(7n)} ${e.unique_update(7n)}`);",
            ])
            .arg(&wasm)
            .output()
            .unwrap();
        // `a` keeps x = 7 while its copy `b` takes x = 10; the unique record changes in place.
        assert_eq!(output_lines(&run), ["710 82"]);
    }
    for ext in ["wasm", "wit", "component.wasm"] {
        let _ = fs::remove_file(wasm.with_extension(ext));
    }
}
