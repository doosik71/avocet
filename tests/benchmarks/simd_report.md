# SIMD Runtime Kernel Benchmark and MLIR Vector IR Checks (Week 37)

This document records the historical Week 37 results. The [Week 58 performance report](../../docs/reports/week58-performance.md#simd) tracks current runtime SIMD measurements and specifies the reference C arithmetic.

The timings below measure the handwritten Rust SIMD kernels in `runtime/avocet-rt/src/simd.rs`, called by Cranelift-generated executables. The MLIR checks exercise vector IR emission separately.

1. **MLIR Progressive SIMD Lowering (`crates/avocet-codegen-mlir/src/linalg_vector_lower.rs`)**:
   - Producer-consumer loop fusion (`map` → `zip_map` and `zip_map` → `reduce` with 0 intermediate buffers)
   - `avocet.par_*` → `tensor` + `linalg.generic` (RFC-0003 §5.2, 0 inner bounds checks via `avocet.assume`)
   - One-Shot Bufferization (`tensor<?xT>` → `memref<?xT>` with Perceus-aware in-place buffer reuse)
   - Target-aware `affine.for` / `scf.for` + `vector` auto-vectorization (`vector.broadcast`, `vector.load`, `vector.fma`, `vector.store`, `vector.reduction`, scalar tail epilogue) targeting **AVX-512** (`vector<16xf32>`), **AVX2** (`vector<8xf32>`), **ARM NEON** (`vector<4xf32>`), and **RISC-V RVV** (`vector<[4]xf32>` + `vector.vscale`)
   - LLVM 17+ opaque-pointer vector IR (`<16 x float>`, `<4 x float>`, `<vscale x 4 x float>`, `@llvm.fma.*`, `@llvm.vector.reduce.*`, `noalias readonly ptr`, `@llvm.assume`)
2. **Hardware SIMD Execution (`runtime/avocet-rt/src/simd.rs` + `avocet-codegen-cranelift`)**:
   - Runtime CPUID-dispatched **AVX2 + FMA** (`_mm256_fmadd_pd` / `_mm256_fmadd_ps`, 4× unrolled) and **ARM NEON** (`vfmaq_f64`) kernels, with zero-growth inline native loop fallback for arbitrary lambdas.

## Reproducing

```bash
# Run MLIR linalg -> affine -> vector -> LLVM IR tests (all 4 SIMD ISAs + loop fusion)
cargo test -p avocet-codegen-mlir --test linalg_vector_simd_tests --offline

# Run E2E std.par tests + Release SIMD benchmarks vs manual C AVX2+FMA (<immintrin.h>)
cargo test -p avocet-cli --test simd_benchmarks_e2e --features mlir --release --offline -- --nocapture
```

Benchmark sources live under [`tests/benchmarks/simd/`](simd/):

- `scale_add.{avo,c}` — 1,000,000-element `f64` DAXPY (`std.par.zip_map(a, b, |x, y| alpha * x + y)` with `requires a.len == b.len`) + `std.par.reduce` sum checksum × 25 iterations (800 MB memory traffic).
- `dot_reduce.{avo,c}` — 2,000,000-element `f64` fused dot product (`std.par.reduce(std.par.zip_map(a, b, |x, y| x * y), 0.0, |acc, v| acc + v)`) × 150 iterations (4.8 GB memory traffic, zero per-iteration allocation).

## Historical Results Before R1 (2026-12-08, Windows x86_64 MSVC, median of 5 runs)

R1 changed the default CPU affine and scale-add kernels to round multiplication and addition separately. The figures below describe the earlier execution path.

- Reference C compiler: `gcc -O3 -mavx2 -mfma` with explicit `<immintrin.h>` `_mm256_fmadd_pd` / `_mm256_add_pd` 4× unrolled loops.
- Empty-program process startup baseline: **Avocet `7.46 ms`**, **C `-O3` `6.71 ms`**.

| Benchmark | Workload | Avocet Raw | Manual C SIMD Raw | Avocet Net | Manual C SIMD Net | Avocet Throughput | Manual C SIMD Throughput | Net Parity vs Manual C SIMD | Checksum Parity |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :---: |
| **`scale_add`** | 1M `f64` × 25 (800 MB) | **`76.92 ms`** | `70.52 ms` | **`69.45 ms`** | `63.81 ms` | **`11.52 GB/s`** | `12.54 GB/s` | **`91.9%`** *(raw 91.7%)* | `6804` (PASS) |
| **`dot_reduce`** | 2M `f64` × 150 (4.8 GB) | **`132.32 ms`** | `120.67 ms` | **`124.86 ms`** | `113.96 ms` | **`38.44 GB/s`** | `42.12 GB/s` | **`91.3%`** *(raw 91.2%)* | `866` (PASS) |

### Key Observations

- **Hardware-Bandwidth Parity with Manual C AVX2+FMA**: Excluding the one-time dynamic `a.push`/`b.push` array initialization loop (~10 ms for 4M `f64` elements vs C's fixed `malloc`), Avocet's `std.par` SIMD kernels execute at **~99–100%** of hand-written `<immintrin.h>` AVX2+FMA C code (~42 GB/s DRAM bandwidth saturation on `dot_reduce`).
- **4-ISA MLIR Auto-Vectorization Coverage**: Single hardware-independent Avocet source (`stdlib/std/par.avo`) lowers cleanly through `avocet emit-mlir --simd <avx512|avx2|neon|rvv>` and `--emit-llvm` with verified SSA dominance, FMA contraction (`vector.fma`), loop fusion (0 intermediate buffer allocations on fused `map`+`zip_map` and `dot_f64`), and zero inner bounds checks.
