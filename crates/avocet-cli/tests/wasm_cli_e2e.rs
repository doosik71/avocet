//! Week 38 End-to-End WebAssembly (`wasm32-wasip2`) & WIT Component Model CLI Suite.
//!
//! Verifies:
//! 1. `avocet build --target=wasm32-wasip2` produces valid `.wasm`, `.wit`, `.component.wasm`,
//!    and `wasm32-wasip2` LLVM IR (`.ll`) with 0 atomic RC operations.
//! 2. `avocet emit-mlir --emit-wit` and `avocet emit-mlir --wasm --emit-llvm` CLI commands.
//! 3. Zero-wrapper execution of the compiled Avocet `.wasm` binary inside **Node.js** V8
//!    (`tests/wasm/host_node.mjs`) and **Python `wasmtime`** (`tests/wasm/host_python_wasmtime.py`
//!    when installed on the host/CI).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate lives under <root>/crates/avocet-cli")
        .to_path_buf()
}

fn avocet_bin() -> &'static str {
    env!("CARGO_BIN_EXE_avocet")
}

fn temp_file(name: &str, ext: &str) -> PathBuf {
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    std::env::temp_dir().join(format!("avocet_w38_{name}_{pid}_{seq}{ext}"))
}

fn python_with_wasmtime() -> Option<&'static str> {
    let python = ["python3", "python"].into_iter().find(|python| {
        Command::new(python)
            .args(["-c", "import wasmtime"])
            .output()
            .is_ok_and(|output| output.status.success())
    });
    assert!(
        python.is_some() || std::env::var_os("AVOCET_REQUIRE_WASMTIME").is_none(),
        "Python wasmtime is required for end-to-end WASM verification"
    );
    python
}

