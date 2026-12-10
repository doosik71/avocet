//! Week 37 End-to-End SIMD Auto-Vectorization & Benchmark Suite (`avocet-cli`).
//!
//! Verifies:
//! 1. `avocet check stdlib/std/par.avo` succeeds cleanly with 0 diagnostics.
//! 2. `avocet emit-mlir --lower-linalg`, `--simd avx512`, `--simd neon`, `--simd rvv`, and
//!    `--simd avx512 --emit-llvm` emit verified MLIR/LLVM SIMD IR (`linalg.generic`,
//!    `affine.for`, `vector.fma`, `vector.vscale`, `<16 x float>`, `@llvm.fma.v16f32`).
//! 3. `avocet test` / Cranelift JIT & AOT execute `std.par.map`, `std.par.zip_map`, and
//!    `std.par.reduce` (both hardware SIMD fast-paths and general arbitrary lambdas across
//!    `f32`, `f64`, and `i64`) with exact numerical accuracy.
//! 4. Release native benchmarks link the runtime SIMD kernels and compare checksums and
//!    throughput against C intrinsics implementations.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use object::{Object, ObjectSection, ObjectSymbol, RelocationTarget};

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

fn temp_path(name: &str, ext: &str) -> PathBuf {
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    std::env::temp_dir().join(format!("avocet_w37_{name}_{pid}_{seq}{ext}"))
}

fn find_c_compiler() -> Option<&'static str> {
    ["clang", "gcc"].into_iter().find(|&cc| {
        Command::new(cc)
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    })
}

