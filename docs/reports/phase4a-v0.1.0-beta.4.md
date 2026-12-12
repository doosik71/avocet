# Avocet `v0.1.0-beta.4` Phase 4A release verification

- **Release**: `v0.1.0-beta.4` (Release 7, Phase 4A first half, Weeks 49–60)
- **Date**: 2026-12-10
- **Language spec**: `v0.4.13` ([English](../spec/avocet-spec.md), [Korean](../spec/avocet-spec.ko.md)). The original Week 60 verification used `v0.4.10`.
- **Verification host**: Windows 11 x86_64 MSVC, `rustc 1.99.1`, GCC 13.2.0 (MinGW-w64) for C fixtures, CPython 3.12.15 without NumPy or PyTorch. No LLVM tools (`clang`, `llc`, `mlir-opt`) were installed, so `--release` used the Cranelift fallback on this host.

Release 7 closes the remediation sprints R1–R5 and MEM-8 in the [milestone schedule](../milestone.md#보완-항목-배치표). Compiled programs now reclaim their heap values, updates follow mutable value semantics on every path, `task.scope` runs natively, `--release` links LLVM objects when the tools are present, and maps and closures are values. The release gate is `crates/avocet-cli/tests/beta4_release_qa_e2e.rs`, together with the remediation suites listed in section 1. The release workflow runs all of them in the Release profile.

---

## 1. Release 7 gate summary

| Release gate (`docs/milestone.md`) | What is checked | Result | Status |
| :--- | :--- | :--- | :---: |
| "check passes = runs": `tests/ui/pass` gets the same verdict from `check` and `test`; check-only files are listed | `remediation_r1_e2e`: each of the 194 fixtures is checked; fixtures that pass `check` must pass `test` | 180 fixtures pass both `check` and `test` (`bank_contract.avo` returns the expected `E3012`). 11 listed fixtures fail `check` with a pinned code: 7 with `E4017` (section 5) and 4 frontend fixtures with `E2041` or `E4001`. The 3 FFI fixtures that need system headers or Python run in the FFI suites | PASS (with list) |
| Memory: `tests/ui/pass` under `AVOCET_STRICT_ALLOC_AUDIT=1` with 0 reclaimed allocations (MEM-8) | The same suite in strict mode | 179 of the 180 runnable fixtures pass in strict mode. `structural_eq_conditions.avo` runs without it, because it tests the tree emitter on purpose | PASS (1 listed exception) |
| Memory: R2 probe peak ≤ 10 MiB | `remediation_r2_e2e` (29 tests, strict JIT, Debug and `--release` output); CI measures peak RSS on Linux | All 29 pass. On this host the 22 R2 probes built with `--release` peaked at 4.22–5.28 MiB (peak working set). The Linux 10 MiB check runs in CI | PASS |
| Memory: ASAN, LSAN and TSAN report 0 errors on compiled `.avo` binaries | CI `asan-audit` and `tsan-audit` jobs (Linux nightly) | Not runnable on Windows. Weeks 54 and 56 recorded 0 reports in WSL Ubuntu for the workspace probe and the spawn stress probe | CI |
| MVS regression suite matches on JIT, Debug AOT and `--release` | `mvs_value_semantics_e2e` | 3/3 pass, including the WebAssembly copy-on-write check | PASS |
| `task-scope.avo` runs; `defer` cleanup on cancellation is tested end to end | `remediation_r4_e2e`, `beta4_release_qa_e2e` | 3/3 pass; `docs/examples/recipes/task-scope.avo` prints `42` under strict `run`, Debug and `--release` | PASS |
| `--release` goes through MLIR→LLVM (Cranelift with a warning without tools); Debug and Release outputs match | `release_build_e2e` | 4/4 pass. This host exercised the warning and fallback path. The Linux `mlir-opt-verify` CI job requires the LLVM path | PASS (LLVM path in CI) |

Week 59 adds `week59_values_e2e` (4/4 with `AVOCET_TEST_REQUIRE_CALLBACK=1` and `AVOCET_TEST_REQUIRE_PYTHON=1`): map and closure ownership, mutable-capture rejection, a C callback re-entering Avocet, and a CPython finalizer running before process exit.

## 2. Week-by-week deliverables (Weeks 49–60)

- **Week 49**: `std.core`, `std.collections` and `std.arena`, with typed built-in method tables and format specifications.
- **Week 50**: `std.fs`, `std.path` and `std.time`.
- **Weeks 50–52**: remediation R1–R3. Correctness fixes and corrected documents, reference counting on the general code path (MEM-1–6), copy-on-write value semantics (MEM-7), generic enums, sized-integer traps, `let` patterns, sibling modules, cross-module records and per-test isolation.
- **Weeks 53–54**: MEM-8. Nested updates, lists of lists and enum payloads are emitted natively; the strict audit covers the UI suite; owned arguments and receivers move across modules; ASAN covers the workspace probe; repeated CoW checks in loops are removed.
- **Weeks 55–56**: R4. A task scheduler with native async poll frames; `task.scope`, `spawn` and `timeout` with cancellation and LIFO `defer`; async file I/O; a TSAN spawn stress probe.
- **Weeks 57–58**: R5. LLVM Release objects with Cranelift fallback; bounds-check elimination across `while` paths; the [Week 58 performance report](week58-performance.md).
- **Week 59**: maps, function values and closures; C callbacks; `py.Object` released by Perceus.
- **Week 60**: integrated regression, the `beta4_release_qa_e2e.rs` gate (2 tests), version `0.1.0-beta.4`, spec `0.4.10`, and this report.

## 3. Remediation status

| Area | Resolved by `v0.1.0-beta.4` | Open, with scheduled week |
| :--- | :--- | :--- |
| Memory | MEM-1–8 | — |
| Language | LANG-1–16 | — |
| Tools | TOOL-1, TOOL-3, TOOL-5 | TOOL-2, TOOL-4 (Week 69) |
| Concurrency | CONC-1–4 | — |
| Release pipeline | REL-1, REL-3, REL-4, REL-5, REL-2 measurement | [REL-2 target](../milestone.md#보완-항목-배치표) |
| WebAssembly | WASM-2 | WASM-1, WASM-5 (Week 61); WASM-3, WASM-4 (Week 62) |
| GPU | GPU-1 | GPU-2–5 (Week 66) |
| FFI | FFI-2, FFI-4 | FFI-1 (Week 65), FFI-3 (Week 70) |
| Tests and CI | CI-6 | CI-3 (Week 68); CI-1, CI-2, CI-4, CI-5, CI-7 (Week 70) |
| Standard library sources | — | STD-1 (Week 69) |
| Documents | DOC-1–9 | — |

## 4. Regression results

| Suite | Profile | Result |
| :--- | :--- | :--- |
| `cargo fmt --all -- --check` | | clean |
| `cargo clippy --workspace --all-targets --all-features -- -D warnings` | Debug | clean |
| `cargo test --workspace` (with `AVOCET_TEST_REQUIRE_CALLBACK=1`, `AVOCET_TEST_REQUIRE_PYTHON=1`) | Debug | 97 test binaries, 336 tests, 0 failed |
| `beta4_release_qa_e2e`, `remediation_r1_e2e`, `remediation_r2_e2e`, `remediation_r3_e2e`, `remediation_r3_modules_e2e`, `remediation_r4_e2e`, `mvs_value_semantics_e2e`, `release_build_e2e`, `week59_values_e2e` | Release | all pass (60 tests) |
| `beta1_release_qa_e2e`, `beta2_release_qa_e2e`, `beta3_release_qa_e2e`, `wasm_cli_e2e`, `cross_compile_4targets_e2e`, `fat_binary_e2e` | Release | 23/23 pass; the NumPy and PyTorch checks in `beta3_release_qa_e2e` skipped on this host |
| `fuzz_proptest`, `rt_perceus_profile_tests`, `ai_self_healing_bench_30` | Release | 8/8 pass |
| `tools/package-release.py x86_64-pc-windows-msvc --tag v0.1.0-beta.4 --smoke` | Release | Extracted-archive smoke checks pass (35.2 MB zip with SHA-256) |

## 5. Known limitations

- Seven UI fixtures type-check but report `E4017` instead of running natively:
  - async frames holding values that are not word-sized, or mutable parameters: `async_await_and_defer_user.avo`, `async_scope_dashboard.avo`, `ebnf_full_coverage.avo` (which also uses `await` in an unsupported position);
  - task, map or callable values with unsupported types or operations: `bidirectional_inference_and_unification.avo`, `collections_and_optional_coalesce.avo`, `for_and_defer_control_flow.avo`;
  - non-local mutable arguments: `mvs_disjoint_field_and_index.avo`.
- `structural_eq_conditions.avo` keeps a `u64` body on the tree emitter, so it runs without the strict audit.
- Map iteration is not generated natively. Map values and closure environments hold word-sized scalars, strings, scalar and string lists, maps, callables and Python handles.
- C accepts callbacks of the shape `int64_t (*)(void *, int64_t)` only. C must call them synchronously on the calling thread and must not retain them.
- The Python FFI passes positional arguments only and cannot call methods on a `py.Object`.
- LLVM Release covers supported single-module host programs; other programs fall back to Cranelift with a warning. Three CPU benchmarks miss 90% of C `-O3` (`sort_bench` 40.8%, `tree_update` 76.2%, `parser_scan` 28.4%), as measured in Week 58.
- WebAssembly supports scalar function exports of core modules. WASI imports, the heap runtime and Component Model exports follow in Weeks 61–62.
- Items still to be verified outside this host: the LLVM Release path, ASAN/LSAN/TSAN and the Linux 10 MiB peak memory check (CI jobs), and the NumPy/PyTorch checks (release workflow). Until 2026-12-10 the CI jobs other than Build, Lint & Test never ran, because the runners lacked sccache. Earlier CI results in this report describe what those jobs check, not runs that passed.
- The ASAN job excludes the Cranelift `aot_build_tests` and `ui_jit_tests` (CI-7, Week 70). AOT tests link a runtime built with the sanitizer through plain rustc. Under ASAN's memory layout, cranelift-jit 0.116 overflows X86PCRel4 relocations. In WSL Ubuntu, the other Cranelift tests, `avocet-rt` and `avocet-mir` report 0 ASAN/LSAN errors. Leaks that CPython itself (`libpython`) holds are suppressed.

## 6. Reproducing the release

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --locked
AVOCET_TEST_REQUIRE_CALLBACK=1 AVOCET_TEST_REQUIRE_PYTHON=1 \
  cargo test -p avocet-cli --release --test beta4_release_qa_e2e --test remediation_r1_e2e \
    --test remediation_r2_e2e --test remediation_r3_e2e --test remediation_r3_modules_e2e \
    --test remediation_r4_e2e --test mvs_value_semantics_e2e --test release_build_e2e \
    --test week59_values_e2e
python tools/package-release.py x86_64-pc-windows-msvc --tag v0.1.0-beta.4 --smoke
```

Set `AVOCET_PYTHON` to a CPython interpreter for the Week 59 finalizer test, and install NumPy and PyTorch for the Phase 3 Python checks. Put `clang` or `llc` on `PATH` to exercise the LLVM Release path instead of the fallback.