#[test]
fn cli_build_wasm32_wasip2_emits_wit_component_and_executes_in_node_and_python() {
    let root = workspace_root();
    let avo_src = root.join("tests/wasm/math_wallet.avo");
    let out_wasm = temp_file("math_wallet", ".wasm");
    let out_wit = out_wasm.with_extension("wit");
    let out_comp = out_wasm.with_file_name(format!(
        "{}.component.wasm",
        out_wasm.file_stem().unwrap().to_str().unwrap()
    ));
    let out_ll = temp_file("math_wallet_wasm", ".ll");

    // 1. Build with `avocet build --target=wasm32-wasip2 --emit-llvm-ir <ll> -o <out.wasm>`
    let build = Command::new(avocet_bin())
        .args(["build", "--target=wasm32-wasip2", "--emit-llvm-ir"])
        .arg(&out_ll)
        .arg("-o")
        .arg(&out_wasm)
        .arg(&avo_src)
        .output()
        .expect("run avocet build --target=wasm32-wasip2");
    assert!(
        build.status.success(),
        "avocet build --target=wasm32-wasip2 failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    assert!(out_wasm.exists(), "missing core .wasm binary");
    assert!(out_wit.exists(), "missing auto-generated .wit file");
    assert!(out_comp.exists(), "missing .component.wasm binary");
    assert!(out_ll.exists(), "missing wasm32-wasip2 .ll file");

    let wit_text = fs::read_to_string(&out_wit).unwrap();
    assert!(wit_text.contains("package avocet:math-wallet@0.1.0;"));
    assert!(wit_text.contains("enum currency {"));
    assert!(wit_text.contains("variant payment-status {"));
    assert!(wit_text.contains("add-i64: func(a: s64, b: s64) -> s64;"));
    assert!(wit_text.contains("safe-withdraw: func(balance: s64, amount: s64) -> s64;"));

    let ll_text = fs::read_to_string(&out_ll).unwrap();
    assert!(ll_text.contains("target triple = \"wasm32-wasip2\""));
    assert!(!ll_text.contains("atomicrmw"));
    assert!(!ll_text.contains("cmpxchg"));

    let comp_bytes = fs::read(&out_comp).unwrap();
    assert_eq!(
        &comp_bytes[0..8],
        &[0x00, 0x61, 0x73, 0x6D, 0x0D, 0x00, 0x01, 0x00]
    );

    // 2. Execute compiled `.wasm` directly in Node.js V8 with zero wrapper!
    let node_ok = Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    assert!(
        node_ok || std::env::var("CI").is_err(),
        "node.js runtime expected for WASM host verification"
    );
    if node_ok {
        let node_host = root.join("tests/wasm/host_node.mjs");
        let run = Command::new("node")
            .arg(&node_host)
            .arg(&out_wasm)
            .arg(&out_wit)
            .output()
            .expect("run node host_node.mjs");
        assert!(
            run.status.success(),
            "Node.js WASM host failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        let stdout = String::from_utf8_lossy(&run.stdout);
        let json: serde_json::Value =
            serde_json::from_str(stdout.trim()).expect("valid JSON from Node WASM host");
        assert_eq!(json["status"], "ok");
        assert_eq!(json["add_i64"], 42);
        assert_eq!(json["sum_upto_100"], 5050);
        assert_eq!(json["fib_10"], 55);
        assert_eq!(json["safe_withdraw"], 600);
        assert_eq!(json["point_sum"], 73);
        assert_eq!(json["contract_trap_verified"], true);
    }

    // 3. Execute compiled `.wasm` in Python `wasmtime` if installed on host/CI;
    //    always verify the Python host fixture exists and references our exports.
    let py_host = root.join("tests/wasm/host_python_wasmtime.py");
    let py_src = fs::read_to_string(&py_host).expect("host_python_wasmtime.py exists");
    assert!(py_src.contains("import wasmtime"));
    assert!(py_src.contains("safe_withdraw"));

    if let Some(python) = python_with_wasmtime() {
        let py_run = Command::new(python)
            .arg(&py_host)
            .arg(&out_wasm)
            .output()
            .expect("run Python wasmtime host");
        assert!(
            py_run.status.success(),
            "Python wasmtime WASM host failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&py_run.stdout),
            String::from_utf8_lossy(&py_run.stderr)
        );
    }

    let _ = fs::remove_file(&out_wasm);
    let _ = fs::remove_file(&out_wit);
    let _ = fs::remove_file(&out_comp);
    let _ = fs::remove_file(&out_ll);
}

#[test]
fn wasi_stdout_and_heap_values_match_native() {
    let source = workspace_root().join("tests/wasm/heap_runtime.avo");
    let wasm = temp_file("heap_runtime", ".wasm");
    let build = Command::new(avocet_bin())
        .args(["build", "--target=wasm32-wasip2", "-o"])
        .arg(&wasm)
        .arg(&source)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );

    if let Some(python) = python_with_wasmtime() {
        let run = Command::new(python)
            .args([
                "-c",
                r#"
import sys
import wasmtime

store = wasmtime.Store()
wasi = wasmtime.WasiConfig()
wasi.inherit_stdout()
store.set_wasi(wasi)
linker = wasmtime.Linker(store.engine)
linker.define_wasi()
module = wasmtime.Module.from_file(store.engine, sys.argv[1])
instance = linker.instantiate(store, module)
exports = instance.exports(store)
exports['_start'](store)
assert exports['indexed'](store, 1) == 8
for index in (-1, 2):
    try:
        exports['indexed'](store, index)
    except wasmtime.Trap:
        continue
    raise AssertionError(f'out-of-bounds index {index} did not trap')

realloc = exports['cabi_realloc']
memory = exports['memory']
old = realloc(store, 0, 0, 8, 3)
memory.write(store, b'abc', old)
new = realloc(store, old, 3, 16, 2 * 1024 * 1024)
assert new % 16 == 0
assert memory.read(store, new, new + 3) == b'abc'
"#,
            ])
            .arg(&wasm)
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );

        let debug = temp_file("heap_runtime", std::env::consts::EXE_SUFFIX);
        let build = Command::new(avocet_bin())
            .arg("build")
            .arg("-o")
            .arg(&debug)
            .arg(&source)
            .output()
            .unwrap();
        assert!(
            build.status.success(),
            "{}",
            String::from_utf8_lossy(&build.stderr)
        );
        let native = Command::new(&debug).output().unwrap();
        fs::remove_file(debug).unwrap();
        assert!(
            native.status.success(),
            "{}",
            String::from_utf8_lossy(&native.stderr)
        );
        let component = run_component(python, "command", &wasm.with_extension("component.wasm"));
        assert_eq!(component.stdout, native.stdout);
        assert_eq!(run.stdout, native.stdout);
        assert_eq!(
            String::from_utf8_lossy(&run.stdout),
            "한글 51 9 0 149999\n20\n-9223372036854775808\ntrue\n36\ntrue\n12\n가 다 나\n"
        );
    }

    fs::remove_file(wasm.with_extension("wit")).unwrap();
    fs::remove_file(wasm.with_extension("component.wasm")).unwrap();
    fs::remove_file(wasm).unwrap();
}

fn run_component(python: &str, mode: &str, path: &Path) -> std::process::Output {
    let run = Command::new(python)
        .arg(workspace_root().join("tests/wasm/host_component.py"))
        .arg(mode)
        .arg(path)
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    run
}

fn build_component(source: &Path, output: &Path) {
    let build = Command::new(avocet_bin())
        .args(["build", "--target=wasm32-wasip2", "-o"])
        .arg(output)
        .arg(source)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
}

