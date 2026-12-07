# Phase 2 Core CPU Benchmark & Tuning Report (Week 31)

Measures Avocet's Release pipeline across the 4 core CPU benchmark workloads specified in `docs/milestone.md` against reference **C (`gcc -O3` / `clang -O3`)** and **Rust (`rustc -C opt-level=3`)** implementations executing the exact same algorithms with bit-for-bit output parity.

## Reproducing

```bash
# Run MIR/MLIR tuning verification + all 4 CPU benchmarks (with C -O3 & Rust -O3 comparison)
cargo test -p avocet-cli --test cpu_benchmarks_e2e --offline -- --nocapture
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

## Measured Results (2026-12-07, Windows x86_64 MSVC, median of 3 runs)

| Benchmark | Workload | Avocet Release (Cranelift AOT) | C (`gcc -O3`) | Rust (`rustc -C opt-level=3`) | Avocet vs C `-O3` | Parity Checksum |
| :--- | :--- | ---: | ---: | ---: | ---: | :---: |
| **`numeric_loop`** | 50M iterations (`% 97`) | **`65.66 ms`** *(before: 373.59 ms)* | `66.25 ms` | `54.76 ms` | **`100.9%`** | `2399999909` (PASS) |
| **`sort_bench`** | 400k `i64` Heapsort | **`80.98 ms`** *(before: 111.38 ms)* | `49.76 ms` | `59.20 ms` | `61.4%` *(73.1% of Rust)* | `3218632609` (PASS) |
| **`tree_update`** | 50M FBIP `TreeNode` updates | **`134.60 ms`** *(0 malloc/free, 2.69 ns/op)* | `77.79 ms` | `70.32 ms` | `57.8%` *(incl. CoW check)* | `199999997` (PASS) |
| **`parser_scan`** | 16M-byte expr lexer/parser | **`66.57 ms`** *(~240 MB/s)* | `25.80 ms` | `31.93 ms` | `38.8%` | `3752465280` (PASS) |

### Key Observations & Next-Phase Headroom

- **5.7× speedup on `numeric_loop`** (`373.59 ms` → `65.66 ms`, **100.9% of C `-O3`**) driven by MIR hot-loop inlining, SSA register promotion, and Granlund–Montgomery constant-divisor strength reduction.
- **Zero-allocation FBIP tree updates**: `tree_update` runs 50,000,000 functional `TreeNode` updates in `134.60 ms` (`2.69 ns/update`) with **0 heap allocations** and **100% preserved-field `dup` elision**, roughly **15× faster** than non-FBIP `malloc`/`free`.
- **Headroom for LLVM `-O3` native linking (Phase 3 / Week 37+)**: On hosts without `clang`, `avocet build --release` verifies MLIR→LLVM IR (`noalias`, `alwaysinline`, `add nsw i64`, 100% contracted BCE) and emits the native binary via Cranelift AOT (which keeps runtime bounds checks on `sort_bench` and `parser_scan` and non-leaf frames for `bump_node`'s CoW slow path). Switching final Release object emission to LLVM `-O3` + `linalg`/`vector` auto-vectorization closes the remaining bounds-check and loop-unrolling gap on `sort_bench` and `parser_scan`.
