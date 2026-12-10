# Phase 2 Core CPU Benchmark & Tuning Report (Week 31)

This document records the historical Phase 2 work. The [Week 58 performance report](../../docs/reports/week58-performance.md) contains the current CPU, CoW, and SIMD measurements, backends, and reproduction commands.

Measures native executables produced by `avocet build --release` across the 4 core CPU benchmark workloads specified in `docs/milestone.md` against reference **C (`gcc -O3` / `clang -O3`)** and **Rust (`rustc -C opt-level=3`)** implementations executing the exact same algorithms with bit-for-bit output parity.

## Reproducing

```bash
# Run MIR/MLIR tuning verification + all 4 CPU benchmarks (with C -O3 & Rust -O3 comparison)
cargo test -p avocet-cli --test cpu_benchmarks_e2e --release --offline -- --nocapture
```

Benchmark sources live under [`tests/benchmarks/cpu/`](cpu/):

- `numeric_loop.{avo,c,rs}` — 50,000,000-iteration numerical kernel with hot-loop helper (`mix_step`) and constant modulo (`% 97`).
- `sort_bench.{avo,c,rs}` — 400,000-element in-place `i64` Heapsort (`sift_down` + LCG initialization).
- `tree_update.{avo,c,rs}` — 50,000,000 Functional-But-In-Place (FBIP) persistent `TreeNode` updates (`bump_node`) with preserved `left`/`right` child pointers.
- `parser_scan.{avo,c,rs}` — 16,000,000-byte arithmetic expression lexer & precedence parser (`is_digit` helper + `+`/`-`/`*`/`;` stream).

## Compiler Optimizations Implemented in Week 31

1. **MIR Hot-Loop Helper Inlining** (`crates/avocet-mir/src/inline.rs`):
   - Inlines small, non-recursive, straight-line helpers called inside `while`/`for` loops before Perceus, FBIP, Escape Analysis, and MLIR/Cranelift lowering (`mix_step`, `is_digit`, `make_vec`, etc.).
   - Exposes cross-helper struct allocations to `escape.rs` for zero-RC stack promotion (`stack_promotions = 1`, `0` RC ops) while preserving dedicated FBIP functional updaters (`fn f(x: T, ...) -> T`).
2. **Perceus FBIP & Escape Analysis Tuning** (`crates/avocet-mir/src/fbip.rs`, `escape.rs`):
   - Backward preserved-field `dup` scanner skips pure non-mutating scalar/field instructions (`node.val + delta`), raising `bump_node` preserved-field RC elision to **100%** (`reuse_sites = 1`, `elided_rc_pairs = 2` for `left` and `right`).
   - Added configurable `RELEASE_MAX_STACK_LIST_ELEMS = 64` for scratch buffers while keeping the default `MAX_STACK_LIST_ELEMS = 16`.
3. **MLIR Hot-Loop & LLVM IR Tuning** (`crates/avocet-codegen-mlir/src/hot_opt.rs`, `llvm_lower.rs`):
   - Tags small pure/leaf helpers with `alwaysinline nounwind willreturn` and medium helpers with `inlinehint nounwind`.
   - Emits `add nsw i64` on lifted `scf.for` induction variables for LLVM SCEV trip-count/unroll proofs, folds constant `arith` operations, and lowers `avocet.stack_struct` / `avocet.stack_list` to zero-heap stack `alloca` slots.
4. **Cranelift Native Backend Tuning** (`crates/avocet-codegen-cranelift/src/jit.rs`):
   - **SSA Register Promotion (`LocalStorage::Reg`)**: promotes all non-address-taken locals from 8-byte stack slots directly into hardware registers.
   - **AOT Call Fast-Path**: skips JIT-only `set_call_site` / `has_trap` runtime polling around calls in AOT executables.
   - **Granlund–Montgomery Constant Division/Remainder**: strength-reduces signed `/` and `%` by positive constants (`d >= 2`) to `smulhi` + shift + multiply-subtract (eliminating 35-cycle x86 `idiv`).
   - **Inline `AvocetList` Access & Hoisting**: inlines `list[i]`, `list[i] = v`, `list.len`, and `list.push(v)` capacity fast-path, and hoists `(len, data_ptr)` of stable list parameters into entry-block registers.
   - **Inline AOT Perceus FBIP Header Check**: checks `*(old_ptr - 8) == 0` inline in `compile_fbip_cfg_fn` and reuses `old_ptr` directly on `fbip.fast` with **0 C-ABI runtime calls** (CoW fallback only when shared/atomic/pinned).