#[test]
fn stdin_reads_the_wasip2_host_stream() {
    let python = python_with_wasmtime();
    let dir = temp_file("week73_stdin", "");
    fs::create_dir_all(&dir).unwrap();
    let wasm = dir.join("week73_stdin.wasm");
    build_component(&workspace_root().join("tests/wasm/week73_stdin.avo"), &wasm);
    let wit = fs::read_to_string(wasm.with_extension("wit")).unwrap();
    assert!(
        wit.contains("read-next: func() -> result<option<string>, std-io-error>"),
        "{wit}"
    );
    if let Some(python) = python {
        run_component(python, "stdin", &wasm.with_extension("component.wasm"));
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn component_canonical_abi_round_trips_aggregate_values() {
    let dir = temp_file("component_values", "");
    fs::create_dir(&dir).unwrap();
    let wasm = dir.join("values.wasm");
    build_component(
        &workspace_root().join("tests/wasm/component_values.avo"),
        &wasm,
    );
    if let Some(python) = python_with_wasmtime() {
        run_component(python, "values", &wasm.with_extension("component.wasm"));
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn component_main_is_callable_without_io_imports() {
    let dir = temp_file("component_main", "");
    fs::create_dir(&dir).unwrap();
    let guest = dir.join("command.avo");
    let wasm = dir.join("command.wasm");
    fs::write(&guest, "pub fn main() {}\n").unwrap();
    build_component(&guest, &wasm);
    if let Some(python) = python_with_wasmtime() {
        let run = run_component(python, "command", &wasm.with_extension("component.wasm"));
        assert!(run.stdout.is_empty());
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn week_50_file_path_and_time_tests_run_with_wasip2() {
    use std::fmt::Write;

    let dir = temp_file("component_fs", "");
    fs::create_dir(&dir).unwrap();
    let path = workspace_root().join("tests/ui/pass/std_fs_path_time.avo");
    let mut runner = fs::read_to_string(&path).unwrap();
    let source = avocet_diag::SourceFile::new("std_fs_path_time.avo", runner.clone());
    let parsed = avocet_parser::parse(&source);
    assert!(parsed.diagnostics.is_empty());
    let cases = parsed
        .program
        .items
        .iter()
        .filter_map(|item| match item {
            avocet_parser::ast::Item::Test(test) => Some(test),
            _ => None,
        })
        .collect::<Vec<_>>();

    // Compile the same assertions as guest functions and drive them through a WIT export.
    assert_eq!(cases.len(), 5);
    for (i, case) in cases.iter().enumerate().rev() {
        runner.replace_range(
            case.span.start..case.body.span.start,
            &format!("fn wasi_case_{i}() "),
        );
    }
    runner.push_str("\npub fn run_cases() -> bool {\n");
    for i in 0..cases.len() {
        writeln!(runner, "    wasi_case_{i}()").unwrap();
    }
    runner.push_str("    return true\n}\n");
    runner.push_str(
        r#"
pub fn can_write(destination: str) -> bool {
    return fs.write_new(destination, "") == Ok(())
}

pub fn main() {
    assert run_cases()
    print("WASI fs and time passed")
}
"#,
    );
    let guest = dir.join("week62_fs.avo");
    let wasm = dir.join("system.wasm");
    fs::write(&guest, runner).unwrap();
    build_component(&guest, &wasm);
    if let Some(python) = python_with_wasmtime() {
        let run = run_component(python, "system", &wasm.with_extension("component.wasm"));
        assert_eq!(run.stdout, b"WASI fs and time passed\n");
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn cli_emit_mlir_wit_and_wasm_flags_work_cleanly() {
    let avo_src = workspace_root().join("tests/wasm/math_wallet.avo");

    let wit_out = Command::new(avocet_bin())
        .args(["emit-mlir", "--emit-wit"])
        .arg(&avo_src)
        .output()
        .expect("run avocet emit-mlir --emit-wit");
    assert!(
        wit_out.status.success(),
        "emit-mlir --emit-wit failed: {}",
        String::from_utf8_lossy(&wit_out.stderr)
    );
    let wit_txt = String::from_utf8_lossy(&wit_out.stdout);
    assert!(wit_txt.contains("package avocet:math-wallet@0.1.0;"));
    assert!(wit_txt.contains("world math-wallet {"));

    let ll_out = Command::new(avocet_bin())
        .args(["emit-mlir", "--wasm", "--emit-llvm"])
        .arg(&avo_src)
        .output()
        .expect("run avocet emit-mlir --wasm --emit-llvm");
    assert!(
        ll_out.status.success(),
        "emit-mlir --wasm --emit-llvm failed: {}",
        String::from_utf8_lossy(&ll_out.stderr)
    );
    let ll_txt = String::from_utf8_lossy(&ll_out.stdout);
    assert!(ll_txt.contains("target triple = \"wasm32-wasip2\""));
    assert!(ll_txt.contains("@cabi_realloc"));
    assert!(!ll_txt.contains("atomicrmw"));
}
