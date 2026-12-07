# 10,000-Line Synthetic Project Incremental Build Benchmark (Week 24)

Measures the end-to-end `salsa` 0.18 + Cranelift function-level incremental build pipeline (`avocet-hir` → `avocet-mir` → `avocet-codegen-cranelift`) on a 20-module, **10,079-line** Avocet project (**440** concrete functions/methods, with `mod_01..mod_19` importing `mod_00`).

## Reproducing

```bash
# Release compiler profile (recommended)
cargo test -p avocet-codegen-cranelift --test incremental_10k_bench --release --offline -- --nocapture

# Unoptimized Debug compiler profile
cargo test -p avocet-codegen-cranelift --test incremental_10k_bench --offline -- --nocapture
```

## Measured Results (2026-12-07, Windows x86_64)

| Scenario | Debug Profile | Release Profile | Modules Reparsed / HIR / MIR | Functions Recompiled / Cached | Target KPI |
| :--- | ---: | ---: | :---: | :---: | :---: |
| **Cold Full Build** (`10,079` lines, `20` modules, `440` funcs) | `4,049.78 ms` | `1,283.26 ms` | `20 / 20 / 20` | `440 / 0` | — |
| **No-Op Rebuild** (0 edits) | `0.23 ms` | `0.06 ms` | `0 / 0 / 0` | `0 / 440` | — |
| **Single-Function Body Edit** (`mod_00.compute_00_05`, +3 lines shifting all downstream spans, imported by all 19 other modules) | **`23.01 ms`** (`fe=12.72ms`, `cg=10.16ms`) | **`8.22 ms`** (`fe=4.88ms`, `cg=3.32ms`) | **`1 / 1 / 1`** | **`1 / 439`** | **`< 100 ms` (PASS)** |

## Why Early-Cutoff & Function-Level Caching Work

1. **Span-Free `ModuleInterface` & `ModuleExport` (`avocet-hir`)**:
   - `module_interface` and `module_export` strip all `ByteSpan` and `insert_mut_at` offsets from exported signatures, so inserting or deleting lines inside a function body leaves `mod_00`'s exported surface bit-identical (`PartialEq`).
   - `salsa` short-circuits all **19** downstream importer modules with **0** HIR re-checks and **0** MIR re-lowerings.
2. **Span-Independent Structural MIR Fingerprints (`avocet-mir`)**:
   - `hash_mir_fn` hashes each function's signature, locals, statements, expressions, contracts, and Perceus/FBIP/escape CFG statistics while ignoring byte spans.
   - All **21** untouched sibling functions/methods in `mod_00` retain identical `mir_hash` values despite shifted line numbers, leaving **only 1** function (`compute_00_05`) to recompile in Cranelift.
3. **Cross-Module Signature Invalidation Accuracy**:
   - Verified in `incremental_cross_module_signature_change_propagates_to_importers`: changing `core_math.add_tax`'s return type from `i64` to `f64` alters `ModuleExport`, immediately invalidating `app_service` and emitting `E4001`.
