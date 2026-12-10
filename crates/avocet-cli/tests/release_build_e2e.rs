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
fn release_while_keeps_the_check_after_an_index_overwrite() {
    let source = temp_file("avocet_llvm_while_guard", "avo");
    fs::write(
        &source,
        r#"
fn make_list() -> [i64] {
    return [10, 20]
}

fn collect(xs: [i64], rounds: i64, reset: bool) -> i64 {
    let mut pos = 0
    let mut remaining = rounds
    let mut total = 0
    while remaining > 0 {
        total += xs[pos]
        if reset {
            pos = -1
        }
        total += xs[pos]
        total += xs[pos]
        remaining -= 1
    }
    return total
}

pub fn main() {
    print(collect(make_list(), 2, true))
}
"#,
    )
    .unwrap();
    let output = Command::new(avocet_bin())
        .args(["run", "--release"])
        .arg(&source)
        .output()
        .unwrap();
    let fallback = String::from_utf8_lossy(&output.stderr).contains("falling back to Cranelift");
    if fallback {
        assert!(
            std::env::var_os("AVOCET_TEST_REQUIRE_LLVM").is_none(),
            "{output:?}"
        );
    } else {
        assert_eq!(output.status.code(), Some(101), "{output:?}");
    }
    fs::remove_file(source).unwrap();
}

#[test]
fn release_uses_llvm_for_runtime_calls_and_matches_debug_and_fallback() {
    let source = temp_file("avocet_llvm_runtime", "avo");
    let exe_ext = if cfg!(windows) { "exe" } else { "bin" };
    let debug = temp_file("avocet_llvm_debug", exe_ext);
    let release = temp_file("avocet_llvm_release", exe_ext);
    let fallback = temp_file("avocet_llvm_fallback", exe_ext);
    let ir = temp_file("avocet_llvm_runtime", "ll");
    fs::write(
        &source,
        r#"
fn source() -> [i64] {
    return [1, 2, 3]
}

fn show_first(values: [i64]) {
    print(values[0])
}

fn limit(n: i64) -> bool
    requires n >= 0
{
    return n < 10
}

pub fn main() {
    let original = source()
    let mut copy = original
    copy[0] = 42
    let label = "LLVM ✓"
    print(label)
    show_first(original)
    show_first(copy)
    print(copy.len)
    print(limit(label.len))
}
"#,
    )
    .unwrap();

    let build = |dest: &std::path::Path, profile: &[&str], disable_llvm: bool| {
        let mut command = Command::new(avocet_bin());
        command
            .arg("build")
            .args(profile)
            .arg(&source)
            .arg("-o")
            .arg(dest);
        if dest == release {
            command.arg("--emit-llvm-ir").arg(&ir);
        }
        if disable_llvm {
            command.env("AVOCET_LLVM_CLANG", source.with_extension("missing-llvm"));
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        output
    };
    let run = |path: &std::path::Path| {
        let output = Command::new(path).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout)
            .unwrap()
            .replace("\r\n", "\n")
    };

    build(&debug, &[], false);
    let optimized = build(&release, &["--release"], false);
    let stdout = String::from_utf8_lossy(&optimized.stdout);
    let llvm_used = stdout.contains("[LLVM -O3:");
    if llvm_used || std::env::var_os("AVOCET_TEST_REQUIRE_LLVM").is_some() {
        assert!(llvm_used, "{optimized:?}");
        let ir = fs::read_to_string(&ir).unwrap();
        assert!(ir.contains("define i64 @avocet_user_main()"));
        assert!(ir.contains("call ptr @avocet_cow_list("));
        assert!(ir.contains("call i64 @avocet_list_get("));
        assert!(ir.contains("call void @avocet_aot_print_str("));
        assert!(ir.contains("call void @avocet_aot_print_bool("));
        let run_cli = Command::new(avocet_bin())
            .args(["run", "--release"])
            .arg(&source)
            .output()
            .unwrap();
        assert!(run_cli.status.success(), "{run_cli:?}");
        assert_eq!(
            String::from_utf8(run_cli.stdout)
                .unwrap()
                .replace("\r\n", "\n"),
            run(&debug)
        );
    } else {
        let stderr = String::from_utf8_lossy(&optimized.stderr);
        assert!(
            stderr.contains("LLVM compiler unavailable"),
            "{optimized:?}"
        );
    }
    let missing = build(&fallback, &["--release"], true);
    assert!(String::from_utf8_lossy(&missing.stderr).contains("LLVM compiler unavailable"));
    assert!(String::from_utf8_lossy(&missing.stdout).contains("[Cranelift fallback]"));
    assert_eq!(run(&debug), "LLVM ✓\n1\n42\n3\ntrue\n");
    assert_eq!(run(&release), run(&debug));
    assert_eq!(run(&fallback), run(&debug));
    if llvm_used {
        let body = fs::read_to_string(&source).unwrap();
        fs::write(&source, body.replace("limit(label.len)", "limit(-1)")).unwrap();
        let failure = Command::new(avocet_bin())
            .args(["run", "--release"])
            .arg(&source)
            .output()
            .unwrap();
        assert_eq!(failure.status.code(), Some(101), "{failure:?}");
        let stderr = String::from_utf8_lossy(&failure.stderr);
        assert!(
            stderr.contains("contract or assertion failed"),
            "{failure:?}"
        );
        assert!(!stderr.contains("falling back to Cranelift"), "{failure:?}");
    }
    for path in [source, debug, release, fallback, ir] {
        fs::remove_file(path).unwrap();
    }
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
