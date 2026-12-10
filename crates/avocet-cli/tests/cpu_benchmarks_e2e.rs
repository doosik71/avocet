//! Week 31 Phase 2 CPU Benchmark & Tuning Verification Suite.
//!
//! Verifies:
//! 1. MIR hot-loop inlining, cross-helper stack promotion, and 100% FBIP preserved-field
//!    `dup` elision on real tree-update code (`bump_node`).
//! 2. MLIR hot-loop optimization (`alwaysinline`/`inlinehint`, `add nsw i64` on `scf.for`,
//!    zero-heap `alloca` for `avocet.stack_struct`).
//! 3. End-to-end Release native execution and bit-for-bit output parity against C (`-O3`)
//!    and Rust (`-C opt-level=3`) across all 4 core CPU benchmarks:
//!    - `numeric_loop` (수치 루프)
//!    - `sort_bench` (정렬 — 200k Heapsort)
//!    - `tree_update` (트리 갱신 — 10M FBIP in-place updates)
//!    - `parser_scan` (파싱 — 4M-byte expression lexer/parser)

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use avocet_diag::SourceFile;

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

fn temp_bin(name: &str) -> PathBuf {
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let ext = if cfg!(windows) { ".exe" } else { "" };
    std::env::temp_dir().join(format!("avocet_w31_{name}_{pid}_{seq}{ext}"))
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
fn mir_and_mlir_tuning_passes_inline_hot_loops_promote_stack_and_elide_fbip_dups() {
    let cpu_dir = workspace_root().join("tests/benchmarks/cpu");

    // 1. `numeric_loop.avo`: `mix_step` must be inlined into `numeric_kernel` loop,
    //    and MLIR Release pipeline must emit `scf.for` with `add nsw i64` and `alwaysinline`.
    let num_path = cpu_dir.join("numeric_loop.avo");
    let num_src = SourceFile::new("numeric_loop.avo", fs::read_to_string(&num_path).unwrap());
    let num_ast = avocet_parser::parse(&num_src);
    assert!(num_ast.diagnostics.is_empty());
    let num_hir = avocet_hir::lower_and_check(&num_src, &num_ast.program);
    assert!(num_hir.diagnostics.is_empty());
    let num_mir = avocet_mir::lower_and_check(&num_src, &num_hir.program);
    assert!(num_mir.diagnostics.is_empty());
    assert!(
        num_mir.program.inlining_stats.loop_inlined_sites >= 1,
        "expected `mix_step` inlined inside `numeric_kernel` loop, got {:?}",
        num_mir.program.inlining_stats
    );

    let rel = avocet_codegen_mlir::emit_llvm_release(
        &num_mir.program,
        &avocet_codegen_mlir::MlirLowerOptions {
            module_name: "numeric_loop".to_string(),
            include_tests: false,
        },
    )
    .expect("MLIR release lowering for numeric_loop");
    assert!(
        rel.hot_opt.alwaysinline_fns >= 1,
        "expected `mix_step` tagged alwaysinline: {:?}",
        rel.hot_opt
    );
    assert!(
        rel.llvm.llvm_ir.contains("alwaysinline nounwind"),
        "expected LLVM IR alwaysinline attribute:\n{}",
        rel.llvm.llvm_ir
    );
    assert!(
        rel.llvm.llvm_ir.contains("add nsw i64"),
        "expected `add nsw i64` on lifted scf.for IV:\n{}",
        rel.llvm.llvm_ir
    );

    // 2. `tree_update.avo`: `bump_node` must trigger 100% FBIP reuse AND elide BOTH preserved
    //    child-field dups (`left` and `right`) despite the intervening `node.val + delta` calc!
    let tree_path = cpu_dir.join("tree_update.avo");
    let tree_src = SourceFile::new("tree_update.avo", fs::read_to_string(&tree_path).unwrap());
    let tree_ast = avocet_parser::parse(&tree_src);
    assert!(tree_ast.diagnostics.is_empty());
    let tree_hir = avocet_hir::lower_and_check(&tree_src, &tree_ast.program);
    assert!(tree_hir.diagnostics.is_empty());
    let tree_mir = avocet_mir::lower_and_check(&tree_src, &tree_hir.program);
    assert!(tree_mir.diagnostics.is_empty());
    let bump = tree_mir
        .program
        .functions
        .iter()
        .find(|f| f.sig.name == "bump_node")
        .expect("bump_node function");
    let stats = bump.cfg.rc_stats();
    assert_eq!(
        stats.reuse_sites,
        1,
        "expected 100% FBIP reuse in bump_node:\n{}",
        bump.cfg.dump()
    );
    assert!(
        stats.elided_rc_pairs >= 2,
        "expected preserved left & right dups elided on fast path, got {stats:?}:\n{}",
        bump.cfg.dump()
    );

    // 3. `parser_scan.avo`: `is_digit` helper must be inlined into the inner digit-scanning loop!
    let sort = Command::new(avocet_bin())
        .args(["emit-mlir", "--pretty", "--lower-scf"])
        .arg(cpu_dir.join("sort_bench.avo"))
        .output()
        .unwrap();
    assert!(sort.status.success(), "{sort:?}");
    let sort = String::from_utf8(sort.stdout).unwrap();
    assert!(
        sort.lines().any(|line| {
            line.contains("@sift_down(")
                && line
                    .split_once("avocet.bounds_checks_eliminated = ")
                    .is_some_and(|(_, rest)| rest.starts_with(|c: char| matches!(c, '1'..='9')))
        }),
        "heapsort should eliminate at least one check inside sift_down"
    );
    let parse_path = cpu_dir.join("parser_scan.avo");
    let parse_src = SourceFile::new("parser_scan.avo", fs::read_to_string(&parse_path).unwrap());
    let parse_ast = avocet_parser::parse(&parse_src);
    assert!(parse_ast.diagnostics.is_empty());
    let parse_hir = avocet_hir::lower_and_check(&parse_src, &parse_ast.program);
    assert!(parse_hir.diagnostics.is_empty());
    let parse_mir = avocet_mir::lower_and_check(&parse_src, &parse_hir.program);
    assert!(parse_mir.diagnostics.is_empty());
    assert!(
        parse_mir.program.inlining_stats.loop_inlined_sites >= 1,
        "expected `is_digit` inlined inside parser loop: {:?}",
        parse_mir.program.inlining_stats
    );

    // 4. Cross-helper stack promotion: returning a small struct from an inlined helper inside a loop
    //    must be promoted directly to the caller's stack with 0 heap allocs & 0 RC ops!
    let cross_src = SourceFile::new(
        "cross_helper_stack.avo",
        r#"
pub struct Vec2 {
    pub x: i64
    pub y: i64
}

pub fn make_vec(a: i64, b: i64) -> Vec2 {
    return Vec2 { x: a, y: b }
}

pub fn sum_vecs(n: i64) -> i64 {
    let mut i = 0
    let mut acc = 0
    while i < n {
        let v = make_vec(i, i + 1)
        acc += v.x + v.y
        i += 1
    }
    return acc
}
"#,
    );
    let c_ast = avocet_parser::parse(&cross_src);
    assert!(c_ast.diagnostics.is_empty());
    let c_hir = avocet_hir::lower_and_check(&cross_src, &c_ast.program);
    assert!(c_hir.diagnostics.is_empty());
    let c_mir = avocet_mir::lower_and_check(&cross_src, &c_hir.program);
    assert!(c_mir.diagnostics.is_empty());
    assert_eq!(c_mir.program.inlining_stats.loop_inlined_sites, 1);
    let sum_fn = c_mir
        .program
        .functions
        .iter()
        .find(|f| f.sig.name == "sum_vecs")
        .unwrap();
    let sum_stats = sum_fn.cfg.rc_stats();
    assert_eq!(
        sum_stats.stack_promotions,
        1,
        "inlined helper struct must be promoted to caller stack:\n{}",
        sum_fn.cfg.dump()
    );
    assert_eq!(
        sum_stats.total_rc_ops(),
        0,
        "stack-promoted inlined struct must have 0 RC ops:\n{}",
        sum_fn.cfg.dump()
    );

    let cross_rel = avocet_codegen_mlir::emit_llvm_release(
        &c_mir.program,
        &avocet_codegen_mlir::MlirLowerOptions {
            module_name: "cross_helper_stack".to_string(),
            include_tests: false,
        },
    )
    .expect("MLIR release lowering for cross_helper_stack");
    assert!(
        cross_rel.llvm.llvm_ir.contains("alloca [2 x i64], align 8"),
        "expected zero-heap stack alloca in LLVM IR:\n{}",
        cross_rel.llvm.llvm_ir
    );
}

#[test]
fn cpu_benchmarks_parity_and_timing_against_c_o3_and_rust_o3() {
    let cpu_dir = workspace_root().join("tests/benchmarks/cpu");
    let c_compiler = find_c_compiler();
    let has_rustc = Command::new("rustc")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());

    let benches = [
        ("numeric_loop", "2399999909"),
        ("sort_bench", "3218632609"),
        ("tree_update", "199999997"),
        ("parser_scan", "3752465280"),
    ];

    // Measure empty-program process startup baseline for each toolchain so short-benchmark
    // ratios are not skewed by Windows/CRT process launch overhead.
    let noop_avo_src = std::env::temp_dir().join(format!("avocet_noop_{}.avo", std::process::id()));
    let noop_avo_bin = temp_bin("noop_avo");
    fs::write(&noop_avo_src, "pub fn main() { }\n").unwrap();
    let nb = Command::new(avocet_bin())
        .args(["build", "--release"])
        .arg(&noop_avo_src)
        .arg("-o")
        .arg(&noop_avo_bin)
        .output()
        .expect("build noop avo");
    assert!(nb.status.success());
    let (_, avo_startup_ms) = measure_median_ms(&noop_avo_bin, 5);
    let has_llvm = String::from_utf8_lossy(&nb.stdout).contains("[LLVM -O3:");
    let cranelift_startup_ms = if has_llvm {
        let nb = Command::new(avocet_bin())
            .args(["build", "--release"])
            .arg(&noop_avo_src)
            .arg("-o")
            .arg(&noop_avo_bin)
            .env(
                "AVOCET_LLVM_CLANG",
                noop_avo_src.with_extension("missing-llvm"),
            )
            .output()
            .unwrap();
        assert!(nb.status.success(), "{nb:?}");
        assert!(String::from_utf8_lossy(&nb.stdout).contains("[Cranelift fallback]"));
        measure_median_ms(&noop_avo_bin, 5).1
    } else {
        avo_startup_ms
    };
    let _ = fs::remove_file(&noop_avo_src);
    let _ = fs::remove_file(&noop_avo_bin);

    let c_startup_ms = c_compiler.map(|cc| {
        let p = std::env::temp_dir().join(format!("avocet_noop_{}.c", std::process::id()));
        let b = temp_bin("noop_c");
        fs::write(&p, "int main(void) { return 0; }\n").unwrap();
        let out = Command::new(cc)
            .args(["-O3"])
            .arg(&p)
            .arg("-o")
            .arg(&b)
            .output()
            .unwrap();
        assert!(out.status.success());
        let (_, ms) = measure_median_ms(&b, 5);
        let _ = fs::remove_file(&p);
        let _ = fs::remove_file(&b);
        ms
    });

    let rs_startup_ms = if has_rustc {
        let p = std::env::temp_dir().join(format!("avocet_noop_{}.rs", std::process::id()));
        let b = temp_bin("noop_rs");
        fs::write(&p, "fn main() {}\n").unwrap();
        let out = Command::new("rustc")
            .args(["-C", "opt-level=3", "--edition", "2024"])
            .arg(&p)
            .arg("-o")
            .arg(&b)
            .output()
            .unwrap();
        assert!(out.status.success());
        let (_, ms) = measure_median_ms(&b, 5);
        let _ = fs::remove_file(&p);
        let _ = fs::remove_file(&b);
        Some(ms)
    } else {
        None
    };

    println!(
        "\n=== CPU benchmarks (median of 5 runs; startup: release={avo_startup_ms:.2}ms, Cranelift={cranelift_startup_ms:.2}ms, C={}, Rust={}) ===",
        c_startup_ms.map_or_else(|| "n/a".into(), |v| format!("{v:.2}ms")),
        rs_startup_ms.map_or_else(|| "n/a".into(), |v| format!("{v:.2}ms")),
    );
    println!(
        "{:<14} | {:>10} | {:>10} | {:>10} | {:>10} | {:>10}",
        "Benchmark", "Avo raw", "C -O3 raw", "Avo net", "C net", "Net vs C"
    );
    println!("{}", "-".repeat(82));

    for (name, expected) in benches {
        let avo_src = cpu_dir.join(format!("{name}.avo"));
        let avo_bin = temp_bin(&format!("{name}_avo"));

        // 1. Build Avocet benchmark in `--release` mode.
        let build = Command::new(avocet_bin())
            .args(["build", "--release"])
            .arg(&avo_src)
            .arg("-o")
            .arg(&avo_bin)
            .output()
            .expect("invoke avocet build --release");
        assert!(
            build.status.success(),
            "avocet build --release failed for {name}:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&build.stdout),
            String::from_utf8_lossy(&build.stderr)
        );

        let (avo_out, avo_ms) = measure_median_ms(&avo_bin, 5);
        assert_eq!(avo_out, expected, "unexpected Avocet checksum for {name}");
        let build_stdout = String::from_utf8_lossy(&build.stdout);
        let llvm = build_stdout.contains("[LLVM -O3:");
        let backend = if llvm { "LLVM" } else { "Cranelift" };
        if !llvm {
            println!("{name}: {}", String::from_utf8_lossy(&build.stderr).trim());
        }
        let _ = fs::remove_file(&avo_bin);

        // 2. Compile & run C `-O3` reference if clang/gcc is installed.
        let c_res = if let Some(cc) = c_compiler {
            let c_src = cpu_dir.join(format!("{name}.c"));
            let c_bin = temp_bin(&format!("{name}_c"));
            let c_build = Command::new(cc)
                .args(["-O3"])
                .arg(&c_src)
                .arg("-o")
                .arg(&c_bin)
                .output()
                .expect("invoke C compiler");
            assert!(
                c_build.status.success(),
                "{cc} -O3 failed for {name}:\n{}",
                String::from_utf8_lossy(&c_build.stderr)
            );
            let res = measure_median_ms(&c_bin, 5);
            let _ = fs::remove_file(&c_bin);
            assert_eq!(
                avo_out, res.0,
                "output mismatch between Avocet and C -O3 for {name}"
            );
            Some(res.1)
        } else {
            None
        };

        // 3. Compile & run Rust `-C opt-level=3` reference if rustc is installed.
        let rs_res = if has_rustc {
            let rs_src = cpu_dir.join(format!("{name}.rs"));
            let rs_bin = temp_bin(&format!("{name}_rs"));
            let rs_build = Command::new("rustc")
                .args(["-C", "opt-level=3", "--edition", "2024"])
                .arg(&rs_src)
                .arg("-o")
                .arg(&rs_bin)
                .output()
                .expect("invoke rustc");
            assert!(
                rs_build.status.success(),
                "rustc -C opt-level=3 failed for {name}:\n{}",
                String::from_utf8_lossy(&rs_build.stderr)
            );
            let res = measure_median_ms(&rs_bin, 5);
            let _ = fs::remove_file(&rs_bin);
            assert_eq!(
                avo_out, res.0,
                "output mismatch between Avocet and Rust -O3 for {name}"
            );
            Some(res.1)
        } else {
            None
        };

        let startup = if llvm {
            avo_startup_ms
        } else {
            cranelift_startup_ms
        };
        let avo_net = (avo_ms - startup).max(0.1);
        let c_net = c_res.zip(c_startup_ms).map(|(v, st)| (v - st).max(0.1));
        let rs_net = rs_res.zip(rs_startup_ms).map(|(v, st)| (v - st).max(0.1));
        let c_str = c_res.map_or_else(|| "n/a".to_string(), |v| format!("{v:.2}"));
        let c_net_str = c_net.map_or_else(|| "n/a".to_string(), |v| format!("{v:.2}"));
        let rs_net_str = rs_net.map_or_else(|| "n/a".to_string(), |v| format!("{v:.2}"));
        let ratio_str = c_net.map_or_else(
            || "n/a".to_string(),
            |cn| format!("{:.1}%", (cn / avo_net) * 100.0),
        );
        println!(
            "{name:<14} | {avo_ms:>10.2} | {c_str:>10} | {avo_net:>10.2} | {c_net_str:>10} | {ratio_str:>10}  (backend={backend}, rs_net={rs_net_str}, out={avo_out})"
        );
    }
}
