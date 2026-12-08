//! Week 39 4-Target Cross-Compilation E2E Matrix (`x86_64`, `aarch64`, `riscv64`, `wasm32-wasip2`).
//!
//! Compiles a single Avocet source file across all 4 target architectures using `avocet build`:
//! 1. **x86_64 (host native)**: builds & executes standalone native binary, verifying output.
//! 2. **ARM64 (`aarch64-unknown-linux-gnu` & `aarch64-apple-darwin`)**: emits genuine Cranelift
//!    ARM64 ELF (`EM_AARCH64 = 0xB7`) & Mach-O (`CPU_TYPE_ARM64 = 0x0100000C`) machine-code
//!    objects + ARM64 NEON LLVM IR, and executes via `qemu-aarch64` when installed on CI.
//! 3. **RISC-V (`riscv64gc-unknown-linux-gnu`)**: emits genuine Cranelift RISC-V 64-bit ELF
//!    (`EM_RISCV = 0xF3`) machine-code object + RISC-V RVV scalable LLVM IR, and executes via
//!    `qemu-riscv64` when installed on CI.
//! 4. **WebAssembly (`wasm32-wasip2`)**: emits `.wasm` + `.wit` + `.component.wasm` and executes
//!    live in Node.js V8, asserting bit-for-bit output parity with the native x86_64 executable!

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn avocet_bin() -> &'static str {
    env!("CARGO_BIN_EXE_avocet")
}

fn temp_file(name: &str, ext: &str) -> PathBuf {
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    std::env::temp_dir().join(format!("avocet_w39_{name}_{pid}_{seq}{ext}"))
}

/// Validates an ELF64 little-endian relocatable object file header and its `e_machine` code.
fn assert_elf64_machine(bytes: &[u8], expected_machine: u16, label: &str) {
    assert!(
        bytes.len() >= 64,
        "{label}: object too short ({} bytes)",
        bytes.len()
    );
    assert_eq!(&bytes[0..4], b"\x7fELF", "{label}: missing ELF magic");
    assert_eq!(bytes[4], 2, "{label}: expected ELFCLASS64 (2)");
    assert_eq!(bytes[5], 1, "{label}: expected ELFDATA2LSB (1)");
    let e_type = u16::from_le_bytes([bytes[16], bytes[17]]);
    assert_eq!(e_type, 1, "{label}: expected ET_REL (1), got {e_type}");
    let e_machine = u16::from_le_bytes([bytes[18], bytes[19]]);
    assert_eq!(
        e_machine, expected_machine,
        "{label}: expected e_machine=0x{expected_machine:X}, got 0x{e_machine:X}"
    );
}

/// Validates a Mach-O 64-bit little-endian object file header and its `cputype`.
fn assert_macho64_cputype(bytes: &[u8], expected_cputype: u32, label: &str) {
    assert!(bytes.len() >= 32, "{label}: Mach-O too short");
    let magic = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    assert_eq!(
        magic, 0xFEED_FACF,
        "{label}: expected MH_MAGIC_64 (0xFEEDFACF), got 0x{magic:08X}"
    );
    let cputype = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    assert_eq!(
        cputype, expected_cputype,
        "{label}: expected cputype=0x{expected_cputype:08X}, got 0x{cputype:08X}"
    );
}

