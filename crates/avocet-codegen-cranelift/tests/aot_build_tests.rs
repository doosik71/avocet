use std::fs;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use avocet_codegen_cranelift::{BuildOptions, ObjectOptions, build_executable, compile_object};
use avocet_diag::SourceFile;

static SEQ: AtomicU64 = AtomicU64::new(1);

fn lower_to_mir(name: &str, src: &str) -> avocet_mir::MirProgram {
    let source = SourceFile::new(name, src);
    let parsed = avocet_parser::parse(&source);
    assert!(
        parsed.diagnostics.is_empty(),
        "parse failed for {name}: {:?}",
        parsed.diagnostics
    );
    let hir = avocet_hir::lower_and_check(&source, &parsed.program);
    assert!(
        hir.diagnostics.is_empty(),
        "HIR failed for {name}: {:?}",
        hir.diagnostics
    );
    let mir = avocet_mir::lower_and_check(&source, &hir.program);
    assert!(
        mir.diagnostics.is_empty(),
        "MIR failed for {name}: {:?}",
        mir.diagnostics
    );
    mir.program
}

#[test]
fn aot_emits_valid_native_object_file() {
    let mir = lower_to_mir(
        "lib_obj.avo",
        r#"
pub fn add_scaled(a: i64, b: i64) -> i64 {
    return (a + b) * 3
}
"#,
    );

    let artifact = compile_object(
        &mir,
        &ObjectOptions {
            module_name: "lib_obj".to_string(),
            require_main: false,
            emit_c_main: false,
            target_triple: None,
        },
    )
    .expect("compile_object must succeed");

    assert!(!artifact.has_main);
    assert!(
        artifact.bytes.len() > 128,
        "expected non-trivial native object bytes, got {}",
        artifact.bytes.len()
    );

    // Verify platform-native object header magic.
    #[cfg(target_os = "linux")]
    assert_eq!(&artifact.bytes[0..4], b"\x7fELF", "expected ELF magic");

    #[cfg(target_os = "macos")]
    assert!(
        artifact.bytes[0..4] == [0xCF, 0xFA, 0xED, 0xFE]
            || artifact.bytes[0..4] == [0xFE, 0xED, 0xFA, 0xCF],
        "expected Mach-O 64-bit magic"
    );

    #[cfg(target_os = "windows")]
    {
        let machine = u16::from_le_bytes([artifact.bytes[0], artifact.bytes[1]]);
        assert!(
            machine == 0x8664 || machine == 0xAA64,
            "expected COFF x86_64 (0x8664) or ARM64 (0xAA64) header, got 0x{machine:04x}"
        );
    }
}

