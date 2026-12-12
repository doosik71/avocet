use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

mod support;

const MATMUL: &str = "tests/tensor/matmul.avo";
const PAR: &str = "tests/tensor/gpu_par.avo";

fn cli() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_avocet"));
    command.current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."));
    command.env("AVOCET_STRICT_ALLOC_AUDIT", "1");
    command.env("AVOCET_HAL_TRACE", "1");
    command
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

fn trace(output: &Output, operation: &str) -> Vec<Value> {
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| event["operation"] == operation)
        .collect()
}

#[test]
fn matmul_shapes_and_errors_run_on_the_cpu() {
    let output = cli()
        .env("AVOCET_BACKEND", "cpu")
        .args(["test", MATMUL])
        .output()
        .unwrap();
    assert_success(&output);
    assert!(String::from_utf8_lossy(&output.stdout).contains("6 passed; 0 failed"));
}

#[test]
fn mlir_emits_scalar_comparisons_selection_and_conversion() {
    const FUSED: &str = "tests/tensor/fused.avo";
    let output = cli()
        .args(["emit-mlir", "--lower-linalg", FUSED])
        .output()
        .unwrap();
    assert_success(&output);
    let ir = String::from_utf8_lossy(&output.stdout);
    assert_eq!(ir.matches("linalg.generic").count(), 1, "{ir}");
    for op in [
        "arith.cmpf",
        "arith.select",
        "arith.extf",
        "std.tensor.from_list",
    ] {
        assert!(ir.contains(op), "missing {op} in {ir}");
    }
    assert_success(
        &cli()
            .env("AVOCET_BACKEND", "cpu")
            .args(["test", FUSED])
            .output()
            .unwrap(),
    );
}

#[test]
fn installed_gpu_backends_can_be_required() {
    let backends = support::gpu_backends();
    if backends.as_slice() == ["metal"] {
        support::missing_dependency("Week 66 device tests require CUDA or Vulkan");
    }
    for backend in backends.into_iter().filter(|backend| backend != "metal") {
        let par = cli()
            .env("AVOCET_BACKEND", &backend)
            .args(["run", "--strict-gpu", PAR])
            .output()
            .unwrap();
        assert_success(&par);
        assert_eq!(
            String::from_utf8_lossy(&par.stdout)
                .split_whitespace()
                .collect::<Vec<_>>(),
            ["2", "0", "25", "25", "25"]
        );
        let maps = trace(&par, "dispatch");
        assert_eq!(maps.len(), 2);
        assert!(maps.iter().all(|event| event["outcome"] == "gpu"));
        assert_eq!(maps[1]["h2d_bytes"], 0);
        if backend == "cuda" {
            let sums = trace(&par, "par_reduce_sum");
            assert_eq!(sums.len(), 3, "{sums:#?}");
            assert!(
                sums.iter().all(|event| event["outcome"] == "gpu"),
                "{sums:#?}"
            );
            let matrix = cli()
                .env("AVOCET_BACKEND", &backend)
                .args(["test", MATMUL])
                .output()
                .unwrap();
            assert_success(&matrix);
            let products = trace(&matrix, "tensor_matmul");
            assert_eq!(products.len(), 9, "{products:#?}");
            assert!(
                products.iter().all(|event| event["outcome"] == "gpu"),
                "{products:#?}"
            );
        }
    }
}
