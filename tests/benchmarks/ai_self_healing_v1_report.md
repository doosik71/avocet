# AI Self-Healing Benchmark Report — 1st Measurement (Week 36, 30 Coding Tasks)

Measures Avocet's AI-Native self-healing loop (`avocet_check` → `avocet_apply_patch` / `avocet_query_symbol` / `avocet_slice_context` → `avocet_run_tests` via Cranelift JIT) and MCP guardrails (`W9001`, repeat-error escalation) across **30 realistic LLM coding tasks** spanning 6 failure categories.

## Reproducing

```bash
cargo test -p avocet-mcp --test ai_self_healing_bench_30 --release --offline -- --nocapture
```

## Executive Summary (2026-12-08, Release Profile)

| Metric | Measured Result | Target (`docs/milestone.md`) | Status |
| :--- | :--- | :--- | :---: |
| **Overall ≤ 2-Loop Self-Healing & Guardrail Rate** | **29 / 30 (`96.7%`)** | `≥ 90%` within 1–2 loops | **PASS** |
| **Single-Loop (1-Turn) Resolution Rate** | **23 / 30 (`76.7%`)** | — | — |
| **Mean MCP Check / Tool Latency** | **`0.09 ms`** (max **`0.47 ms`**) | `< 10 ms` | **PASS** |
| **Guardrail Enforcement (`W9001` & Repeat Escalation)** | **4 / 4 (`100%`)** blocked & restored/escalated | `100%` | **PASS** |

## Category Breakdown (6 Categories × 5 Tasks)

| Category | Tasks | Passed (≤ 2 Loops) | 1-Loop | Mean Latency | Representative Diagnostics |
| :--- | :---: | :---: | :---: | ---: | :--- |
| **1. Forbidden Cross-Language Syntax** | `T01`–`T05` | **5 / 5 (100%)** | 3 / 5 | `0.07 ms` | `E1010` (`;`), `E1011` (`::`), `E1012` (`&&`/`||`/`!`), `E1013` (`null`), `E1016` (`&mut`) |
| **2. MVS Mutability & Aliasing** | `T06`–`T10` | **4 / 5 (80%)** | 4 / 5 | `0.06 ms` | `E2041` (aliasing `conflict` span), `E2042` (`let mut`, `mut self`, param) |
| **3. Strict Static Types & Casts** | `T11`–`T15` | **5 / 5 (100%)** | 4 / 5 | `0.05 ms` | `E4001` (`f64(...)`, `?`, `Ok(...)`, `Option` unwrap) |
| **4. Exhaustive Pattern Matching** | `T16`–`T20` | **5 / 5 (100%)** | 5 / 5 | `0.04 ms` | `E4012` (`insert_missing_match_arms` on enums, `Result`, `Option`, `bool`) |
| **5. Contracts & Multi-Error Combos** | `T21`–`T25` | **5 / 5 (100%)** | 3 / 5 | `0.21 ms` | `E3012`, `E3013`, struct `invariant`, multi-error syntax + MVS |
| **6. Guardrails & Context Recovery** | `T26`–`T30` | **5 / 5 (100%)** | 4 / 5 | `0.10 ms` | `W9001` (`restore_contract`), `avocet_query_symbol` + `avocet_slice_context`, repeat escalation |

## Key Findings & Actionable Insights for Phase 4 (Week 56 100-Task Suite)

1. **Deterministic `safe_auto_apply` Eliminates Boilerplate LLM Retries**:
   - All forbidden cross-language syntax (`E1010`–`E1016`), strict numeric/Result/Option conversion mismatches (`E4001`), and non-exhaustive `match` arms (`E4012`) heal deterministically in **< 0.1 ms** without requiring LLM token regeneration.
2. **Intentional Signature Safety Boundary (`T07`: `E2042` on Function Parameter)**:
   - The single task (`T07`) not auto-applied via `safe_auto_apply: true` is mutating an immutable function parameter (`pub fn bump(x: i64, d: i64)`). `avocet-diag` deliberately marks parameter signature edits as `safe_auto_apply: false` because adding `: mut` changes caller semantics. Adding an alternative `p2` local-copy patch (`let mut x = x`) in Phase 4 will allow safe local auto-healing without breaking public APIs.
3. **Zero-Leak JIT Verification + Guardrail Safety**:
   - Every executable task passed native Cranelift JIT `avocet_run_tests` after healing, and all `W9001` contract-weakening attempts were blocked and restored cleanly in 1 loop.
