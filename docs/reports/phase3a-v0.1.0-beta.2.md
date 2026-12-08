# Avocet `v0.1.0-beta.2` Phase 3A Completion QA, Latency & Multi-Target Report

- **Release**: `v0.1.0-beta.2` (Release 5 — Phase 3A, Weeks 33–40)
- **Date**: 2026-12-08
- **Host Measurement Environment**: Windows x86_64 MSVC (`rustc 1.99.0`, `gcc` AVX2+FMA, Node.js `v24.20.0`)
- **Language Spec Version**: `v0.4.0` (`docs/spec/avocet-spec.md`, `docs/spec/avocet-spec.ko.md`)

---

## 1. Release 5 (`v0.1.0-beta.2`) Gate Summary

| Release Gate (`docs/milestone.md`) | Verification Target | Measured Result | Status |
| :--- | :--- | :--- | :---: |
| **`avocet mcp` Full Spec (5 Tools, 3 Resources, Guardrails)** | `avocet_check`, `avocet_apply_patch`, `avocet_query_symbol`, `avocet_run_tests`, `avocet_slice_context`, 3 resources, `W9001` & `escalation_recommended`, Streamable HTTP | 100% implemented & verified (`ai_self_healing_bench_30`: **29/30 = 96.7%** healed/guarded in ≤2 loops, **100%** guardrails) | PASS |
| **MCP & LSP 10k-Line Latency (`< 10 ms`)** | 25-module / 10,598-line incremental check, symbol query, context slicing, LSP `didChange`/`hover` | MCP `inc_edit` **`0.712 ms`**, `query_symbol` **`2.687 ms`**, `slice_context` **`0.014 ms`**; LSP `didChange` **`0.660 ms`**, `hover` **`0.582 ms`** | PASS |
| **VS Code / Cursor IDE Extension Preview** | TextMate grammar, snippets, `avocet lsp` & `avocet mcp` wiring, `.vsix` preview package | Zero-dependency `.vsix` OPC archive (`avocet-lang-0.1.0-beta.2.vsix`, 8 entries, valid ZIP/XML manifest) | PASS |
| **MLIR `linalg` → `affine` → `vector` SIMD** | `std.par` (`map`/`zip_map`/`reduce`), AVX-512/AVX2/NEON/RVV, `scale_add` vs manual C AVX2+FMA | `scale_add` **91.9%** (`11.52 GB/s`), `dot_reduce` **91.3%** (`38.44 GB/s`), 100% checksum parity | PASS |
| **WebAssembly (`wasm32-wasip2`) + WIT** | Single-threaded non-atomic RC (0 atomic ops), auto WIT, JS (Node) & Python (`wasmtime`) hosts | Live Node.js v24 V8 zero-wrapper execution + contract trap + embedded `avocet.wit` verified | PASS |
| **4-Target Cross-Compilation Matrix** | `x86_64`, `aarch64-*` (ELF & Mach-O), `riscv64gc-*` (ELF + RVV), `wasm32-wasip2` | All 4 targets verified (`EM_X86_64`, `EM_AARCH64`, `CPU_TYPE_ARM64`, `EM_RISCV`, WASM V8 parity `5178`) + QEMU CI job | PASS |

---

## 2. Week-by-Week Deliverables (Weeks 33–40)

