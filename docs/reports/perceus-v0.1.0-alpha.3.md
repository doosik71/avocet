# Avocet `v0.1.0-alpha.3` Perceus Performance Profiling & Memory Audit Report

- **Release**: `v0.1.0-alpha.3` (Phase 2A — Weeks 13–22)
- **Date**: 2026-12-07
- **Runtime**: `runtime/avocet-rt` (RFC-0001 §4.1 64-bit `ObjHeader`: 60b biased `ref_count`, 2b `kind`, 2b `flags`)
- **Compiler Pipeline**: `avocet-hir` → `avocet-mir` (CFG, MVS, Borrowing Inference, Exact Liveness, FBIP Reuse & RC Elision, Escape Analysis) → `avocet-codegen-cranelift` (Monomorphization + Native JIT)
- **Measurement Command**: `cargo test -p avocet-rt --test rt_perceus_profile_tests --release --offline -- --nocapture`

---

## 1. Executive Summary

| Benchmark / Metric | Result | Target (`docs/milestone.md`) | Status |
| :--- | :--- | :--- | :---: |
| **Perceus FBIP (`drop_reuse` + `alloc_at`, 100k updates)** | **1,210 µs** (1 `malloc`, 1 `free`, 100,000 reuse hits) vs **8,523 µs** naive (100,001 `malloc`/`free`) — **7.04× faster** | `rc == 1` 시 `malloc`/`free` 0회 | PASS |
| **Thread-Local RC (`kind=00`) vs SharedAtomic (`kind=01`, 200k pairs)** | **1,633 µs** (~8.17 ns/pair) vs **3,177 µs** (~15.89 ns/pair) — **1.95× faster** | Non-atomic fast path zero `LOCK` | PASS |
| **Read-Only Borrowing Inference (`avocet-mir`)** | **0 `dup` / 0 `drop`** generated for read-only parameters & call chains | 읽기 전용 함수 RC 명령 0건 | PASS |
| **Escape Analysis Stack Promotion (`avocet-mir`)** | **0 `dup` / 0 `drop`** & **0 heap allocs** for non-escaping local structs & small lists (`<= 16` elems) | 스택 승격 시 RC 0건 | PASS |
| **Deferred Drop (1,000,000-node linked list)** | **37.86 ms** (~37.9 ns/node), **O(1)** call-stack depth, **0** stack overflows | 깊이 100만 리스트 SO 0건 | PASS |
| **Incremental Frame-Budget Drain (10k nodes, 256/slice)** | **40 slices**, peak slice **137 µs** (0.14 ms) | 프레임 스파이크 없음 | PASS |
| **Memory Leak & UAF Audit (`AuditScope` + `JitAllocScope` + CI ASAN/LSAN)** | **0 leaks**, **0 double-frees**, **0 layout mismatches** across 204 UI tests & 4k concurrent race iterations | 메모리 누수 0건 | PASS |
| **UI Regression Suite** | **204 `.avo` UI files** (incl. 84 `alpha3_*` E2E native JIT tests) + **66 AI-JSON v1.0 snapshots** | UI 테스트 200+건 통과 | PASS |

---

## 2. Runtime Micro-Benchmarks (`avocet-rt`, `--release`)

### 2.1 Perceus FBIP In-Place Reuse vs Naive CoW (100,000 `Node` Updates)
- **Workload**: Updating a uniquely owned 16-byte `Node { val: i64, next: *mut u8 }` 100,000 times (`increment_head` pattern).
- **Perceus FBIP (`drop_reuse` + `alloc_at`)**:
  - Wall time: **1,210 µs** (~12.1 ns/update)
  - Heap allocations: **1** (initial node only; **0** during all 100,000 updates)
  - Heap frees: **1** (final teardown only)
  - `reuse_hits`: **100,000** (`cow_allocs`: **0**)
- **Baseline Naive Heap Alloc/Free**:
  - Wall time: **8,523 µs** (~85.2 ns/update)
  - Heap allocations: **100,001** | Heap frees: **100,001**
- **Takeaway**: Eliminates **99.999%** of heap allocator traffic and achieves a **7.04× throughput gain** while preserving MVS value semantics.

### 2.2 Thread-Local Non-Atomic RC (`kind=00`) vs Promoted Atomic RC (`kind=01`)
- **Workload**: 200,000 consecutive `dup` + `drop` cycles on a live heap object.
- **`ThreadLocal` (`kind=00`)**: **1,633 µs** (~8.17 ns per `dup`+`drop` pair)
- **`SharedAtomic` (`kind=01`)**: **3,177 µs** (~15.89 ns per `dup`+`drop` pair)
- **Takeaway**: Defaulting heap objects to non-atomic `kind=00` cuts RC overhead nearly in half (**1.95×**) until an object crosses a thread spawn boundary.

