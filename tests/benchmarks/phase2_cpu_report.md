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
5. **Cranelift Control-Flow, Leaf FBIP & Contract BCE Follow-Up** (`crates/avocet-codegen-cranelift/src/{jit.rs,aot.rs}`):
   - **Direct Control-Flow Condition Lowering (`translate_cond`) + Unsigned Range Peephole**: lowers `while`, `if`, `and`, `or`, `not`, and scalar comparisons directly to `brif` without materializing `i64` booleans (`uextend`), folds `x >= lo and x <= hi` into a single unsigned `(x - lo) <=u (hi - lo)` check (`is_digit`), and marks OOB/grow/trap/CoW blocks with `set_cold_block`.
   - **Flag-Loop Jump Threading**: recognizes `while flag` / `while flag and rest` where `flag` starts `true` and is only set to `false` at branch exits (`running = false`, `reading = false`, `in_term = false`, `in_expr = false`), compiling those assignments into direct jumps to the loop exit block (`break`-equivalent CFG, eliminating flag registers and header re-checks).
   - **Scalar If-Conversion (`select` / x86 `cmov`)**: lowers pure 1-arm and 2-arm scalar conditional assignments (`if xs[swap_idx] < xs[left] { swap_idx = left }`, `if add_op == 1 { acc += term } else { acc -= term }`, `if op == 59 { pos += 1 }`) directly to `select` (`cmov`), eliminating unpredictable branch mispredictions.
   - **Single-Branch Fused FBIP + Zero-Frame `$unique` Leaf Specialization**: fuses `DropReuse` + `SwitchReuse` into a single `*(old_ptr - 8) == 0` branch with cold CoW blocks on general FBIP functions, and emits a zero-call, zero-branch `$unique` leaf specialization (`avocet_fn_<id>_<name>_unique`, literally `add [rcx], rdx; mov rax, rcx; ret`) dispatched when the caller statically proves unique ownership (`rc == 0`, `ThreadLocal`, unpinned).
   - **Contract & Control-Flow Bounds-Check Elimination (BCE)**: extracts verified `requires` bounds (`start >= 0`, `start <= end`, `end < xs.len`, `n >= 0`, `n <= buf.len`), runs greatest-fixpoint non-negative inference across loop cycles (`root <-> left <-> right <-> swap_idx`), propagates `proven_in_bounds` across `while`/`if`/`and` guards, and emits branchless `emit_list_get_unchecked` / `emit_list_set_unchecked` with zero OOB merge blocks (100% BCE on `sift_down` and `parse_stream`).
   - **Startup Baseline Subtraction**: `cpu_benchmarks_e2e` measures an empty-program baseline (`avo=8.54 ms`, `c=8.78 ms`, `rs=8.35 ms`) alongside raw wall-clock times so short workloads report accurate net compute ratios.

## Measured Results (2026-12-08, Windows x86_64 MSVC, median of 5 runs)

Empty-program process startup baseline: **Avocet `8.54 ms`**, **C `-O3` `8.78 ms`**, **Rust `-O3` `8.35 ms`**.

| Benchmark | Workload | Avocet Raw *(prev)* | C `-O3` Raw | Avocet Net | C `-O3` Net | Rust `-O3` Net | Net vs C `-O3` | Parity Checksum |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | :---: |
| **`numeric_loop`** | 50M iters (`% 97`) | **`64.14 ms`** *(65.66 ms)* | `62.78 ms` | **`55.60 ms`** | `54.00 ms` | `41.83 ms` | **`97.1%`** *(raw 97.9%)* | `2399999909` (PASS) |
| **`sort_bench`** | 400k `i64` Heapsort | **`59.67 ms`** *(80.98 ms)* | `47.02 ms` | **`51.13 ms`** | `38.24 ms` | `65.14 ms` | **`74.8%`** *(raw 78.8%)* | `3218632609` (PASS) |
| **`tree_update`** | 50M FBIP updates | **`99.35 ms`** *(134.60 ms)* | `75.79 ms` | **`90.82 ms`** | `67.01 ms` | `59.45 ms` | **`73.8%`** *(raw 76.3%)* | `199999997` (PASS) |
| **`parser_scan`** | 16M-byte expr parser | **`29.80 ms`** *(66.57 ms)* | `23.97 ms` | **`21.27 ms`** | `15.19 ms` | `20.82 ms` | **`71.4%`** *(raw 80.4%, 97.9% of Rust)* | `3752465280` (PASS) |

### Key Observations & Next-Phase Headroom

- **2.23× speedup on `parser_scan`** (`66.57 ms` → `29.80 ms` raw; `21.27 ms` net, **~752 MB/s** and **97.9% of `rustc -C opt-level=3`**): direct `translate_cond`, `(ch - 48) <=u 9` range peephole, 100% contract BCE, `cmov` if-conversion, and flag-loop jump threading eliminated all 3 loop flags, all register spills, and all per-byte bounds checks.
- **26.3% faster `sort_bench`** (`80.98 ms` → `59.67 ms` raw; `51.13 ms` net, **74.8% of `gcc -O3`** and **at/above `rustc -C opt-level=3` parity**): greatest-fixpoint `non_neg` + `requires` BCE eliminated 100% of bounds checks in `sift_down`, while `select` (`cmovl`) eliminated both child-comparison branches.
- **26.2% faster `tree_update`** (`134.60 ms` → `99.35 ms` raw; `90.82 ms` net = `1.82 ns/update`, **73.8% of `gcc -O3`**): static unique-ownership analysis dispatches `bump_node` to the 0-branch, 0-call leaf `bump_node$unique` (`add [rcx], rdx; mov rax, rcx; ret`), while general shared callers still take the fused single-branch CoW-safe `bump_node`.
- **Headroom for LLVM `-O3` native linking (Phase 3 / Week 37+)**: Remaining ~20–25% gap to `gcc -O3` on `sort_bench`/`tree_update`/`parser_scan` comes from Cranelift's backend-level differences (Win64 leaf `push rbp/pop rbp` prologues, cross-iteration memory load forwarding of `xs[root]` in `sift_down`, and loop unrolling/auto-vectorization), which LLVM `-O3` handles natively when linking MLIR→LLVM IR in Phase 3.
