# Avocet `v0.1.0-beta.1` Phase 2 Completion QA & Benchmark Report

- **Release**: `v0.1.0-beta.1` (Release 4 — Phase 2B, Weeks 23–32; Phase 2 Completion)
- **Date**: 2026-12-08
- **Host Measurement Environment**: Windows x86_64 MSVC (`rustc` 1.99.0 stable, `gcc -O3`, `rustc -C opt-level=3`, `--release` compiler profile)
- **Core Pipeline**:
  - **Debug / Incremental Path**: `avocet-lexer` → `avocet-parser` → `avocet-hir` (`salsa` 0.18) → `avocet-mir` (MVS, Perceus Liveness/FBIP/Escape, Hot-Loop Inlining) → `avocet-codegen-cranelift` (`cranelift-jit` / `cranelift-object` AOT + `avocet-rt` static link)
  - **Release**: MLIR text analysis and experimental LLVM IR emission (`--emit-llvm-ir`). Cranelift AOT generates native executables in both modes.

---

## 1. Release 4 (`v0.1.0-beta.1`) Gate Summary

| Release Gate (`docs/milestone.md`) | Measured Result | Target | Status |
| :--- | :--- | :--- | :---: |
| **Native builds and experimental LLVM IR** | Both modes use Cranelift AOT. Release also runs MLIR analysis and can emit LLVM IR | LLVM-generated executable | **PARTIAL** |
| **10k-line incremental library build** | **8.22 ms** (Release profile) for one edit, with one function recompiled and 439 cached | `< 100 ms` | **PASS (library)** |
| **Core CPU benchmarks vs C (`-O3`)** | [Per-workload results and reproduction command](../../tests/benchmarks/phase2_cpu_report.md) | 90–100% of C `-O3` | **BELOW TARGET** |
| **Structured concurrency** | HIR/MIR checks and Rust runtime tests cover parts of `task.scope` and RC promotion | Compiled Avocet task execution under TSAN | **PARTIAL** |
| **Perceus FBIP & memory safety** | Rust runtime microbenchmarks cover FBIP and Deferred Drop. ASAN/LSAN covers Rust runtime tests. The JIT guard reclaims live allocations at teardown | Compiled programs release their own allocations | **PARTIAL** |
| **MLIR `avocet` Dialect, Contract BCE & MVS `noalias`** | 100% bounds-check elimination on contracted loops (`mlir_contract_loop_bce.avo`: 0 `avocet_aot_trap(9001)`), MVS `noalias` & `@llvm.assume` emitted & verified | 100% contracted loop BCE | **PASS** |
| **Package Manager (`avocet pkg`) & Workspaces** | `Avocet.toml`, deterministic SHA-256 `Avocet.lock`, local `path` & `git` (branch/tag/rev) deps, cycle detection, multi-package `test`/`build`/`build --release` | Multi-pkg build & test | **PASS** |
| **Frontend Quality, Fuzzing & AI-Native MCP** | **209** `.avo` UI files, **67** AI-JSON v1.0 snapshots, **100,000** `proptest` fuzz cases (**0** crashes in `1.36 s`), CRLF/LF lexer parity fixed, MCP `< 10 ms` check & 2-loop self-healing | 0 crashes, 0 warnings | **PASS** |

---

## 2. Reproducing All Measurements

```bash
# 1. Code formatting & strict Clippy (including --all-features)
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings

# 2. Full Debug & Release workspace test suites
cargo test --workspace
cargo test --workspace --release

# 3. 10,079-line incremental build benchmark (--release)
cargo test -p avocet-codegen-cranelift --test incremental_10k_bench --release -- --nocapture

# 4. Perceus FBIP, ThreadLocal vs SharedAtomic RC, and Deferred Drop profiling (--release)
cargo test -p avocet-rt --test rt_perceus_profile_tests --release -- --nocapture

# 5. Core CPU benchmarks vs C (-O3) and Rust (-C opt-level=3) (--release)
cargo test -p avocet-cli --test cpu_benchmarks_e2e --release -- --nocapture

# 6. 100k proptest parser fuzzing & MLIR dialect verification (--release)
cargo test -p avocet-parser --test fuzz_proptest --release
cargo test -p avocet-codegen-mlir --features mlir --release
```

