# Changelog

All notable changes to **Avocet (`.avo`)** are documented in this file.
Avocet follows [Semantic Versioning 2.0.0](https://semver.org/) and the Release Train defined in [`docs/milestone.md`](docs/milestone.md).

## [0.1.0-alpha.3] - 2026-12-07

Phase 2A completion release (Release 3, Weeks 13–22): complete bidirectional static type checker with trait bounds and `match` exhaustiveness, CFG-based MIR with LIFO `defer`/contract/invariant lowering, precision field/index MVS aliasing and 2nd-class reference escape ban, 64-bit `ObjHeader` Perceus runtime (`avocet-rt`), exact liveness + borrowing inference + FBIP in-place reuse + escape-analysis stack promotion + O(1)-stack deferred drop, Cranelift JIT Perceus/collection/generic monomorphization integration, and zero-leak memory audit across 200+ UI tests.

### Added
- **Bidirectional Static Type Checker, Trait Bounds & Exhaustiveness (`avocet-hir`, `avocet-diag`)**:
  - Contextual bidirectional type inference (`infer.rs`), strict no-implicit-numeric-casts with `E4001` explicit conversion patches, and complete `Option<T>`/`Result<T, E>` `?`/`??` typing.
  - Generic trait-bound checking (`<T: Printable + Describable>`, `E4014`), exhaustive `match` verification with `safe_auto_apply` missing-arm patch generation (`E4012`), and unreachable-arm warnings (`W4013`).
- **CFG MIR, LIFO `defer` & Precision MVS (`avocet-mir`, `avocet-cli`)**:
  - Control-flow-graph MIR (`cfg.rs`, `cfg_builder.rs`) lowering `defer` in strict LIFO order across both normal returns and `?` early returns, inserting `requires`/`old`/`ensures` and `struct invariant` checks, and exposing `avocet check --dump-mir`.
  - Field/index `AccessPath` disjoint aliasing (`E2041`) verified on a 30-case matrix and MVS 2nd-class reference escape ban (`E2043`).
- **Perceus Runtime (`runtime/avocet-rt`)**:
  - RFC-0001 §4.1 64-bit `ObjHeader` (`ref_count` 60b biased `-1`, `kind` 2b `ThreadLocal`/`SharedAtomic`/`StaticConst`, `flags` 2b `FLAG_PINNED`/`FLAG_DEBUG_INVARIANT`), `header_ptr == payload_ptr - 8` allocator, immortal `StaticBox<T>`, and FBIP `avocet_drop_reuse` / `avocet_alloc_at`.
  - Thread-local free-list Deferred Drop (`deferred.rs`) reclaiming 1,000,000-node deep linked lists in **37.86 ms** at O(1) stack depth (0 stack overflows) and supporting frame-budget incremental draining (`137 µs` peak per 256-node slice).
  - Perceus heap strings (`avocet_str_*`), dynamic lists (`avocet_list_*`), and uniform tagged union boxes (`avocet_tagged_*`, including `avocet_tagged_drop`).
  - Thread-local `AuditScope` & `JitAllocScope` leak/double-free/layout-mismatch verifier and fix for a `SharedAtomic` TOCTOU race in `avocet_drop_reuse` (verified across 4,000 concurrent race iterations).
- **Perceus Static Optimization Passes (`avocet-mir`)**:
  - Borrowing inference (read-only params default to `Borrowed`, **0** RC ops in read-only call chains) and Exact Liveness (`perceus.rs`).
  - FBIP reuse analysis & RC elision (`fbip.rs`): `drop(old)` + `StructInit` → `drop_reuse(old)` + `switch_reuse` (`fbip.fast` / `fbip.cow`) achieving **7.04×** speedup and **0** `malloc`/`free` across 100k unique updates.
  - Escape analysis & stack promotion (`escape.rs`): `StackStructInit` and `StackListInit` (`<= 16` elements) with **0** RC ops.
- **Cranelift JIT Perceus, Collections & Generic Monomorphization (`avocet-codegen-cranelift`)**:
  - Worklist-based generic monomorphization (`monomorph.rs`) specializing generic and trait-bounded functions before Cranelift IR lowering.
  - Full native JIT lowering for structs, enums, slices/lists, strings/interpolation, `Option`/`Result`, `match` (nested patterns + guards), `?`/`??`, `for`, LIFO `defer`, `impl`/`trait` methods (`mut self`), and native FBIP reuse CFGs (`jit_node_fbip_native.avo` hitting real `avocet_rt::alloc_stats().reuse_hits`).
- **Memory Stabilization, Profiling Report & 200+ UI Test Suite (`docs/reports/`, `.github/workflows/ci.yml`, `tests/ui/`)**:
  - Published [`docs/reports/perceus-v0.1.0-alpha.3.md`](docs/reports/perceus-v0.1.0-alpha.3.md) with release-mode Perceus benchmarks and memory audit findings.
  - Added Linux nightly ASAN/LSAN `sanitizer-audit` CI job.
  - Expanded UI suite to **204 `.avo` files** (including 84 end-to-end native Cranelift JIT `alpha3_*` tests verified with zero leaks) and **66 AI-JSON v1.0 snapshots**.

## [0.1.0-alpha.2] - 2026-12-07

Phase 1 completion release (Release 2, Weeks 7–12): full EBNF grammar frontend (`struct`, `invariant`, `enum`, `trait`, `impl`, generics, multi-file modules, collections, `Option`/`Result`, lambdas, `match` + guards, `for`, `defer`, `async`/`await`), hardened multi-error recovery, canonical idempotent `avocet fmt`, 100k-case `proptest` fuzzing, and Phase 1 freeze of RFC-0001~0005.

### Added
- **Data Types & Invariants (`avocet-parser`, `avocet-hir`, `avocet-mir`)**:
  - `struct` declarations with field defaults and `invariant` boolean clauses, `enum` declarations with unit/tuple/struct variants, `StructLit` construction, and `.` field/variant resolution (`E4008` unknown member, `E4009` missing required field).
- **Traits, Implementations, Generics & Multi-File Modules (`avocet-parser`, `avocet-hir`, `avocet-mir`)**:
  - `trait` (`FnSignature`), `impl [GenericParams] [Path for] Type`, `self`/`mut self` receivers, `Self` type, and call-site generic arguments (`f<T>(args)`).
  - Trait conformance verification (`E4010` missing trait method, `E4008` unknown trait method, `E4003`/`E4001` signature checks), generic substitution/inference (`Ty::substitute`, `Ty::infer_generic_bindings`), and MVS verification (`E2042`/`E2041`) inside `impl` bodies and `mut self` calls.
  - Dependency-ordered multi-file module resolution (`ModuleRegistry`, `lower_project`) for `use Path [as IDENT]` and cross-module `pub` visibility checks (`E4011`).
- **Collections, `Option`/`Result`, Lambdas & `match` (`avocet-parser`, `avocet-hir`, `avocet-mir`)**:
  - Map literals (`{"k": v}`, `{:}`), tuple positional access (`.0`, `.1`), lambdas (`|| expr`, `|x| expr`, `|a: T| { ... }`), `match` expressions with pattern guards (`if`), and rich patterns (wildcard, literals, bindings, tuples, `Ok`/`Err`/`Some`, enum unit/tuple/struct variants).
  - First-class `Ty::Result { ok, err }` & `Option<T>` (`T?`), built-in `Ok`/`Err`/`Some` constructors, `.map`/`.map_err` combinators, and strict `?` propagation / `??` coalescing checks.
- **Control Flow, `defer`, Async Blocks & Hardened Error Recovery (`avocet-parser`, `avocet-hir`, `avocet-mir`)**:
  - `for Pattern in Expr Block`, `defer (Block | Expr)`, and `async { ... }` block expressions.
  - Complete top-level & statement synchronization tables (`is_top_level_sync`, `is_stmt_sync`) verified across 30 broken `.avo` syntax files with zero panics and multi-`E1xxx` AI-JSON snapshots.
- **Canonical Formatter (`avocet fmt`) & 100k `proptest` Fuzzing (`avocet-parser`, `avocet-cli`, `.github/workflows/ci.yml`)**:
  - AST-based canonical idempotent formatter (`format_source`, `format_program`) wired to `avocet fmt <PATHS...> [--check] [--stdout]`, verified `fmt(fmt(src)) == fmt(src)` across all valid UI files.
  - 100,000-case `proptest` lexer/parser fuzzing suite (`fuzz_proptest.rs`) with 0 crashes integrated into CI.
- **Phase 1 Specification Freeze (`docs/rfcs/`, `docs/spec/`)**:
  - Froze RFC-0001~0005 (`v0.1.0-alpha.2`) and synchronized `docs/spec/avocet-spec.md` & `docs/spec/avocet-spec.ko.md` (`spec_version: 0.2.1`).
  - Expanded UI test suite to **105 `.avo` files** and **56 AI-JSON v1.0 snapshots**.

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
