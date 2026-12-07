# Changelog

All notable changes to **Avocet (`.avo`)** are documented in this file.
Avocet follows [Semantic Versioning 2.0.0](https://semver.org/) and the Release Train defined in [`docs/milestone.md`](docs/milestone.md).

## [0.1.0-alpha.1] - 2026-12-07

First end-to-end vertical slice release (Phase 1A, Weeks 1–6): native Cranelift JIT execution of inline tests with contracts, static MVS aliasing/immutability verification, RFC-0002 AI-JSON v1.0 diagnostics, and built-in `salsa`-backed MCP server.

### Added
- **Workspace & CI (`Cargo.toml`, `.github/workflows/ci.yml`, `.github/workflows/release.yml`)**:
  - Rust Edition 2024 Cargo workspace with 9 core crates and cross-platform CI/release packaging (`x86_64`/`aarch64` Linux, `aarch64` macOS, `x86_64` Windows).
- **AI-JSON v1.0 Diagnostics (`avocet-diag`, `docs/spec/ai-json-v1.0.schema.json`)**:
  - Exact UTF-8/CRLF `ByteSpan` → 1-based `LineCol` mapping, multi-span (`primary` / `conflict` / `secondary`) reporting, `context_symbols`, deterministic `TextEdit` patches, and `validate_v1_schema`.
  - Diagnostic codes `E1001`–`E1030` (syntax & forbidden patterns), `E2041`–`E2042` (MVS aliasing & immutability), `E3012`/`E3013`/`E3099` (runtime contracts & assertions), and `E4001`–`E4007` (type checker & `const`).
- **Frontend (`avocet-lexer`, `avocet-parser`)**:
  - Error-recovering recursive descent + Pratt parser for `fn`, `pub`, `async`, `let`/`mut`, top-level and block-scoped `const`, `use`, `if`/`else`, `while`, `return`, `requires`/`ensures`, `old(...)`, `test`, `assert`, `f32`/`f64`, explicit casts, and native string interpolation (`"val={x}, fmt={y:.2}"`).
  - Dedicated forbidden-syntax diagnostics and `safe_auto_apply` patches for `;` (`E1010`), `::` (`E1011`), `&&`/`||`/`!` (`E1012`), `null`/`nil`/`None` (`E1013`), `try`/`catch`/`throw` (`E1014`), `class` (`E1015`), and `&`/`'a` (`E1016`).
- **Static Analysis (`avocet-hir`, `avocet-mir`)**:
  - Two-pass module symbol table, function-boundary and contract type checking, contextual local type inference, strict no-implicit-numeric-casting, and compile-time `const` validation (`E4007`).
  - MVS exclusive mutable access checker (`E2041`: `primary` + `conflict` spans + `.clone()` patch) and immutability checker (`E2042`: `let mut` / `: mut` patches).
- **Cranelift JIT Backend (`avocet-codegen-cranelift`)**:
  - Native Cranelift 0.116 JIT compilation for `i64`, `f32`, `f64`, `bool`, `const`, control flow, short-circuit `and`/`or`, recursion, explicit numeric casts, and in-place `mut` pointer parameter passing.
  - Runtime `requires` (`E3012`), entry-snapshotted `old(...)` + `ensures` (`E3013`), and `assert` (`E3099`) checks with UB-free thread-local trap unwinding (`bank_ok.avo` executes in `< 10 ms`).
- **Built-in MCP Server (`avocet-mcp`) & CLI (`avocet-cli`)**:
  - Single binary `avocet` with `check`, `test`, and `mcp --transport stdio` subcommands.
  - `salsa` 0.18 incremental virtual buffer engine (`< 10 ms` check latency), `avocet_check`, `avocet_apply_patch`, `avocet_run_tests`, repeat-error `escalation_recommended` guardrail, and compile-time embedded `avocet://spec/compact`.
- **Phase 0 Prototype & Regression Suite (`tools/proto-py/`, `tests/ui/`)**:
  - Stdlib-only Python 3.10+ reference prototype (`avocet_proto.py`) and automated parity comparator (`compare_regression.py`).
  - 59 UI test `.avo` files with `insta` AI-JSON v1.0 snapshots and end-to-end MCP self-healing loop tests.

### Notes (Alpha)
- Syntax, IR, and AI-JSON patch strategies remain subject to refinement across `v0.1.0-alpha.*` releases (next: Release 2 `v0.1.0-alpha.2` covering full EBNF `struct`/`enum`/`trait`/`impl`/`match`/`defer` and `avocet fmt`).