---

## 3. Core CPU Benchmarks (Release Profile, Median of 5 Runs)

The [Week 31 CPU benchmark report](../../tests/benchmarks/phase2_cpu_report.md) records the measurements for all four workloads. The executable uses Cranelift AOT.

---

## 4. Incremental Compilation & Perceus Runtime Metrics (`--release`)

### 4.1 10,079-Line Multi-Module Incremental Build (20 Modules, 440 Functions)

The [10k-line benchmark](../../tests/benchmarks/incremental_10k.md) measures the in-process library cache. The CLI performs a fresh build.

### 4.2 Perceus Runtime Micro-Benchmarks (`runtime/avocet-rt`, `--release`)

| Micro-Benchmark | Result | Comparison / Notes |
| :--- | :--- | :--- |
| **FBIP In-Place Reuse (100k `Node` updates)** | **`116 µs`** (`allocs=1`, `reuse_hits=100,000`) | **59.8× faster** than naive alloc/free (`6,938 µs`, `allocs=100,001`) |
| **Thread-Local Non-Atomic RC (`kind=00`, 200k pairs)** | **`388 µs`** (`~1.94 ns/pair`) | **11.25× faster** than `SharedAtomic` (`kind=01`: `4,364 µs`) |
| **Deferred Drop (1,000,000-node deep list)** | **`22.70 ms`** (`~22.7 ns/node`) | **O(1)** call-stack depth, 0 stack overflows |
| **Incremental Frame-Budget Drain (10k nodes, 256/slice)** | `40` slices, peak **`17 µs`** | `< 0.11%` of a 16.6 ms 60 FPS frame |

---

## 5. Week 32 Stabilization QA Findings & Fixes

During Phase 2 termination QA (Week 32), the following stabilization fixes were applied before tagging `v0.1.0-beta.1`:

1. **Cross-Platform CRLF Unterminated String Span Bug (`crates/avocet-lexer/src/lib.rs`)**:
   - *Finding*: `lex_string` only broke on `'\n'`, causing Windows CRLF (`\r\n`) source files to include `'\r'` in unterminated string spans and fail `err_unterminated_string.snap` (`col_end: 34` instead of `33`).
   - *Fix*: Updated `lex_string` to terminate on `'\n' | '\r'` and added `unterminated_string_has_identical_span_across_lf_and_crlf` unit test ensuring byte/column parity across LF and CRLF line endings.
2. **Rust 1.99 Strict Clippy Cleanliness (`avocet-mir`, `avocet-codegen-cranelift`, `avocet-codegen-mlir`)**:
   - *Finding*: 7 new Rust 1.99 `clippy::collapsible_match` and `clippy::while_let_loop` lints tripped `-D warnings`.
   - *Fix*: Refactored all 7 sites cleanly; `cargo clippy --workspace --all-targets --all-features -- -D warnings` passes with 0 warnings.
3. **Cross-Platform Release Packaging & Gate Hardening (`.github/workflows/release.yml`, `ci.yml`, `beta1_release_qa_e2e.rs`)**:
   - Added release-profile KPI/MLIR/fuzz gates, native release binary smoke tests, and bundled `docs/reports/phase2-v0.1.0-beta.1.md` + `stdlib/std/arena.avo` into all 4 target release archives (`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `aarch64-apple-darwin`, `x86_64-pc-windows-msvc`).
   - Added `crates/avocet-cli/tests/beta1_release_qa_e2e.rs` verifying CLI/MCP version parity, Debug vs Release AOT execution parity + verified LLVM IR, multi-package workspace build/test, and release artifact synchronization.