5. **Cranelift Control-Flow, Leaf FBIP & Contract BCE Follow-Up** (`crates/avocet-codegen-cranelift/src/{jit.rs,aot.rs}`):
   - **Direct Control-Flow Condition Lowering (`translate_cond`) + Unsigned Range Peephole**: lowers `while`, `if`, `and`, `or`, `not`, and scalar comparisons directly to `brif` without materializing `i64` booleans (`uextend`), folds `x >= lo and x <= hi` into a single unsigned `(x - lo) <=u (hi - lo)` check (`is_digit`), and marks OOB/grow/trap/CoW blocks with `set_cold_block`.
   - **Flag-Loop Jump Threading**: recognizes `while flag` / `while flag and rest` where `flag` starts `true` and is only set to `false` at branch exits (`running = false`, `reading = false`, `in_term = false`, `in_expr = false`), compiling those assignments into direct jumps to the loop exit block (`break`-equivalent CFG, eliminating flag registers and header re-checks).
   - **Scalar If-Conversion (`select` / x86 `cmov`)**: lowers pure 1-arm and 2-arm scalar conditional assignments (`if xs[swap_idx] < xs[left] { swap_idx = left }`, `if add_op == 1 { acc += term } else { acc -= term }`, `if op == 59 { pos += 1 }`) directly to `select` (`cmov`), eliminating unpredictable branch mispredictions.
   - **Single-Branch Fused FBIP + Zero-Frame `$unique` Leaf Specialization**: fuses `DropReuse` + `SwitchReuse` into a single `*(old_ptr - 8) == 0` branch with cold CoW blocks on general FBIP functions, and emits a zero-call, zero-branch `$unique` leaf specialization (`avocet_fn_<id>_<name>_unique`, literally `add [rcx], rdx; mov rax, rcx; ret`) dispatched when the caller statically proves unique ownership (`rc == 0`, `ThreadLocal`, unpinned).
   - **Contract & Control-Flow Bounds-Check Elimination (BCE)**: extracts verified `requires` bounds (`start >= 0`, `start <= end`, `end < xs.len`, `n >= 0`, `n <= buf.len`), runs greatest-fixpoint non-negative inference across loop cycles (`root <-> left <-> right <-> swap_idx`), propagates `proven_in_bounds` across `while`/`if`/`and` guards, and emits branchless `emit_list_get_unchecked` / `emit_list_set_unchecked` with zero OOB merge blocks (100% BCE on `sift_down` and `parse_stream`).
   - **Startup Baseline Subtraction**: `cpu_benchmarks_e2e` measures an empty-program baseline alongside raw wall-clock times so short workloads report accurate net compute ratios.

## R1 Re-measurement (2026-12-08, Windows x86_64)

Measured on the R1 worktree based on commit `c36c17d`, using the Release-profile command above. The Avocet workloads are built with `avocet build --release` (Cranelift AOT). The reference compilers were GCC 13.2.0 (`-O3`) and rustc 1.94.1 (`-C opt-level=3`). Each raw time is the median of five runs. Startup baselines were Avocet 15.83 ms, C 15.62 ms, and Rust 15.58 ms.

| Workload | Avocet raw (ms) | C raw (ms) | Avocet net (ms) | C net (ms) | Rust net (ms) | Net vs C | 90% minimum | Checksum |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | :--- | ---: |
| `numeric_loop` | 72.42 | 70.42 | 56.58 | 54.80 | 42.69 | 96.8% | Pass | 2399999909 |
| `sort_bench` | 68.65 | 57.66 | 52.82 | 42.05 | 50.50 | 79.6% | Below target | 3218632609 |
| `tree_update` | 105.25 | 81.44 | 89.41 | 65.82 | 59.02 | 73.6% | Below target | 199999997 |
| `parser_scan` | 38.73 | 31.64 | 22.90 | 16.02 | 20.79 | 70.0% | Below target | 3752465280 |

All four checksums matched the C and Rust references.
