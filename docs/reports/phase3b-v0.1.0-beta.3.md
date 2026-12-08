# Avocet `v0.1.0-beta.3` Phase 3B release verification

- **Release**: `v0.1.0-beta.3` (Release 6, Phase 3B, Weeks 41–48)
- **Date**: 2026-12-08
- **Language spec**: `v0.4.7` (`docs/spec/avocet-spec.md`, `docs/spec/avocet-spec.ko.md`)
- **Verification host**: Windows 11 x86_64 MSVC, `rustc 1.94.1`, NVIDIA GeForce RTX 3080 Ti (driver 610.88, CUDA and Vulkan), CPython 3.12.10 with NumPy 2.5.5 and PyTorch 2.15.0+cpu, SQLite 3.53.4 (`winsqlite3`)

Phase 3B adds C and Python FFI, GPU kernel outlining, native Fat Binaries, HAL dispatch and DLPack exchange. The release gate is `crates/avocet-cli/tests/beta3_release_qa_e2e.rs`. It drives the shipped `avocet` binary and its stdio MCP server the way a user or an AI agent does, so it complements the per-crate suites that test each feature in isolation.

---

## 1. Release 6 gate summary

| Release gate (`docs/milestone.md`) | What is checked | Result on the verification host | Status |
| :--- | :--- | :--- | :---: |
| Wrapper-free `sqlite3.h` | `docs/examples/ffi/sqlite_query.avo` under `avocet test`, `avocet run` and `avocet run --release`; MCP `avocet_query_symbol("c:sqlite3.h:sqlite3_open")` | 2/2 tests pass; Debug and Release output identical (`total score = 100`, `best player = grace`); the query returns the prototype and its paired `sqlite3_close` | PASS |
| NumPy zero copy | `docs/examples/ffi/numpy_normalize.avo` in the same three modes | 2/2 tests pass, including the `np.shares_memory` aliasing check; `z[0] = -1.5`, `z[7] = 2` in both builds | PASS |
| PyTorch DLPack | `docs/examples/ffi/torch_dlpack.avo` with `AVOCET_BACKEND=cpu` in the same three modes | GELU round trip passes in all three modes | PASS |
| One Fat Binary, automatic dispatch | `fat_binary_e2e` with `AVOCET_TEST_GPU=cuda,vulkan`: PTX, SPIR-V and MSL sections in PE, ELF and Mach-O; no static GPU driver imports; `--strict-gpu` on each device | CUDA and Vulkan both dispatch on the device with output identical to the CPU run | PASS |
| CPU fallback without interruption | The same executable with `AVOCET_BACKEND` unset, `cpu`, `vulkan` and an unavailable driver; `--strict-gpu` on CPU | Every run prints the expected result; strict mode exits with code `102` | PASS |
| HAL observability | `AVOCET_HAL_TRACE=1` output fed to MCP `avocet_profile_hal` over stdio | CPU run: 1 event, fallback `no_selected_gpu`, no diagnostics. CUDA and Vulkan runs: readback followed by re-upload reported as `W5011` with a review-only patch | PASS |
| FFI and GPU kernel diagnostics with patches | `avocet check --error-format=ai-json` on `tests/ui/fail_ffi/` and `tests/ui/fail_gpu/` | 20/20 diagnostics carry a patch (see section 2) | PASS |
| Self-healing loop | MCP `avocet_check` then `avocet_apply_patch` until no safe patch is left | 9/9 safe patches apply, and each removes its diagnostic without adding a new one | PASS |

Metal was not available on the verification host. The Metal path is covered by the Mach-O section and MSL checks and by the forced-unavailable-driver fallback run.

## 2. Diagnostic and patch coverage

A diagnostic counts as covered when it has at least one patch with either machine-applicable edits (`safe_auto_apply: true`) or a hint an agent can act on. Hint-only patches mark changes that need a design decision, such as moving string formatting out of a kernel.

| Code | Fixture | Diagnostics | With a patch | Safe edits applied by the loop | Left for review |
| :--- | :--- | :---: | :---: | :---: | :---: |
| `E6022` unchecked C null | `err_ffi_null_unchecked.avo` | 4 | 4 | 3 | 1 |
| `E6010` foreign view escape | `err_ffi_view_escape.avo` | 5 | 5 | 3 | 2 |
| `W6030` missing `defer` release | `warn_ffi_missing_defer.avo` | 3 | 3 | 1 | 2 |
| `E5010` dynamic RC in a kernel | `err_kernel_dynamic_rc.avo` | 8 | 8 | 2 | 6 |
| **Total** | | **20** | **20 (100%)** | **9** | **11** |

