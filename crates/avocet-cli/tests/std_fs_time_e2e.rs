//! Week 50 `std.fs` / `std.path` / `std.time` end-to-end suite. CI runs it on Linux, macOS
//! and Windows.
//!
//! 1. The file, path and clock tests pass on the Cranelift JIT (`avocet test`).
//! 2. The file-report recipe prints the same report from Debug (Cranelift AOT) and `--release`
//!    native binaries, and cleans up after itself.
//! 3. `wasm32-wasip2` builds that use these modules fail with a clear error instead of
//!    producing a module that silently returns zeros.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate lives under <root>/crates/avocet-cli")
        .to_path_buf()
}

fn avocet() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_avocet"));
    cmd.current_dir(workspace_root());
    cmd
}

fn assert_success(out: &Output, what: &str) {
    assert!(
        out.status.success(),
        "{what} failed ({:?})\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n")
}

const RECIPE: &str = "docs/examples/recipes/11-file-report.avo";

#[test]
fn file_path_and_clock_tests_pass_on_the_jit() {
    for (file, tests) in [("tests/ui/pass/std_fs_path_time.avo", 5), (RECIPE, 1)] {
        let out = avocet().args(["test", file]).output().unwrap();
        assert_success(&out, &format!("avocet test {file}"));
        assert!(
            stdout(&out).contains(&format!("{tests} passed; 0 failed")),
            "{file}: {}",
            stdout(&out)
        );
    }
}

#[test]
fn file_report_recipe_matches_between_debug_and_release_binaries() {
    let expected = "\
file=requests.csv ext=csv entries=5
total=350ms slow=search,search,upload
listing=requests.csv
missing=NotFound
cleaned=true exists=false fast=true
";
    let debug = avocet().args(["run", RECIPE]).output().unwrap();
    assert_success(&debug, "avocet run (debug)");
    assert_eq!(stdout(&debug), expected);
    let release = avocet()
        .args(["run", "--release", RECIPE])
        .output()
        .unwrap();
    assert_success(&release, "avocet run --release");
    assert_eq!(stdout(&release), expected);
}

#[test]
fn wasm_builds_reject_std_fs_and_std_time_clearly() {
    let out_wasm =
        std::env::temp_dir().join(format!("avocet_w50_report_{}.wasm", std::process::id()));
    let out = avocet()
        .args(["build", "--target", "wasm32-wasip2", RECIPE, "-o"])
        .arg(&out_wasm)
        .output()
        .unwrap();
    assert!(!out.status.success(), "the WASM build must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("is not available on wasm32-wasip2 yet"),
        "{stderr}"
    );
    assert!(!out_wasm.exists());
}