- **Week 33**: `avocet_query_symbol` & BFS token-budgeted `avocet_slice_context` over `salsa`-backed `ProjectSymbolIndex` (`crates/avocet-hir/src/index.rs`, `crates/avocet-mcp/src/db.rs`).
- **Week 34**: `avocet://project/api-index` & `avocet://diagnostics/live` resources, `W9001` contract-weakening guardrail (`crates/avocet-mcp/src/guardrails.rs`), repeat-error escalation, and zero-dependency Streamable HTTP transport (`crates/avocet-mcp/src/http.rs`).
- **Week 35**: Full `avocet-lsp` (LSP 3.17) sharing `avocet-mcp`'s `salsa` queries (`publishDiagnostics`, `hover`, `definition`, `completion`, AI-JSON `codeAction`, inline test `codeLens` + Cranelift JIT `avocet.runTest`, `documentSymbol`, `formatting`).
- **Week 36**: Zero-dependency VS Code / Cursor extension (`tools/vscode-avocet/`) and 30-task AI Self-Healing Benchmark v1 (`tests/benchmarks/ai_self_healing_v1_report.md`: **96.7%** healed/guarded in ≤2 loops, `0.09 ms` average check latency).
- **Week 37**: Canonical `stdlib/std/par.avo`, MLIR `tensor`/`linalg`/`affine`/`vector` SIMD pipeline (producer-consumer loop fusion, One-Shot Bufferization, FMA contraction, AVX-512/AVX2/ARM NEON/RISC-V RVV), hardware AVX2+FMA/NEON runtime kernels (`runtime/avocet-rt/src/simd.rs`), and SIMD benchmark report (`tests/benchmarks/simd_report.md`).
- **Week 38**: Single-threaded non-atomic RC WASM lowering (`wasm_lower.rs`), lossless WASI 0.2 Component Model WIT auto-generator (`wit.rs`), zero-dependency Core `.wasm` + Component `.component.wasm` binary encoder (`wasm_emit.rs`), and zero-wrapper Node.js / Python `wasmtime` hosts (`tests/wasm/`).
- **Week 39**: Multi-target `CompileTarget` & Cranelift `x86`/`arm64`/`riscv64` cross-object codegen, ARM64 NEON & RISC-V RVV `avocet-rt` hardening, `avocet build --target=...`, and 4-target QEMU CI matrix (`.github/workflows/ci.yml`).
- **Week 40**: MCP/LSP 10k-line latency & memory stability regression gate (`beta2_release_qa_e2e.rs`), VS Code `.vsix` preview packager (`tools/vscode-avocet/package-vsix.mjs`), version bump to `v0.1.0-beta.2`, and Release 5 packaging.

---

## 3. MCP / LSP 10k-Line Latency & Memory Regression (Release Mode)

*(Measured by `cargo test -p avocet-cli --test beta2_release_qa_e2e --release --offline -- --nocapture`)*

- **Dataset**: 25 modules, 800 functions, 10,598 lines (167 KB) of Avocet source with cross-module `use` dependencies, struct `invariant`s, and `requires` contracts.
- **Memory & Stability**: 20 consecutive incremental `didChange` / `avocet_check` cycles executed with exact bounded virtual-file tracking and zero runaway buffer growth.

| Operation (10,598 lines, 25 modules) | Measured Latency (Release) | KPI Target | Status |
| :--- | :---: | :---: | :---: |
| MCP Cold/Warm Full Workspace Check (`avocet_check`, 25 files) | `29.01 ms` | `< 100 ms` | PASS |
| MCP Incremental Single-File Edit (`avocet_check`, 20-run median) | **`0.712 ms`** | `< 10 ms` | PASS |
| MCP Symbol Index Query (`avocet_query_symbol`, depth 1) | **`2.687 ms`** | `< 10 ms` | PASS |
| MCP Token-Budgeted Context Slicing (`avocet_slice_context`, 1500 tokens) | **`0.014 ms`** | `< 10 ms` | PASS |
| LSP Incremental Edit (`textDocument/didChange`, 20-run median) | **`0.660 ms`** | `< 10 ms` | PASS |
| LSP Hover (`textDocument/hover`, 20-run median) | **`0.582 ms`** | `< 10 ms` | PASS |

---

## 4. Reproducing All Release 5 Gates

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --offline -- -D warnings
INSTA_UPDATE=no cargo test --workspace --offline
cargo test -p avocet-cli --test beta2_release_qa_e2e --release --offline -- --nocapture
cargo test -p avocet-cli --test simd_benchmarks_e2e --features mlir --release --offline -- --nocapture
cargo test -p avocet-mcp --test ai_self_healing_bench_30 --release --offline -- --nocapture
node tools/vscode-avocet/package-vsix.mjs
```