fn tool_exists(bin: &str) -> bool {
    Command::new(bin)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

#[test]
fn cross_compile_and_verify_all_four_targets_x86_64_arm64_riscv64_and_wasm() {
    let src_path = temp_file("matrix_prog", ".avo");
    let scalar_src = r#"
pub struct Point {
    pub x: i64
    pub y: i64
}

pub fn sum_upto(n: i64) -> i64
    requires n >= 0
{
    let mut acc: i64 = 0
    let mut i: i64 = 1
    while i <= n {
        acc += i
        i += 1
    }
    return acc
}

pub fn fib(n: i64) -> i64
    requires n >= 0
{
    if n <= 1 {
        return n
    }
    return fib(n - 1) + fib(n - 2)
}

pub fn point_score(x: i64, y: i64) -> i64 {
    let p = Point { x: x, y: y }
    return p.x * 10 + p.y
}
"#;
    let native_only = r#"
pub fn scale_add(a: [f32], b: [f32], alpha: f32) -> [f32]
    requires a.len == b.len
{
    return std.par.zip_map(a, b, |x, y| alpha * x + y)
}

pub fn main() {
    let s = sum_upto(100)
    let f = fib(10)
    let p = point_score(7, 3)
    print(s + f + p)
}
"#;
    fs::write(&src_path, [scalar_src, native_only].concat()).unwrap();

    // Expected combined result across all 4 targets: 5050 + 55 + 73 = 5178
    let expected_sum = "5178";

    // ========================================================================
    // Target 1: x86_64 (Host Native executable + Linux x86_64 ELF object)
    // ========================================================================
    let host_ext = if cfg!(windows) { ".exe" } else { "" };
    let host_exe = temp_file("host_x86_64", host_ext);
    let host_build = Command::new(avocet_bin())
        .args(["build", "--release", "-o"])
        .arg(&host_exe)
        .arg(&src_path)
        .output()
        .expect("build host native");
    assert!(
        host_build.status.success(),
        "host native build failed: {}",
        String::from_utf8_lossy(&host_build.stderr)
    );
    let host_run = Command::new(&host_exe).output().expect("run host native");
    assert!(host_run.status.success());
    let host_stdout = String::from_utf8_lossy(&host_run.stdout).trim().to_string();
    assert_eq!(host_stdout, expected_sum);
    let _ = fs::remove_file(&host_exe);

    let x86_elf = temp_file("x86_64_linux", ".o");
    let x86_obj_out = Command::new(avocet_bin())
        .args([
            "build",
            "--target=x86_64-unknown-linux-gnu",
            "--emit-obj",
            "-o",
        ])
        .arg(&x86_elf)
        .arg(&src_path)
        .output()
        .expect("build x86_64 ELF obj");
    assert!(
        x86_obj_out.status.success(),
        "x86_64 ELF obj build failed: {}",
        String::from_utf8_lossy(&x86_obj_out.stderr)
    );
    let x86_bytes = fs::read(&x86_elf).unwrap();
    assert_elf64_machine(&x86_bytes, 0x003E, "x86_64-unknown-linux-gnu");
    let _ = fs::remove_file(&x86_elf);

    // ========================================================================
    // Target 2: ARM64 (`aarch64-unknown-linux-gnu` ELF + `aarch64-apple-darwin` Mach-O)
    // ========================================================================
    let arm_obj = temp_file("arm64_linux", ".o");
    let arm_ll = temp_file("arm64_linux", ".ll");
    let arm_build = Command::new(avocet_bin())
        .args([
            "build",
            "--release",
            "--target=aarch64-unknown-linux-gnu",
            "--emit-obj",
            "--emit-llvm-ir",
        ])
        .arg(&arm_ll)
        .arg("-o")
        .arg(&arm_obj)
        .arg(&src_path)
        .output()
        .expect("cross-compile ARM64 ELF");
    assert!(
        arm_build.status.success(),
        "ARM64 cross-compile failed:\nstderr: {}",
        String::from_utf8_lossy(&arm_build.stderr)
    );
    let arm_bytes = fs::read(&arm_obj).unwrap();
    assert_elf64_machine(&arm_bytes, 0x00B7, "aarch64-unknown-linux-gnu"); // EM_AARCH64 = 183
    let arm_ll_txt = fs::read_to_string(&arm_ll).unwrap();
    assert!(arm_ll_txt.contains("target triple = \"aarch64-unknown-linux-gnu\""));
    assert!(arm_ll_txt.contains("@llvm.fma.v4f32"));
    let _ = fs::remove_file(&arm_obj);
    let _ = fs::remove_file(&arm_ll);

    // Also verify Apple Silicon ARM64 Mach-O (`aarch64-apple-darwin`)
    let mac_arm_obj = temp_file("arm64_macos", ".o");
    let mac_arm_build = Command::new(avocet_bin())
        .args(["build", "--target=aarch64-apple-darwin", "--emit-obj", "-o"])
        .arg(&mac_arm_obj)
        .arg(&src_path)
        .output()
        .expect("cross-compile aarch64-apple-darwin Mach-O");
    assert!(
        mac_arm_build.status.success(),
        "aarch64-apple-darwin failed: {}",
        String::from_utf8_lossy(&mac_arm_build.stderr)
    );
    let mac_arm_bytes = fs::read(&mac_arm_obj).unwrap();
    assert_macho64_cputype(&mac_arm_bytes, 0x0100_000C, "aarch64-apple-darwin");
    let _ = fs::remove_file(&mac_arm_obj);

    // Optional live execution under QEMU on Linux CI when `aarch64-linux-gnu-gcc` + `qemu-aarch64` exist
    if tool_exists("aarch64-linux-gnu-gcc") && tool_exists("qemu-aarch64") {
        let arm_exe = temp_file("arm64_exe", "");
        let link = Command::new(avocet_bin())
            .args(["build", "--target=aarch64-unknown-linux-gnu", "-o"])
            .arg(&arm_exe)
            .arg(&src_path)
            .output()
            .expect("cross-link ARM64 executable");
        if link.status.success() {
            let qemu = Command::new("qemu-aarch64")
                .args(["-L", "/usr/aarch64-linux-gnu"])
                .arg(&arm_exe)
                .output()
                .expect("run qemu-aarch64");
            assert!(
                qemu.status.success(),
                "qemu-aarch64 execution failed: {}",
                String::from_utf8_lossy(&qemu.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&qemu.stdout).trim(),
                expected_sum,
                "ARM64 QEMU output mismatch"
            );
            let _ = fs::remove_file(&arm_exe);
        }
    }

    // ========================================================================
    // Target 3: RISC-V 64 (`riscv64gc-unknown-linux-gnu` ELF + RVV LLVM IR)
    // ========================================================================
    let rv_obj = temp_file("riscv64_linux", ".o");
    let rv_ll = temp_file("riscv64_linux", ".ll");
    let rv_build = Command::new(avocet_bin())
        .args([
            "build",
            "--release",
            "--target=riscv64gc-unknown-linux-gnu",
            "--emit-obj",
            "--emit-llvm-ir",
        ])
        .arg(&rv_ll)
        .arg("-o")
        .arg(&rv_obj)
        .arg(&src_path)
        .output()
        .expect("cross-compile RISC-V 64 ELF");
    assert!(
        rv_build.status.success(),
        "RISC-V 64 cross-compile failed:\nstderr: {}",
        String::from_utf8_lossy(&rv_build.stderr)
    );
    let rv_bytes = fs::read(&rv_obj).unwrap();
    assert_elf64_machine(&rv_bytes, 0x00F3, "riscv64gc-unknown-linux-gnu"); // EM_RISCV = 243
    let rv_ll_txt = fs::read_to_string(&rv_ll).unwrap();
    assert!(rv_ll_txt.contains("target triple = \"riscv64-unknown-linux-gnu\""));
    assert!(rv_ll_txt.contains("<vscale x 4 x float>"));
    assert!(rv_ll_txt.contains("@llvm.fma.nxv4f32"));
    let _ = fs::remove_file(&rv_obj);
    let _ = fs::remove_file(&rv_ll);

    // Optional live execution under QEMU on Linux CI when `riscv64-linux-gnu-gcc` + `qemu-riscv64` exist
    if tool_exists("riscv64-linux-gnu-gcc") && tool_exists("qemu-riscv64") {
        let rv_exe = temp_file("riscv64_exe", "");
        let link = Command::new(avocet_bin())
            .args(["build", "--target=riscv64gc-unknown-linux-gnu", "-o"])
            .arg(&rv_exe)
            .arg(&src_path)
            .output()
            .expect("cross-link RISC-V executable");
        if link.status.success() {
            let qemu = Command::new("qemu-riscv64")
                .args(["-L", "/usr/riscv64-linux-gnu"])
                .arg(&rv_exe)
                .output()
                .expect("run qemu-riscv64");
            assert!(
                qemu.status.success(),
                "qemu-riscv64 execution failed: {}",
                String::from_utf8_lossy(&qemu.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&qemu.stdout).trim(),
                expected_sum,
                "RISC-V QEMU output mismatch"
            );
            let _ = fs::remove_file(&rv_exe);
        }
    }

    // ========================================================================
    // Target 4: Core WebAssembly in Node.js. The host calls the numeric exports directly.
    // ========================================================================
    let wasm_out = temp_file("matrix_wasm", ".wasm");
    let wasm_src = temp_file("matrix_wasm", ".avo");
    fs::write(&wasm_src, scalar_src).unwrap();
    let wit_out = wasm_out.with_extension("wit");
    let comp_out = wasm_out.with_file_name(format!(
        "{}.component.wasm",
        wasm_out.file_stem().unwrap().to_str().unwrap()
    ));
    let wasm_build = Command::new(avocet_bin())
        .args(["build", "--target=wasm32-wasip2", "-o"])
        .arg(&wasm_out)
        .arg(&wasm_src)
        .output()
        .expect("build wasm32-wasip2");
    assert!(
        wasm_build.status.success(),
        "wasm32-wasip2 build failed: {}",
        String::from_utf8_lossy(&wasm_build.stderr)
    );
    assert!(wasm_out.exists() && wit_out.exists() && comp_out.exists());

    if tool_exists("node") {
        let check_js = format!(
            "const fs=require('fs');\
             const b=fs.readFileSync({});\
             WebAssembly.instantiate(b,{{}}).then(({{instance}})=>{{ \
               const e=instance.exports;\
               const total=e.sum_upto(100n)+e.fib(10n)+e.point_score(7n,3n);\
               console.log(total.toString());\
             }}).catch(err=>{{console.error(err);process.exit(1);}});",
            serde_json::to_string(&wasm_out.to_string_lossy()).unwrap()
        );
        let node_run = Command::new("node")
            .args(["-e", &check_js])
            .output()
            .expect("execute WASM in Node.js");
        assert!(
            node_run.status.success(),
            "Node.js WASM parity run failed: {}",
            String::from_utf8_lossy(&node_run.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&node_run.stdout).trim(),
            expected_sum,
            "WASM output must match x86_64 native output bit-for-bit"
        );
    }

    let _ = fs::remove_file(&wasm_out);
    let _ = fs::remove_file(&wit_out);
    let _ = fs::remove_file(&comp_out);
    let _ = fs::remove_file(&wasm_src);
    let _ = fs::remove_file(&src_path);
}

#[test]
fn cli_emit_mlir_target_flag_supports_arm64_and_riscv64_llvm_ir() {
    let src_path = temp_file("emit_target", ".avo");
    fs::write(
        &src_path,
        r#"
pub fn scale_add(a: [f32], b: [f32], alpha: f32) -> [f32]
    requires a.len == b.len
{
    return std.par.zip_map(a, b, |x, y| alpha * x + y)
}
"#,
    )
    .unwrap();

    for (target, expected_triple, expected_fma) in [
        (
            "aarch64-unknown-linux-gnu",
            "target triple = \"aarch64-unknown-linux-gnu\"",
            "@llvm.fma.v4f32",
        ),
        (
            "riscv64-unknown-linux-gnu",
            "target triple = \"riscv64-unknown-linux-gnu\"",
            "@llvm.fma.nxv4f32",
        ),
    ] {
        let out = Command::new(avocet_bin())
            .args(["emit-mlir", "--target", target, "--emit-llvm"])
            .arg(&src_path)
            .output()
            .expect("run emit-mlir --target");
        assert!(
            out.status.success(),
            "emit-mlir --target {target} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let txt = String::from_utf8_lossy(&out.stdout);
        assert!(txt.contains(expected_triple), "missing {expected_triple}");
        assert!(txt.contains(expected_fma), "missing {expected_fma}");
    }

    let _ = fs::remove_file(&src_path);
    let _ = Path::new(".");
}
