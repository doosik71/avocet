//! Week 29 Release Mode Native Binary E2E Tests (`avocet build --release` & `avocet run --release`).

use std::fs;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn avocet_bin() -> &'static str {
    env!("CARGO_BIN_EXE_avocet")
}

fn temp_file(prefix: &str, ext: &str) -> std::path::PathBuf {
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    std::env::temp_dir().join(format!("{prefix}_{pid}_{id}.{ext}"))
}

#[test]
fn build_release_emits_verified_llvm_ir_and_runs_native_binary_with_contracts_and_fbip() {
    let src_path = temp_file("avocet_release_full", "avo");
    let exe_ext = if cfg!(windows) { "exe" } else { "bin" };
    let exe_path = temp_file("avocet_release_full_out", exe_ext);
    let ll_path = temp_file("avocet_release_full_ir", "ll");

    let code = r#"
pub struct Node {
    pub val: i64
    pub next: Node?
}

pub enum Status {
    OkVal(i64)
    Empty
}

pub fn increment_head(node: Node) -> Node {
    return Node { val: node.val + 1, next: node.next }
}

pub fn withdraw(balance: mut i64, amount: i64) -> i64
    requires amount > 0
    requires balance >= amount
    ensures balance == old(balance) - amount
    ensures result == balance
{
    balance -= amount
    return balance
}

pub fn sum_loop(n: i64) -> i64
    requires n >= 0
{
    let mut i = 0
    let mut total = 0
    while i < n {
        total += i
        i += 1
    }
    return total
}

pub fn main() {
    let mut bal = 1000
    let rem = withdraw(bal, 350)
    let n0 = Node { val: 41, next: none }
    let n1 = increment_head(n0)
    let st = Status.OkVal(n1.val)
    let extracted = match st {
        Status.OkVal(v) => v
        Status.Empty => 0
    }
    let loop_sum = sum_loop(10)
    print("rem={rem}, node={extracted}, sum={loop_sum}")
}
"#;
    fs::write(&src_path, code).unwrap();

    // 1. Build Release binary AND dump verified LLVM IR (`.ll`)
    let build_out = Command::new(avocet_bin())
        .args([
            "build",
            "--release",
            &src_path.to_string_lossy(),
            "-o",
            &exe_path.to_string_lossy(),
            "--emit-llvm-ir",
            &ll_path.to_string_lossy(),
        ])
        .output()
        .expect("failed to execute avocet build --release");

    assert!(
        build_out.status.success(),
        "avocet build --release failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&build_out.stdout),
        String::from_utf8_lossy(&build_out.stderr)
    );
    let build_stdout = String::from_utf8_lossy(&build_out.stdout);
    assert!(
        build_stdout.contains("[release]") && build_stdout.contains("[MLIR->LLVM: noalias="),
        "expected Release MLIR->LLVM summary in build output, got:\n{build_stdout}"
    );

    // Verify dumped LLVM IR contains MVS `noalias` and `@llvm.assume`!
    let ll = fs::read_to_string(&ll_path).expect("expected emitted .ll file");
    assert!(ll.contains("define i64 @withdraw(ptr noalias %arg0.ptr, i64 %arg1)"));
    assert!(ll.contains("define ptr @increment_head(ptr noalias %arg0)"));
    assert!(ll.contains("call void @llvm.assume(i1 "));

    // 2. Execute the standalone Release native binary and verify stdout!
    let run_out = Command::new(&exe_path)
        .output()
        .expect("failed to execute Release native binary");
    assert!(
        run_out.status.success(),
        "Release native binary exited with error:\nstderr={}",
        String::from_utf8_lossy(&run_out.stderr)
    );
    let run_stdout = String::from_utf8_lossy(&run_out.stdout).replace("\r\n", "\n");
    assert_eq!(run_stdout.trim(), "rem=650, node=42, sum=45");

    // 3. Verify `avocet run --release` works directly too!
    let run_cli = Command::new(avocet_bin())
        .args(["run", "--release", &src_path.to_string_lossy()])
        .output()
        .expect("failed to execute avocet run --release");
    assert!(
        run_cli.status.success(),
        "avocet run --release failed:\nstderr={}",
        String::from_utf8_lossy(&run_cli.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&run_cli.stdout)
            .replace("\r\n", "\n")
            .trim(),
        "rem=650, node=42, sum=45"
    );

    let _ = fs::remove_file(&src_path);
    let _ = fs::remove_file(&exe_path);
    let _ = fs::remove_file(&ll_path);
}

#[test]
fn emit_mlir_cli_outputs_verified_llvm_ir_with_noalias_and_zero_bounds_traps() {
    let sample = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(std::path::Path::parent)
        .unwrap()
        .join("tests")
        .join("ui")
        .join("pass")
        .join("mlir_contract_loop_bce.avo");

    let out = Command::new(avocet_bin())
        .args([
            "emit-mlir",
            &sample.to_string_lossy(),
            "--emit-llvm",
            "--verify",
        ])
        .output()
        .expect("failed to execute avocet emit-mlir --emit-llvm");
    assert!(
        out.status.success(),
        "avocet emit-mlir --emit-llvm failed:\nstderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains(
        "define double @dot_product(ptr noalias readonly %arg0, ptr noalias readonly %arg1)"
    ));
    assert!(stdout.contains(
        "define ptr @scale_add(ptr noalias readonly %arg0, ptr noalias readonly %arg1, float %arg2)"
    ));
    assert!(stdout.contains("call void @llvm.assume(i1 "));
    assert!(!stdout.contains("avocet_aot_trap(i64 9001)"));
}