### 2.3 Deferred Drop Scalability & Frame-Budget Latency
- **Deep Chain Reclamation (`1,000,000` nodes)**:
  - Total reclamation time: **37.86 ms** (~37.9 ns/node)
  - Stack frames consumed: **O(1)** (iterative worklist drain; zero recursion)
  - Memory leaked: **0 bytes**
- **Incremental Budget Draining (`10,000` nodes, `256` nodes/slice)**:
  - Total slices: **40**
  - Peak per-slice latency: **137 µs** (< 1% of a 16.6 ms 60 FPS frame)

---

## 3. Static MIR Optimization Verification (`avocet-mir`)

1. **Borrowing Inference & Exact Liveness (`crates/avocet-mir/tests/perceus_liveness_tests.rs`)**:
   - Read-only parameters infer `ParamOwnership::Borrowed`; read-only call chains emit **0** `dup`/`drop` instructions.
   - Owned values are dropped immediately at their exact last use and at dead-branch entry blocks.
2. **FBIP Reuse Analysis & RC Elision (`crates/avocet-mir/tests/perceus_fbip_tests.rs`)**:
   - Matches `drop(old)` + same-type `StructInit` into `drop_reuse(old)` + `switch_reuse` (`fbip.fast` / `fbip.cow`).
   - Preserved fields on `fbip.fast` elide redundant `dup` instructions.
   - Consecutive `dup(x); drop(x)` pairs are cancelled statically.
3. **Escape Analysis & Stack Promotion (`crates/avocet-mir/tests/escape_analysis_tests.rs`)**:
   - Non-escaping local structs (`StackStructInit`) and small lists (`StackListInit`, `<= 16` elements) are promoted off the heap with **0** RC operations.
4. **Native Cranelift JIT Integration (`crates/avocet-codegen-cranelift/tests/ui_jit_tests.rs`)**:
   - `tests/ui/pass/jit_node_fbip_native.avo` natively compiles `increment_head` via `compile_fbip_cfg_fn` and records real `avocet_rt::alloc_stats().reuse_hits >= 2`.
   - All **84** `alpha3_*.avo` end-to-end native JIT files execute in **~0.42 s** total (debug profile) with **0** leaked bytes.

---

## 4. Memory Safety Audit Findings & Mitigations (Week 22)

During the Week 22 leak/UAF audit, three issues were identified and resolved:

1. **`SharedAtomic` TOCTOU Leak Race in `avocet_drop_reuse` (`runtime/avocet-rt/src/alloc.rs`)**:
   - *Finding*: When two threads raced `drop` and `drop_reuse` on a `SharedAtomic` object with `rc == 1`, a sibling drop occurring between `is_reusable()` and `ref_count() > 0` could skip freeing the last reference and leak the allocation.
   - *Fix*: Unconditionally decrement via `hdr.drop_ref()` on the non-static, unpinned slow path; if `DropAction::Free` is observed (this thread became the sole owner), return `payload_ptr` as a live reuse token. Verified across **4,000** concurrent race iterations in `audit_shared_atomic_drop_reuse_race_never_leaks_or_double_frees` (exactly 4,000 reclamations, 0 leaks, 0 double-frees).
2. **Missing Tagged Union Box Deallocator (`runtime/avocet-rt/src/collections.rs`)**:
   - *Finding*: `avocet_tagged_alloc` / `avocet_tagged_new1` lacked a matching `avocet_tagged_drop(ptr, arity)` entry point.
   - *Fix*: Added and exported `avocet_tagged_drop` and verified exact 0-leak teardown in `rt_collections_tests.rs`.
3. **JIT Test Teardown & Sanitizer Integration (`avocet-rt`, `avocet-codegen-cranelift`, `.github/workflows/ci.yml`)**:
   - *Finding*: Heap objects allocated inside non-FBIP JIT test functions or abandoned on early contract traps (`E3012`/`E3013`/`E3099`) survived test exit.
   - *Fix*: Implemented thread-local `AuditScope` (strict leak/double-free/layout-mismatch verifier) and `JitAllocScope` (reclaiming test guard with registered `AvocetList` buffer destructors), wired `JitAllocScope` into `avocet_codegen_cranelift::run_tests`, and added a Linux nightly `RUSTFLAGS="-Z sanitizer=address"` ASAN/LSAN audit job to `.github/workflows/ci.yml`.