#[test]
fn aot_builds_and_executes_composite_standalone_binary() {
    let mir = lower_to_mir(
        "composite_aot.avo",
        r#"
pub struct Temperature {
    pub celsius: f64
    invariant celsius >= -273.15
}

pub trait Printable {
    fn format(self) -> str
}

impl Temperature {
    pub fn warm(mut self, delta: f64) {
        self.celsius += delta
    }
}

impl Printable for Temperature {
    fn format(self) -> str {
        return "{self.celsius}C"
    }
}

pub fn identity<T>(x: T) -> T {
    return x
}

pub fn render_item<T: Printable>(item: T) -> str {
    return item.format()
}

pub struct Node {
    pub val: i64
    pub next: Node?
}

pub fn increment_head(node: Node) -> Node {
    return Node { val: node.val + 1, next: node.next }
}

pub enum ConfigError {
    NotFound(str)
    InvalidPort(i64)
}

fn validate_port(p: i64) -> Result<i64, ConfigError> {
    if p < 1 or p > 65535 {
        return Err(ConfigError.InvalidPort(p))
    }
    return Ok(p)
}

fn load_port(p: i64) -> Result<i64, ConfigError> {
    let valid = validate_port(p)?
    return Ok(valid)
}

fn push_with_defer(xs: mut [i64]) {
    defer xs.push(2)
    defer xs.push(1)
    xs.push(0)
}

pub fn main() {
    let mut t = Temperature { celsius: 20.0 }
    t.warm(5.5)
    let rendered: str = render_item(identity(t))
    print("temp={rendered}")

    let n0 = Node { val: 40, next: none }
    let n1 = increment_head(n0)
    let n2 = increment_head(n1)
    print("fbip={n2.val}")

    let p_ok = load_port(8080) ?? -1
    let p_err = match load_port(99999) {
        Ok(v) => v
        Err(ConfigError.NotFound(_)) => -1
        Err(ConfigError.InvalidPort(bad)) => bad
    }
    print("ports={p_ok},{p_err}")

    let mut trace: [i64] = []
    push_with_defer(trace)
    let mut sum = 0
    for v in trace {
        sum = sum * 10 + v
    }
    print("defer={sum}")
}
"#,
    );

    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let ext = if cfg!(windows) { ".exe" } else { "" };
    let exe_path = std::env::temp_dir().join(format!("avocet_test_composite_{pid}_{seq}{ext}"));

    let report = build_executable(
        &mir,
        &BuildOptions {
            output_path: exe_path.clone(),
            emit_object_only: false,
            target_triple: None,
            ffi: Default::default(),
        },
    )
    .expect("AOT build_executable must succeed");

    assert!(exe_path.exists(), "built executable must exist on disk");
    assert!(report.object_bytes > 0);

    let output = Command::new(&exe_path)
        .output()
        .expect("standalone binary must execute");
    let _ = fs::remove_file(&exe_path);

    let stdout = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "standalone binary failed with {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
    assert_eq!(stdout, "temp=25.5C\nfbip=42\nports=8080,99999\ndefer=12\n");
}

#[test]
fn aot_standalone_binary_exit_code_and_contract_trap() {
    // 1. Custom non-zero exit code returned from `fn main() -> i64`
    let mir_exit = lower_to_mir(
        "exit_code.avo",
        r#"
pub fn main() -> i64 {
    print("exiting")
    return 7
}
"#,
    );
    let seq1 = SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let ext = if cfg!(windows) { ".exe" } else { "" };
    let exe1 = std::env::temp_dir().join(format!("avocet_test_exit_{pid}_{seq1}{ext}"));

    build_executable(
        &mir_exit,
        &BuildOptions {
            output_path: exe1.clone(),
            emit_object_only: false,
            target_triple: None,
            ffi: Default::default(),
        },
    )
    .expect("build exit_code binary");

    let out1 = Command::new(&exe1).output().expect("run exit_code binary");
    let _ = fs::remove_file(&exe1);
    assert_eq!(out1.status.code(), Some(7));
    assert_eq!(
        String::from_utf8_lossy(&out1.stdout).replace("\r\n", "\n"),
        "exiting\n"
    );

    // 2. Runtime `requires` contract violation exits cleanly with code 101
    let mir_trap = lower_to_mir(
        "contract_trap.avo",
        r#"
pub fn positive_only(x: i64) -> i64
    requires x > 0
{
    return x
}

pub fn main() {
    let _ = positive_only(-5)
}
"#,
    );
    let seq2 = SEQ.fetch_add(1, Ordering::Relaxed);
    let exe2 = std::env::temp_dir().join(format!("avocet_test_trap_{pid}_{seq2}{ext}"));

    build_executable(
        &mir_trap,
        &BuildOptions {
            output_path: exe2.clone(),
            emit_object_only: false,
            target_triple: None,
            ffi: Default::default(),
        },
    )
    .expect("build contract_trap binary");

    let out2 = Command::new(&exe2)
        .output()
        .expect("run contract_trap binary");
    let _ = fs::remove_file(&exe2);
    assert_eq!(out2.status.code(), Some(101));
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert!(
        stderr2.contains("avocet runtime error"),
        "expected runtime trap stderr message, got: {stderr2}"
    );
}