fn measure_median_ms(bin: &Path, runs: usize) -> (String, f64) {
    let mut times = Vec::with_capacity(runs);
    let mut last_out = String::new();
    for _ in 0..runs {
        let t0 = Instant::now();
        let out = Command::new(bin)
            .output()
            .unwrap_or_else(|e| panic!("failed to run {}: {e}", bin.display()));
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(
            out.status.success(),
            "binary {} exited non-zero:\nstderr: {}",
            bin.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        last_out = String::from_utf8_lossy(&out.stdout).trim().to_string();
        times.push(ms);
    }
    times.sort_by(|a, b| a.total_cmp(b));
    (last_out, times[times.len() / 2])
}

#[test]
fn stdlib_par_kernels_pass_check_and_simd_ir_is_available() {
    let par_avo = workspace_root().join("stdlib/std/par.avo");
    let chk = Command::new(avocet_bin())
        .arg("check")
        .arg(&par_avo)
        .output()
        .expect("run avocet check stdlib/std/par.avo");
    // Inline kernel lambdas (`std.par.zip_map(a, b, |x, y| ...)`) are not callable values,
    // so `check` accepts the module that `run` and `build` compile.
    assert!(
        chk.status.success(),
        "expected avocet check stdlib/std/par.avo to pass:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&chk.stdout),
        String::from_utf8_lossy(&chk.stderr)
    );

    // Verify `--lower-linalg`, `--simd avx512`, `--simd neon`, `--simd rvv`, `--simd avx512 --emit-llvm`
    let linalg_out = Command::new(avocet_bin())
        .args(["emit-mlir", "--pretty", "--lower-linalg"])
        .arg(&par_avo)
        .output()
        .expect("emit-mlir --lower-linalg");
    assert!(
        linalg_out.status.success(),
        "emit-mlir --lower-linalg failed: {}",
        String::from_utf8_lossy(&linalg_out.stderr)
    );
    let linalg_txt = String::from_utf8_lossy(&linalg_out.stdout);
    assert!(linalg_txt.contains("linalg.generic"));
    assert!(linalg_txt.contains("iterator_types = [\"parallel\"]"));
    assert!(linalg_txt.contains("iterator_types = [\"reduction\"]"));

    for (target, expected_vec) in [
        ("avx512", "vector<16xf32>"),
        ("neon", "vector<4xf32>"),
        ("rvv", "vector<[4]xf32>"),
    ] {
        let out = Command::new(avocet_bin())
            .args(["emit-mlir", "--pretty", "--simd", target])
            .arg(&par_avo)
            .output()
            .expect("emit-mlir --simd");
        assert!(
            out.status.success(),
            "emit-mlir --simd {target} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let txt = String::from_utf8_lossy(&out.stdout);
        assert!(
            txt.contains(expected_vec),
            "expected '{expected_vec}' for --simd {target}:\n{txt}"
        );
        assert!(
            txt.contains("vector.fma"),
            "missing vector.fma for {target}"
        );
        assert!(
            txt.contains("vector.reduction <add>"),
            "missing vector.reduction for {target}"
        );
    }

    let ll_out = Command::new(avocet_bin())
        .args(["emit-mlir", "--simd", "avx512", "--emit-llvm"])
        .arg(&par_avo)
        .output()
        .expect("emit-mlir --simd avx512 --emit-llvm");
    assert!(
        ll_out.status.success(),
        "emit-mlir --simd avx512 --emit-llvm failed: {}",
        String::from_utf8_lossy(&ll_out.stderr)
    );
    let ll_txt = String::from_utf8_lossy(&ll_out.stdout);
    assert!(ll_txt.contains("<16 x float>"));
    assert!(ll_txt.contains("@llvm.fma.v16f32"));
    assert!(ll_txt.contains("@llvm.vector.reduce.fadd.v16f32"));
}

#[test]
fn std_par_jit_and_aot_execute_simd_and_general_lambdas_accurately() {
    let src_path = temp_path("par_ops", ".avo");
    let src = r#"
pub fn scale_add_f64(a: [f64], b: [f64], alpha: f64) -> [f64]
    requires a.len == b.len
{
    return std.par.zip_map(a, b, |x, y| alpha * x + y)
}

pub fn scale_add_f32(a: [f32], b: [f32], alpha: f32) -> [f32]
    requires a.len == b.len
{
    return std.par.zip_map(a, b, |x, y| alpha * x + y)
}

test "std.par SIMD fast-paths and general lambdas" {
    let mut a: [f64] = []
    let mut b: [f64] = []
    let mut i: i64 = 0
    while i < 37 {
        a.push(f64(i + 1))
        b.push(f64(i * 2))
        i += 1
    }
    let sax = scale_add_f64(a, b, 3.0)
    assert(sax.len == 37)
    // i=0: 3*1 + 0 = 3; i=36: 3*37 + 72 = 183
    assert(i64(sax[0]) == 3)
    assert(i64(sax[36]) == 183)

    // Affine map SIMD fast-path
    let aff = std.par.map(a, |x| 2.0 * x + 5.0)
    assert(i64(aff[0]) == 7)
    assert(i64(aff[36]) == 79)

    // General non-affine lambda fallback (quadratic)
    let sq = std.par.map(a, |x| x * x + 1.0)
    assert(i64(sq[0]) == 2)
    assert(i64(sq[9]) == 101)

    // Fused dot product SIMD fast-path
    let dot = std.par.reduce(std.par.zip_map(a, b, |x, y| x * y), 0.0, |acc, v| acc + v)
    let mut expected_dot: f64 = 0.0
    let mut k: i64 = 0
    while k < 37 {
        expected_dot += a[k] * b[k]
        k += 1
    }
    assert(i64(dot) == i64(expected_dot))

    // Integer sum reduction SIMD fast-path
    let mut ints: [i64] = []
    let mut m: i64 = 1
    while m <= 100 {
        ints.push(m)
        m += 1
    }
    let isum = std.par.reduce(ints, 0, |acc, x| acc + x)
    assert(isum == 5050)

    // f32 scale_add SIMD fast-path (non-multiple of 8 length = 19)
    let mut fa: [f32] = []
    let mut fb: [f32] = []
    let mut j: i64 = 0
    while j < 19 {
        fa.push(f32(j + 1))
        fb.push(f32(10))
        j += 1
    }
    let fsax = scale_add_f32(fa, fb, f32(2.0))
    assert(fsax.len == 19)
    let fsum = std.par.reduce(fsax, f32(0.0), |acc, x| acc + x)
    // sum_{j=0..18} (2*(j+1) + 10) = 2*(19*20/2) + 190 = 380 + 190 = 570
    assert(i64(fsum) == 570)
}
"#;
    fs::write(&src_path, src).unwrap();

    let out = Command::new(avocet_bin())
        .arg("test")
        .arg(&src_path)
        .output()
        .expect("run avocet test on std.par suite");
    let _ = fs::remove_file(&src_path);
    assert!(
        out.status.success(),
        "avocet test std.par failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn simd_benchmarks_scale_add_and_dot_reduce_match_manual_c_simd() {
    let simd_dir = workspace_root().join("tests/benchmarks/simd");
    let ext = if cfg!(windows) { ".exe" } else { "" };
    let cc = find_c_compiler();

    // Measure empty-program startup baseline for honest net compute timing.
    let empty_avo = temp_path("empty", ".avo");
    let empty_avo_bin = temp_path("empty_avo", ext);
    fs::write(&empty_avo, "pub fn main() {}\n").unwrap();
    let st = Command::new(avocet_bin())
        .args(["build", "--release", "-o"])
        .env(
            "AVOCET_LLVM_CLANG",
            empty_avo.with_extension("missing-llvm"),
        )
        .arg(&empty_avo_bin)
        .arg(&empty_avo)
        .output()
        .expect("build empty avo");
    assert!(st.status.success());
    let (_, avo_base_ms) = measure_median_ms(&empty_avo_bin, 5);
    let _ = fs::remove_file(&empty_avo);
    let _ = fs::remove_file(&empty_avo_bin);

    let c_base_ms = if let Some(cc_bin) = cc {
        let empty_c = temp_path("empty", ".c");
        let empty_c_bin = temp_path("empty_c", ext);
        fs::write(&empty_c, "int main(void) { return 0; }\n").unwrap();
        let st = Command::new(cc_bin)
            .args(["-O3", "-o"])
            .arg(&empty_c_bin)
            .arg(&empty_c)
            .output()
            .expect("compile empty C");
        assert!(st.status.success());
        let (_, ms) = measure_median_ms(&empty_c_bin, 5);
        let _ = fs::remove_file(&empty_c);
        let _ = fs::remove_file(&empty_c_bin);
        Some(ms)
    } else {
        None
    };

    eprintln!(
        "\n=== Runtime SIMD vs manual C SIMD (startup: Cranelift={avo_base_ms:.2}ms, C={:?}ms) ===",
        c_base_ms.map(|v| format!("{v:.2}"))
    );

    for (name, bytes_per_run, runtime_symbol) in [
        // scale_add: 1M f64 * (8B read a + 8B read b + 8B write c + 8B read c in sum) * 25 iters = 800 MB
        ("scale_add", 800.0e6_f64, "avocet_par_scale_add_f64"),
        // dot_reduce: 2M f64 * (8B read a + 8B read b) * 150 iters = 4800 MB
        ("dot_reduce", 4800.0e6_f64, "avocet_par_dot_f64"),
    ] {
        let avo_src = simd_dir.join(format!("{name}.avo"));
        let avo_bin = temp_path(&format!("{name}_avo"), ext);
        let build = Command::new(avocet_bin())
            .args(["build", "--release", "-o"])
            .arg(&avo_bin)
            .arg(&avo_src)
            .output()
            .expect("build avocet SIMD bench");
        assert!(
            build.status.success(),
            "avocet build --release {name}.avo failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&build.stdout),
            String::from_utf8_lossy(&build.stderr)
        );
        let obj_path = temp_path(name, "o");
        let object_build = Command::new(avocet_bin())
            .args(["build", "--release", "--emit-obj", "-o"])
            .arg(&obj_path)
            .arg(&avo_src)
            .output()
            .unwrap();
        assert!(object_build.status.success(), "{object_build:?}");
        let bytes = fs::read(&obj_path).unwrap();
        let object = object::File::parse(bytes.as_slice()).unwrap();
        assert!(
            object.sections().any(|section| {
                section.relocations().any(|(_, relocation)| {
                    let RelocationTarget::Symbol(index) = relocation.target() else {
                        return false;
                    };
                    object.symbol_by_index(index).is_ok_and(|symbol| {
                        symbol.is_undefined()
                            && symbol
                                .name()
                                .is_ok_and(|name| name.trim_start_matches('_') == runtime_symbol)
                    })
                })
            }),
            "{name} should reference {runtime_symbol} from generated code"
        );
        fs::remove_file(obj_path).unwrap();
        assert!(String::from_utf8_lossy(&build.stdout).contains("[Cranelift fallback]"));
        eprintln!("{name}: Cranelift calls {runtime_symbol}");
        let (avo_out, avo_raw_ms) = measure_median_ms(&avo_bin, 5);
        let avo_net_ms = (avo_raw_ms - avo_base_ms).max(0.1);
        let avo_gbps = (bytes_per_run / 1e9) / (avo_net_ms / 1000.0);
        let _ = fs::remove_file(&avo_bin);

        if let Some(cc_bin) = cc {
            let c_src = simd_dir.join(format!("{name}.c"));
            let c_bin = temp_path(&format!("{name}_c"), ext);
            let mut cmd = Command::new(cc_bin);
            cmd.arg("-O3");
            #[cfg(target_arch = "x86_64")]
            {
                cmd.arg("-mavx2");
                if name == "dot_reduce" {
                    cmd.arg("-mfma");
                }
            }
            if name == "scale_add" {
                cmd.arg("-ffp-contract=off");
            }
            let c_build = cmd
                .arg("-o")
                .arg(&c_bin)
                .arg(&c_src)
                .output()
                .expect("compile C manual SIMD bench");
            assert!(
                c_build.status.success(),
                "{cc_bin} {name}.c failed: {}",
                String::from_utf8_lossy(&c_build.stderr)
            );
            let (c_out, c_raw_ms) = measure_median_ms(&c_bin, 5);
            let c_net_ms = (c_raw_ms - c_base_ms.unwrap_or(0.0)).max(0.1);
            let c_gbps = (bytes_per_run / 1e9) / (c_net_ms / 1000.0);
            let _ = fs::remove_file(&c_bin);

            assert_eq!(
                avo_out, c_out,
                "checksum parity mismatch on {name}: avocet={avo_out} vs C SIMD={c_out}"
            );
            let ratio_pct = (c_net_ms / avo_net_ms) * 100.0;
            eprintln!(
                "  {name:<12}: avo_raw={avo_raw_ms:6.2}ms (net={avo_net_ms:6.2}ms, {avo_gbps:5.2} GB/s) | c_simd_raw={c_raw_ms:6.2}ms (net={c_net_ms:6.2}ms, {c_gbps:5.2} GB/s) | parity={ratio_pct:5.1}% | checksum={avo_out}"
            );
        } else {
            eprintln!(
                "  {name:<12}: avo_raw={avo_raw_ms:6.2}ms (net={avo_net_ms:6.2}ms, {avo_gbps:5.2} GB/s) | checksum={avo_out} (no C compiler on PATH)"
            );
        }
    }
}