## 3. Week-by-week deliverables (Weeks 41–48)

- **Week 41**: RFC-0004 pinning rules 1–4, the `avocet-ffi` crate, and `E6010` / `E6022` / `W6030` with AI-JSON patches.
- **Week 42**: `use c` header import with no libclang, C ABI calls in the Cranelift JIT and AOT, and the `sqlite_query` example.
- **Week 43**: `use py` from `.pyi` stubs, the CPython C-API loaded at run time, and the PEP 3118 zero-copy buffer.
- **Week 44**: `std.par` kernel outlining to PTX, SPIR-V and MSL, and the `E5010` device-safe subset.
- **Week 45**: Fat Binary sections in PE, ELF and Mach-O, and HAL driver probing without link-time GPU dependencies.
- **Week 46**: `HalBuffer` residency states, cost-based routing, and CPU fallback with `--strict-gpu`.
- **Week 47**: DLPack exchange with PyTorch, `AVOCET_HAL_TRACE=1`, and MCP `avocet_profile_hal` with `W5011`.
- **Week 48**: The integrated release gate `beta3_release_qa_e2e.rs` (9 tests), real-device Fat Binary verification, release archives that include the AOT runtime, and a fix for a flaky Debug-build latency check in `mcp_symbol_and_slice_tests.rs` (see section 5).

## 4. Regression results

| Suite | Profile | Result |
| :--- | :--- | :--- |
| `cargo fmt --all -- --check` | | clean |
| `cargo clippy --workspace --all-targets --all-features -- -D warnings` | Debug | clean |
| `cargo test --workspace` | Debug | 78 test binaries, 226 tests, 0 failed |
| `beta3_release_qa_e2e` (with Python, SQLite) | Debug and Release | 9/9 pass |
| `fat_binary_e2e` (`AVOCET_TEST_GPU=cuda,vulkan`) | Debug and Release | 3/3 pass |
| `wasm_cli_e2e`, `cross_compile_4targets_e2e`, `beta2_release_qa_e2e` | Release | 7/7 pass; MCP incremental edit median 1.32 ms, LSP `didChange` median 1.43 ms (limit 10 ms) |
| `tools/package-release.py x86_64-pc-windows-msvc --smoke` | Release | Extracted-archive smoke checks pass (34.2 MB zip with SHA-256) |
| `tools/vscode-avocet/package-vsix.mjs` | | `avocet-lang` 0.1.0-beta.3, 8 entries |

## 5. Known limitations and notes

- The Python checks need an interpreter with NumPy (and PyTorch for DLPack). Without one they print `skipping:` and pass. The release workflow installs both, so the checks run there.
- The SQLite check uses `AVOCET_TEST_SQLITE_INCLUDE`, or the Windows SDK `winsqlite3.h`. The release workflow installs `libsqlite3-dev`.
- The DLPack check on this host used the CPU PyTorch build. CUDA tensor exchange is implemented but was not run in this verification.
- The Debug-build MCP slice latency check took one timing sample. Under parallel test load it measured 17.7 ms against a 10 ms limit, although it takes about 3.5 ms when run alone. It now takes the median of five incremental edits.
- The Cranelift JIT limitation on pinned list fast paths listed in the `CHANGELOG.md` still applies.

## 6. Reproducing the release

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --locked
cargo test -p avocet-cli --release --test fat_binary_e2e --test wasm_cli_e2e --test beta2_release_qa_e2e --test beta3_release_qa_e2e
python tools/package-release.py x86_64-pc-windows-msvc --tag v0.1.0-beta.3 --smoke
node tools/vscode-avocet/package-vsix.mjs dist/avocet-lang-v0.1.0-beta.3.vsix
```

Set `AVOCET_PYTHON` to an interpreter with NumPy and PyTorch so the Python checks run instead of skipping. Set `AVOCET_TEST_GPU=cuda,vulkan` on a compatible host to require both backends in the Fat Binary test. Read the [DLPack example](../examples/ffi/torch_dlpack.avo) for the Python setup.
