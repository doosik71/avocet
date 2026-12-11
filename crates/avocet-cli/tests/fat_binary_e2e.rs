#![cfg(feature = "mlir")]

use avocet_hal::{BlobRange, ELF_SECTIONS, MACHO_SECTIONS, PE_SECTIONS};
use object::{Object, ObjectSection};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn build(output: &Path, args: &[&str]) {
    let example =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/examples/gpu/scale_add.avo");
    let result = Command::new(env!("CARGO_BIN_EXE_avocet"))
        .args(["build", "--fat"])
        .args(args)
        .arg(example)
        .arg("-o")
        .arg(output)
        .output()
        .expect("run avocet build --fat");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

fn check_sections(bytes: &[u8], names: [&str; 4]) {
    let file = object::File::parse(bytes).expect("parse native artifact");
    let [manifest, ptx, spirv, msl] = names.map(|name| {
        file.section_by_name(name)
            .unwrap_or_else(|| panic!("missing section {name}"))
            .data()
            .expect("read HAL section")
    });
    // The PE file's section data can end with zero-filled alignment padding.
    let end = manifest.iter().rposition(|&byte| byte != 0).unwrap() + 1;
    let manifest = &manifest[..end];
    let manifest: Value = serde_json::from_slice(manifest).expect("parse HAL manifest");
    let module = &manifest["modules"][0];
    let kernel = &module["kernels"][0];
    let blob = |range: &Value| serde_json::from_value::<BlobRange>(range.clone()).unwrap();
    assert_eq!(manifest["version"], 1);
    assert_eq!(module["name"], "scale_add");
    assert_eq!(kernel["name"], "scale_add_kernel_0");
    assert_eq!(kernel["block_size"], 256);
    assert_eq!(kernel["float_ops_per_element"], 2);
    assert_eq!(kernel["bytes_per_element"], 12);
    assert_eq!(kernel["parameters"].as_array().unwrap().len(), 5);
    let ptx = blob(&module["ptx"]).get(ptx).unwrap();
    assert_eq!(ptx.last(), Some(&0));
    assert!(
        std::str::from_utf8(ptx)
            .unwrap()
            .contains(".entry scale_add_kernel_0")
    );
    let spirv = blob(&kernel["spirv"]).get(spirv).unwrap();
    assert_eq!(&spirv[..4], &0x0723_0203u32.to_le_bytes());
    let msl = blob(&module["msl"]).get(msl).unwrap();
    assert!(
        std::str::from_utf8(msl)
            .unwrap()
            .contains("kernel void scale_add_kernel_0")
    );
}

fn output_path(label: &str, ext: &str) -> PathBuf {
    std::env::temp_dir().join(format!("avocet_fat_{label}_{}{}", std::process::id(), ext))
}

#[test]
fn linked_fat_binary_retains_sections_and_runs_with_cpu_fallback() {
    let executable = output_path("native", std::env::consts::EXE_SUFFIX);
    build(&executable, &["--release"]);
    let bytes = fs::read(&executable).unwrap();
    let sections = if cfg!(windows) {
        PE_SECTIONS
    } else if cfg!(target_os = "macos") {
        MACHO_SECTIONS
    } else {
        ELF_SECTIONS
    };
    check_sections(&bytes, sections);
    let exe = object::File::parse(bytes.as_slice()).unwrap();
    let imports = exe.imports().unwrap();
    for library in [
        "nvcuda.dll",
        "vulkan-1.dll",
        "libcuda.so.1",
        "libvulkan.so.1",
    ] {
        assert!(
            imports
                .iter()
                .all(|i| !i.library().eq_ignore_ascii_case(library.as_bytes()))
        );
    }
    // Force a driver unavailable on the current platform even on GPU test hosts.
    let unavailable = if cfg!(target_os = "macos") {
        "cuda"
    } else {
        "metal"
    };
    for backend in [None, Some("cpu"), Some("vulkan"), Some(unavailable)] {
        let mut command = Command::new(&executable);
        if let Some(backend) = backend {
            command.env("AVOCET_BACKEND", backend);
        } else {
            command.env_remove("AVOCET_BACKEND");
        }
        let run = command.output().expect("run standalone fat binary");
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&run.stdout).replace("\r\n", "\n"),
            "c[0] = 2.5\nc[3] = 8.5\n",
        );
    }
    fs::remove_file(executable).unwrap();
}

#[test]
fn fat_object_sections_follow_the_target_format() {
    for (target, names) in [
        ("x86_64-pc-windows-msvc", PE_SECTIONS),
        ("aarch64-unknown-linux-gnu", ELF_SECTIONS),
        ("aarch64-apple-darwin", MACHO_SECTIONS),
    ] {
        let output = output_path(target, ".o");
        build(&output, &["--emit-obj", "--target", target]);
        check_sections(&fs::read(&output).unwrap(), names);
        fs::remove_file(output).unwrap();
    }
}

#[test]
fn strict_gpu_propagates_failure_and_can_require_a_real_device() {
    let input = output_path("dispatch", ".avo");
    fs::write(
        &input,
        r#"
pub fn scale(a: [f32], b: [f32], alpha: f32) -> [f32] {
    return std.par.zip_map(a, b, |x, y| alpha * x + y)
}
pub fn shift(a: [f32], beta: f32) -> [f32] {
    return std.par.map(a, |x| beta + x)
}
pub fn main() {
    let rounded = scale([4097.0], [-16785408.0], 4097.0)
    let shifted = shift(rounded, 7.0)
    print(shifted[0])
}
"#,
    )
    .unwrap();
    let run = |flags: &[&str], backend: &str| {
        Command::new(env!("CARGO_BIN_EXE_avocet"))
            .arg("run")
            .args(flags)
            .arg(&input)
            .env("AVOCET_BACKEND", backend)
            .env("AVOCET_HAL_TRACE", "1")
            .output()
            .unwrap()
    };
    let cpu = run(&["--fat"], "cpu");
    assert!(
        cpu.status.success(),
        "{}",
        String::from_utf8_lossy(&cpu.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&cpu.stdout).trim(), "7");
    let cpu_trace = String::from_utf8_lossy(&cpu.stderr);
    assert!(cpu_trace.contains("no_selected_gpu"));
    let unavailable = run(&["--strict-gpu"], "cpu");
    assert_eq!(unavailable.status.code(), Some(102));
    assert!(String::from_utf8_lossy(&unavailable.stderr).contains("avocet GPU error"));
    if let Ok(backends) = std::env::var("AVOCET_TEST_GPU") {
        for backend in backends.split(',') {
            let gpu = run(&["--strict-gpu"], backend);
            assert!(
                gpu.status.success(),
                "{backend}: {}",
                String::from_utf8_lossy(&gpu.stderr)
            );
            assert_eq!(gpu.stdout, cpu.stdout, "{backend}");
            let mut server = avocet_mcp::McpServer::new();
            let response = server.handle_request(&serde_json::json!({
                "jsonrpc":"2.0","id":1,"method":"tools/call",
                "params":{"name":"avocet_profile_hal","arguments":{"trace":String::from_utf8_lossy(&gpu.stderr)}}
            })).unwrap();
            assert_eq!(response["result"]["isError"], false, "{response}");
            let profile: Value =
                serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            assert_eq!(profile["report"]["diagnostics"], serde_json::json!([]));
            let events: Vec<Value> = String::from_utf8_lossy(&gpu.stderr)
                .lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect();
            assert_eq!(events[0]["output"], events[1]["inputs"][0]);
            assert_eq!(events[1]["h2d_bytes"], 0, "{events:#?}");
        }
    }
    fs::remove_file(input).unwrap();
}
