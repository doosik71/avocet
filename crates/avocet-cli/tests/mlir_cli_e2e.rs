use std::path::Path;
use std::process::Command;

fn avocet_bin() -> &'static str {
    env!("CARGO_BIN_EXE_avocet")
}

fn workspace_root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate lives under <root>/crates/avocet-cli")
        .to_path_buf()
}

#[cfg(feature = "mlir")]
#[test]
fn cli_emit_mlir_outputs_verified_avocet_dialect_ir() {
    let sample = workspace_root()
        .join("tests")
        .join("ui")
        .join("pass")
        .join("bank_contract.avo");
    let out = Command::new(avocet_bin())
        .args(["emit-mlir", &sample.to_string_lossy(), "--verify"])
        .output()
        .expect("failed to execute avocet emit-mlir");
    assert!(
        out.status.success(),
        "avocet emit-mlir failed:\nstderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("module @bank_contract {"));
    assert!(stdout.contains("\"avocet.assume\"("));
    assert!(stdout.contains("\"avocet.assert\"("));
    assert!(stdout.contains("avocet.noalias = true"));
}

#[cfg(feature = "mlir")]
#[test]
fn cli_emit_mlir_lower_scf_eliminates_loop_bounds_checks() {
    let sample = workspace_root()
        .join("tests")
        .join("ui")
        .join("pass")
        .join("mlir_contract_loop_bce.avo");
    let out = Command::new(avocet_bin())
        .args([
            "emit-mlir",
            &sample.to_string_lossy(),
            "--lower-scf",
            "--verify",
        ])
        .output()
        .expect("failed to execute avocet emit-mlir --lower-scf");
    assert!(
        out.status.success(),
        "avocet emit-mlir --lower-scf failed:\nstderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("scf.for "));
    assert!(stdout.contains("memref.load "));
    assert!(stdout.contains("memref<?xf64>"));
    assert!(!stdout.contains("avocet.bounds_trap"));
}

#[cfg(not(feature = "mlir"))]
#[test]
fn cli_emit_mlir_reports_feature_hint_when_mlir_disabled() {
    let sample = workspace_root()
        .join("tests")
        .join("ui")
        .join("pass")
        .join("bank_contract.avo");
    let out = Command::new(avocet_bin())
        .args(["emit-mlir", &sample.to_string_lossy()])
        .output()
        .expect("failed to execute avocet emit-mlir");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--features mlir"),
        "expected --features mlir hint, got: {stderr}"
    );
}
