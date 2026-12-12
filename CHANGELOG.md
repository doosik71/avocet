# Changelog

All notable changes to **Avocet (`.avo`)** are documented in this file.
Avocet follows [Semantic Versioning 2.0.0](https://semver.org/) and the Release Train defined in [`docs/milestone.md`](docs/milestone.md).

## [Unreleased]

### Added

- **Script input (Week 73).** Preserve first-line shebangs and read UTF-8 from native or WASI standard input with `std.io.read_line()`.
- **Public example and demo target checks (Week 72).** Build and run documented examples and verify the loopback HTTP, NumPy and Vulkan demos against fixed results. Require LLVM Release and Wasmtime WIT execution for the portable computations.
- **`avocet spec` (Week 71).** Print the bundled compact specification offline. The output is identical to the MCP resource.
- **`std.par` and `std.tensor` (Week 66).** Add multidimensional CPU/CUDA tensors with broadcasting, vector and batched matrix multiplication, and CPU/CUDA DLPack interoperability. GPU kernels now support scalar comparisons, selection, numeric conversions, CUDA sum reductions, and resident-buffer reuse across consecutive dispatches. See [`std.tensor`](stdlib/std/tensor.md) and the [Week 66 milestone](docs/milestone.md).

### Fixed

- Preserve existing MCP server entries in the VS Code and Cursor setup command. Leave malformed configuration files intact.
- Point native map-iteration errors at the loop and include review guidance for unsupported map iteration, mutable async parameters, and `u64` heap bodies under strict allocation auditing.

## [0.1.0-beta.4] - 2026-12-10

Release 7 (Weeks 49–60) closes the remediation sprints R1–R5 and MEM-8: compiled programs reclaim their heap values, updates follow mutable value semantics on every path, `task.scope` runs natively, `--release` links LLVM objects, and maps and closures are values. Gate results are in [`docs/reports/phase4a-v0.1.0-beta.4.md`](docs/reports/phase4a-v0.1.0-beta.4.md).

### Fixed

- **`Result.map`, `Result.map_err` and `T?.map` run.** They type-checked but failed in code generation (`unresolved method 'Result<i32, E>.map'`). They now expand to a `match` that applies a closure literal, a function name or a callable value to the payload.
- **String literals inside an interpolation.** `"{xs.join(",")}"` and `"{f("hi")}"` lex as one string, and `\"` inside `{...}` gets an `E1030` that points at the escaped quote instead of reporting an unclosed `{`.
- `p.len` on a `std.arena.Pool` runs like `xs.len`; `check` accepted it, but code generation reported an unknown field.
- `check` no longer reports `E4017` for a body that passes a `std.par.map`/`zip_map`/`reduce` kernel lambda and then uses the result (`p.fold(...)`), which `run` and `build` already compiled.
- Methods on a local named `value`, `task` or `py` (`"{value:>8}"`, `value.find(...)`) no longer fail with `unsupported native CFG callee 'value.__fmt'`.
- **More bodies are emitted natively with reference counting (MEM-8-1).** Before this change, the following forms sent a function to the tree translator, which never released its heap values:
  - field updates through a path (`o.inner.x = 5`, `xs[0].x = 7`, `o.inner.items[0] = 9`, `u.1[0] = 99`), which now copy each shared object on the path first;
  - string literals stored into a field or element (`a.name = "z"`, `rows[0][0] = "z"`);
  - `push` onto a list inside a record or list element (`o[0].items.push(1)`);
  - lists of lists (`[[i64]]`, `[[str]]`), released through the new `avocet_list_drop_lists`;
  - tuples that hold a list (`(i64, [i64])`);
  - enums with record or list payloads (`Shape.Circle(In)`, `Holder.Many([i64])`), as well as `Result` with such payloads;
  - walking an optional chain with `while`/`match` (`cur = m.next`);
  - FBIP reuse of a record with an optional self field (`Node { val, next: Some(a) }`), which releases the displaced `next`;
  - a method called on a pattern binding whose name another `match` arm also binds (`v.items.len()`).

  [`mvs_value_independence.avo`](tests/ui/pass/mvs_value_independence.avo) now passes `AVOCET_STRICT_ALLOC_AUDIT=1`, and so does [`remediation_r3_lang.avo`](tests/ui/pass/remediation_r3_lang.avo).
- **A pattern binding stays alive after its box is released.** The `dup`/`drop` pair elision removed the reference a binding such as `xs` in `Holder.Many(xs) => xs.len()` took to its payload. It did so even though `drop(h)` could free the box, and with it the payload, before `xs.len()` ran. A pair is now kept when the value the binding was loaded from (a variant payload, a field or an element) is dropped or overwritten in between.
- **Records, enums, constants and methods of another module compile** (`geo.Acc.hits` was `unknown field` in code generation). An imported enum variant no longer resolves to a local enum with the same index, and a dotted module path (`geometry.temp`) is no longer split at its first dot.
- **A test that does not compile fails alone.** An error inside a `test` block, or a construct code generation does not support there, fails that test with its diagnostic; the other tests still run. An error outside every test still stops the run.
- `Avocet.lock` records a path dependency outside the workspace root relative to it (`path:../shared`) instead of as an absolute path.
- MCP `avocet_query_symbol` accepts `c::header.h::symbol` and `py::module::symbol`.
- **Sized integer overflow traps (`E3021`, `integer_overflow`).** `+ - * /`, negation and compound assignment on `i8`–`i32`/`u8`–`u32`, and conversions to them (`u8(n)`), raise `E3021` when the result does not fit the type, instead of keeping a 64-bit result (`let b: u8 = 250 + x` could hold 260). JIT, AOT and `--release` executables (exit code 101) report the operation.
- **Generic enums** work: `Maybe.Just(5)` is `Maybe<i64>`, a unit variant takes its type arguments from the expected type, and patterns substitute the payload types, also for an enum from another module. Native code matches and constructs generic enum instances.
- Tuple element assignment (`t.0 = v`, `t.1 += 1`) compiles on every path with copy-on-write, instead of failing in the JIT with an internal error.
- `E4012` lists missing cases down to nested patterns (`Some(Ev.Key(_))` instead of `Some(_)`), and a `match` whose nested patterns cover every case is no longer reported.
- **Mutable value semantics under in-place updates.** Assignment shares one object, but field and element assignments, `push` and pool updates wrote into the shared object. So `let b = a; a.x = 2` changed `b.x`, and `a.next = Some(a)` built a pointer cycle that reference counting could never reclaim. An update now copies each shared record, tuple, list or pool on its path first (copy-on-write: MIR `make_unique`, and the runtime `avocet_cow_record`/`avocet_cow_list`/`avocet_cow_pool`). A unique value is still updated in place. The fix covers every execution path: JIT, AOT, `--release` and WebAssembly. Supporting changes:
  - The `dup`/`drop` pair elision no longer cancels a pair across `push` on an alias.
  - Escape analysis keeps updated-and-shared values, and records that take heap fields, on the heap. No existing stack promotion is lost.
  - Native code assigns heap fields of a record and releases the displaced value.
  - WebAssembly's non-atomic `rc_inc`/`rc_dec` now count real objects: they compared the pointer with `i32.le_u` instead of `i32.ge_u`.
- Native `for` binds destructured patterns and iterates Unicode string characters. Native division and remainder report `E3020` for a zero divisor, and struct construction and direct field assignment report `E3014` on invariant failure.
- Native `check` reports `E4017` for unsupported executable constructs and `E4018` for `await` outside async code. Core WebAssembly builds fail on unsupported operations.
- `fmt` preserves comments. CPU scale-add and affine maps round each operation separately, consistent with their GPU counterparts.
- A string escape other than `\n \r \t \0 \" \' \\ \{ \}` is `E1005` (`lexical_error`) instead of being kept as literal text, and `\u{...}` is no longer read as interpolation.
- `-9223372036854775808` builds: a `-` directly before an integer literal is part of the literal. An integer literal outside its type's range is `E4001` in `check` instead of a code generation failure; `u64` literals up to `u64::MAX` compile.
- `use helper` in a single-file build is `E4002` at the `use`, explaining that a module is a package, instead of an undefined symbol (and `E4017`) at each use of the alias.

### Added

- **Maps, function values and closures (Week 59, LANG-9 stage 2)**:
  - Native code for map literals `{K: V}` with `i64`, `bool` and `str` keys, `m[key]` (traps on a missing key), `m.len`, and copy-on-write entry assignment.
  - Functions and closures can be stored, passed and returned. A closure captures a snapshot of each immutable binding when it is created. An escaping closure cannot capture a `mut` binding (`E4017`), so ownership stays acyclic.
  - C callbacks (FFI-2): a C parameter `int64_t (*)(void *, int64_t)` with a `void *` context accepts a `fn(i64) -> i64` value. Captured strings and lists stay pinned during the synchronous call.
  - `py.Object` and `PyError` handles are released by Perceus (FFI-4). The last release calls `Py_DecRef` with the GIL held, instead of keeping the object until the process exits.
  - The map and function-value examples moved from `docs/examples/check-only/` to runnable recipes.
- **Structured concurrency runs natively (Weeks 55–56, CONC-1–4)**:
  - A bounded worker pool schedules tasks through the C ABI `avocet_task_spawn`/`avocet_task_await`/`avocet_task_join`. Scalar `async fn` bodies compile to resumable poll frames in the JIT and AOT.
  - `task.scope`, `spawn` and `timeout` run their inline closures. Cancellation runs `defer` blocks in LIFO order. Worker results and traps cross the join boundary.
  - `std.fs.read_text_async` and `std.fs.write_text_async` run blocking file I/O on the task pool.
  - A compiled `.avo` spawn stress program that shares atomic-RC values runs under ThreadSanitizer in CI.
  - `docs/examples/recipes/task-scope.avo` runs and prints `42`.
- **`--release` links LLVM objects (Week 57, REL-1)**: supported host programs compile through LLVM IR with `clang -O3` or `llc -O3`, lowering `print`, list operations and copy-on-write to runtime calls. When the tools are missing or the program is outside the supported subset, the build warns and falls back to Cranelift. MLIR is emitted as text and verified by the built-in verifier and an external `mlir-opt`. The unused `mlir-sys` bridge was removed (REL-3, DOC-9).
- **Strict allocation audit across the UI suite (Week 54, MEM-8)**: `AVOCET_STRICT_ALLOC_AUDIT=1` `check` reports `W4019` for heap-using bodies left on the tree emitter, and `E4017` where such a body has a `u64` binding. The CLI regression suite runs every runnable `tests/ui/pass` fixture in strict mode. Fixtures that are intentionally check-only are listed explicitly.
- **Sibling modules in a single-file build**: `use geo.shapes as sh` names `geo/shapes.avo` under the directory of the file being built, for `check`, `test`, `build`, `run` and MCP `avocet_run_tests`. A `use` that names no file is `E4002`, naming the path it looked for.
- **`let` patterns**: `let (a, (b, _)) = pair` destructures tuples, nested and with `mut`. A pattern that may not match (`Some(v)`, a variant, a literal) is `E4012`.
- **Explicit type arguments on struct literals**: `Box<str> { value: "a" }`. A wrong number of type arguments is `E4003`. `grammar-ebnf.md` now defines `StructLit` and tuple patterns.
- **String escapes `\xHH` (ASCII) and `\u{...}`** in string literals; `fmt` prints other control characters as `\u{...}`.
- **`std.env`, `std.io`, `std.process`**: `env.args()` (UTF-8, from the UTF-16 command line on Windows), `env.var(name)`, `io.eprint`/`io.eprintln` to standard error, and `process.exit(code)`, which a body may end with instead of `return`. `avocet run FILE -- ARGS` passes the arguments on.
- **`std.fs.write_new` and `std.fs.rename_new`**: create or move a file without replacing an existing target (`AlreadyExists: `).
- **`std.core`, `std.collections`, `std.arena` (Week 49: `avocet-hir`, `avocet-diag`, `avocet-codegen-cranelift`, `runtime/avocet-rt`, `stdlib`)**:
  - Typed built-in method tables in HIR (`crates/avocet-hir/src/lower/core_methods.rs`):
    - `str`: `find`, `trim`/`trim_start`/`trim_end`, `to_upper`/`to_lower`, `replace`, `repeat`, `split`, `lines`, `chars`, `slice`, `compare`, `parse_int`/`parse_float`, `pad_left`/`pad_right`, and `<`/`<=`/`>`/`>=` on strings.
    - Numbers: `to_str`, `abs`, `min`, `max`, `clamp`, and `to_fixed` on floats.
    - `[T]`: `get`, `first`, `last`, `contains`, `index_of`, `slice`, `concat`, `reversed`, `sorted`, a stable `sort_by`, `sum`, `min`/`max`, `join`, `map`, `filter`, `any`, `all`, `count`, `find`, and `fold`.
  - Higher-order methods are expanded into loops in HIR, with the closure body inlined, so they need no closure values at run time and work on every backend. `sort_by` is a bottom-up merge sort.
  - The remaining methods call one runtime table, `avocet_rt::CORE_FNS`, which the JIT registers, the AOT objects import, and `force_link` keeps.
  - Format specs in interpolation, `{x:[[fill]align][+][0][width][.precision][x|X|b|o|e]}`, are checked per type in HIR and run by `avocet_fmt_*`.
  - New diagnostics:
    - `E4015` (`closure_control_flow`): `return` or `?` inside an inlined closure.
    - `E4016` (`invalid_format_spec`).
    - Unknown built-in methods give `E4008`, with a `safe_auto_apply` rename patch for common foreign names (`length` → `len`, `to_uppercase` → `to_upper`) and a hint listing near matches otherwise.
  - `std.arena.Pool<T>`/`Id<T>` now compile on the Cranelift JIT and AOT:
    - `Pool.new`, `Pool.with_capacity`, `insert`, `get`, `set`, `remove`, `contains`, `len`, `is_empty`, `clear`, and `id.index`/`id.generation` call the native generational arena.
    - `Id<T>` is a packed 64-bit value whose generations start at 1, so `Id<T>?` is niche-encoded with no box.
    - `stdlib/std/arena.avo` gains the same API, with free-list slot reuse, as reference semantics.
  - Generic inference: unbound generic parameters no longer leak into argument hints, so `my_map(xs, |x| x * k)` infers `U`.
  - Tests and examples:
    - `tests/ui/pass/std_core_collections.avo` (7 tests) and `tests/ui/pass/std_arena_graph.avo` (cyclic graph BFS, tree with parent links, doubly-linked list, generation reuse) run on the JIT.
    - `tests/ui/fail_hir/err_std_core_methods.avo` covers the new diagnostics as a snapshot.
    - `crates/avocet-cli/tests/std_core_arena_e2e.rs` checks Debug and `--release` binary output.
    - New recipes `docs/examples/recipes/09-text-report.avo` and `10-arena-cycle.avo`; the latter replaces the check-only arena example.
  - Cache-locality benchmark ([`tests/benchmarks/arena_locality_report.md`](tests/benchmarks/arena_locality_report.md)), measured on 2M nodes against `Box`-linked nodes:
    - Walking arena handles in insertion order is 2.6× faster, and a slot sweep is 4.0× faster.
    - Randomly ordered links cost the same either way.
    - The `arena_graph.avo` grid BFS benchmark runs natively.
  - Spec bumped to `0.4.8` with a core library section (EN/KO).
- **`std.fs`, `std.path`, `std.time` (Week 50: `avocet-hir`, `avocet-mir`, `avocet-codegen-cranelift`, `avocet-codegen-mlir`, `runtime/avocet-rt`)**:
  - HIR types the three modules (`crates/avocet-hir/src/lower/std_sys.rs`). Calls are written `std.fs.read_text(p)` or, after `use std.fs`, `fs.read_text(p)`. An unknown function gives `E4002` with the closest name as a hint, and an unknown `Duration`/`Instant` method gives `E4008`.
  - `std.fs` (synchronous): `read_text`, `read_lines`, `write_text`, `append_text`, `exists`, `is_file`, `is_dir`, `create_dir` (with parents), `list_dir` (sorted), `file_size`, `modified_ms`, `copy`, `rename`, `remove_file`, `remove_dir`, `remove_dir_all`, `temp_dir`, `current_dir`.
    - Fallible calls return `Result<T, str>`.
    - The error text starts with a platform-independent kind (`NotFound`, `PermissionDenied`, `AlreadyExists`, `DirectoryNotEmpty`, ...) followed by `:`, then the path and the OS message.
  - `std.path` is lexical and uses `/` on every OS; Windows also accepts `\` and `C:/` roots. Functions: `join`, `parent`, `file_name`, `stem`, `extension`, `with_extension`, `is_absolute`, `normalize`, `components`, `to_native`, `separator`.
  - `std.time`:
    - `Duration` (signed nanoseconds) and `Instant` (monotonic nanoseconds) are RC-free 64-bit scalars.
    - Functions: `now`, `unix_ms`, `sleep`, and the constructors `sec`/`ms`/`us`/`ns`/`secs_f64`.
    - `Duration` supports `+`, `-`, `==` and ordering, plus `as_*`, `mul`, `div` and `abs`; `"{d}"` renders as `1.5s`. `Instant` supports `elapsed`, `since` and `plus`.
    - Conversions are inline integer instructions; only the clock, `sleep` and formatting call the runtime.
  - The runtime is `avocet_rt::sys`, registered in `CORE_FNS` and therefore available to the JIT and AOT alike.
  - Tests and examples:
    - `tests/ui/pass/std_fs_path_time.avo` (5 tests).
    - `tests/ui/fail_hir/err_std_fs_time.avo` (snapshot).
    - `crates/avocet-cli/tests/std_fs_time_e2e.rs`, which checks that Debug and `--release` produce the same output and that WASI builds are rejected. CI runs all of these on Linux, macOS and Windows.
    - Recipe `docs/examples/recipes/11-file-report.avo`.
  - Spec bumped to `0.4.9` (EN/KO); the MCP symbol index lists the new API.

### Fixed
- `==`/`!=` on boxed optionals (`T?` other than `ffi.Ptr`/`Id`) compared box addresses, so `Some(7) == Some(7)` was false. It now compares payloads: strings by content, floats numerically.
- Functions with Perceus reuse sites took the native FBIP CFG path even when it could not translate them (list literals, calls, comparisons), and the build failed with `unsupported FBIP CFG rvalue`. They now fall back to the general translator.
- `==`/`!=` on `Result` and list values compared addresses: `fs.write_text(p, t) == Ok(())` and `xs == [1, 2]` were always false. Equality is now structural for optionals, results and lists (recursively; list elements through `avocet_list_eq`).
- `()` was compiled as a fresh heap allocation, so two unit values never compared equal. It is now the constant `0`, like the result of a unit-returning call.
- `wasm32-wasip2` builds turned calls the WebAssembly emitter cannot implement into `0`. Builds that use `std.fs`, `std.path` or `std.time` now fail with an error naming the first use.
- Generic records count references with their specialized field types and check their invariants. Contracted functions and public methods of another module take over the last reference to an owned argument or receiver instead of copying it (MEM-6). The workspace memory probe runs under ASAN with every module linked (CI-6).

### Changed

- A list binding that is uniquely owned on every incoming path skips the repeated copy-on-write check inside loops (REL-5).
- MLIR bounds-check elimination follows checked indices through `while` joins, loop edges and length-preserving list copies: `sort_bench` drops 6 of 15 checks (REL-4). CPU, CoW and SIMD remeasurements are in [`docs/reports/week58-performance.md`](docs/reports/week58-performance.md).
- The compact spec is `0.4.10` (EN/KO) with `phase4a_release: v0.1.0-beta.4`, covering closure values, maps, C callbacks and `py.Object` ownership.

### Known limitations
- Seven `tests/ui/pass` fixtures still type-check but report `E4017` instead of running natively: async frames holding non-word-sized values or mutable parameters, task/map/callable values with unsupported types or operations, and non-local mutable arguments. They are listed in `crates/avocet-cli/tests/remediation_r1_e2e.rs`, together with four frontend fixtures that intentionally report `E2041` or `E4001`. `structural_eq_conditions.avo` runs without the strict audit because it exercises the tree emitter.
- Map iteration is not generated natively. Map values and closure environments hold word-sized scalars, strings, scalar and string lists, maps, callables and Python handles.
- C accepts callbacks of the shape `int64_t (*)(void *, int64_t)` only, called synchronously on the calling thread. C must not retain the callback or its context.
- The Python FFI passes positional arguments only and cannot call methods on a `py.Object`; use module functions or `py.eval`.
- `--release` uses LLVM for supported single-module host programs and falls back to Cranelift otherwise. Three CPU benchmarks miss the 90%-of-C target (`sort_bench` 40.8%, `tree_update` 76.2%, `parser_scan` 28.4%). The [milestone schedule](docs/milestone.md#보완-항목-배치표) tracks REL-2 tuning.
- WebAssembly supports scalar function exports of core modules. WASI imports, the heap runtime and Component Model exports are scheduled for Weeks 61–62; `std.fs`, `std.path` and `std.time` are rejected on `wasm32-wasip2`.
- `str.slice` takes byte offsets; use `chars()` for character positions.
- The CI ASAN job excludes the Cranelift `aot_build_tests` and `ui_jit_tests`. AOT tests link a runtime built with the sanitizer through plain rustc, and cranelift-jit 0.116 overflows X86PCRel4 relocations under ASAN. Upgrading Cranelift or fixing JIT memory placement is scheduled for Week 70 (CI-7). Leaks that CPython itself (`libpython`) holds are suppressed in LSAN.

## [0.1.0-beta.3] - 2026-12-08

### Added
- **FFI Memory Pinning & Safety Diagnostics (Week 41: `avocet-ffi`, `avocet-parser`, `avocet-hir`, `avocet-mir`, `avocet-diag`, `runtime/avocet-rt`)**:
  - New `avocet-ffi` crate: a C header prototype scanner that needs no libclang (`use c "x.h" [as a]`, resolved via the source dir, the include dirs, or `AVOCET_C_INCLUDE_PATH`), plus a C resource creator/releaser classifier.
  - Parser support for `use c|py "src" [as alias]`, `ffi { ... }` call blocks, the `ffi.` builtin namespace in types and expressions, and diverging `return` in expression position (`x ?? return none`).
  - HIR type projection: a C `T*` return becomes `ffi.Ptr<T>?`. Builtins: `ffi.addr_of`, `ffi.c_str_view`, `ffi.pin`, `ffi.is_null`; methods `str.as_c_str()`, `View.to_owned()`/`len()`, `PinGuard.release()`. Foreign C calls get arity and pointer checks.
  - RFC-0004 pinning rules 1–4:
    - New MIR `ffi_pin`/`ffi_unpin` instructions bracket each foreign call. Perceus places any `drop` after the unpin, and escape analysis keeps pinned places on the heap.
    - The runtime pin table in `avocet-rt::pin` supports nested scope pins. It parks frees of pinned objects and buffers until the final unpin, applies CoW to re-entrant `list.set`/`push` on a pinned list, and provides the `PinGuard` acquire/release C ABI.
  - New diagnostics, each with an AI-JSON patch:
    - `E6010` (`ffi.View` escape) → `.to_owned()`.
    - `E6022` (unchecked C null) → `?? return …`, with a fallback picked from the return type.
    - `W6030` (missing `defer` release) → `defer ffi { lib.close(h) }` / `defer guard.release()`.
  - Snapshot suite `tests/ui/fail_ffi/` + `tests/ui/pass/ffi_sqlite_pinning.avo` (`crates/avocet-mir/tests/ffi_safety_tests.rs`), including a self-healing loop check.
- **Wrapper-free C FFI: `use c` header import & native calls (Week 42: `avocet-ffi`, `avocet-hir`, `avocet-codegen-cranelift`, `avocet-mcp`, `avocet-cli`, `runtime/avocet-rt`)**:
  - Header projector:
    - `typedef` chains, integer `#define` / enumerator constants (a small constant-expression evaluator), and `c_layout` struct layouts with C ABI offsets.
    - Target data models: `CTarget` LP64 / LLP64 / ILP32, so `long` and `size_t` follow the target, not the host.
    - Verified against the 14k-line Windows SDK `winsqlite3.h`.
  - HIR:
    - `alias.MACRO` folds to an integer literal.
    - `p.field` reads a scalar or pointer field through `ffi.Ptr<S>`; opaque or unknown fields give `E4008`, and unknown constants give `E4002`.
    - `none` passes C `NULL`.
    - Every called prototype and the default library (`sqlite3.h` → `sqlite3`) are recorded on the import.
  - Cranelift JIT and AOT:
    - C ABI imports with integer narrowing and extension.
    - `ffi.Ptr<T>?` is a nullable raw pointer (0 = `none`), so `ffi.addr_of` works as an out-parameter.
    - `s.as_c_str()` costs nothing: heap strings and static literals are now NUL-terminated.
    - The string behind each `.as_c_str()` argument is scope-pinned (`avocet_pin_enter`/`exit`).
    - Builtins: `ffi.c_str_view`, `View.to_owned`/`len`, `ffi.pin` / `PinGuard.release`, `ffi.is_null`, and struct field loads.
  - Linking: the JIT loads libraries with `libloading`; AOT passes `-l` / `-L` to `rustc` / `cc`. New global CLI flags `-I/--include-dir`, `-l/--link`, `-L/--lib-dir`.
  - MCP `avocet_query_symbol("c:sqlite3.h:sqlite3_open")` returns the C prototype, the projected Avocet signature, nullability, the paired release, and a usage example. Unknown symbols return suggestions.
  - Example `docs/examples/ffi/sqlite_query.avo` (version + table create/insert/select through `prepare_v2`/`step`/`column_*`). It runs under `avocet test` (JIT), `avocet run`, and `avocet run --release` against the system `winsqlite3` with no wrapper. Tests: `crates/avocet-codegen-cranelift/tests/ffi_c_tests.rs` and `tests/ui/pass/jit_ffi_libc.avo`.
  - Spec bumped to `0.4.2`. The Week 41 bump to `0.4.1` had not been applied.
- **Python FFI: `use py` & PEP 3118 zero-copy buffers (Week 43: `avocet-ffi`, `avocet-hir`, `avocet-mir`, `avocet-codegen-cranelift`, `avocet-mcp`, `runtime/avocet-rt`)**:
  - `.pyi` stub projector (`avocet_ffi::pystub`):
    - Reads top-level `def` / `async def` (including `@overload` sets, PEP 695 generics, `/` and `*` markers, `*args` / `**kwargs`, defaults), annotated constants, and classes, including those nested in `if sys.version_info` blocks.
    - Follows re-exports and star imports across stub files lazily, as NumPy's `__init__.pyi` requires, and resolves submodules (`np.linalg.norm`).
    - Search order: the source directory, `-I` dirs, `AVOCET_PY_STUB_PATH`, then the host interpreter's `sys.path` (`AVOCET_PYTHON`, else `python3` / `python`).
  - HIR:
    - Python calls and module attribute reads (`math.pi?`) are typed `Result<T, PyError>`.
    - `T` comes from the stub (`float` → `f64`, `int` → `i64`, `bool`, `str`, `None` → `()`, `list[float]` → `[f64]`, NumPy scalar aliases). When the overloads disagree or the stub is missing, the context picks `T` (`let mean: f32 = np.mean(arr)?`); otherwise it is `py.Object`.
    - Diagnostics: `E4002` for names missing from the stub, `E4003` for positional arity, and `E4001` for argument types or values that cannot be converted to Python.
    - Built-ins: `py.as_buffer`, `py.eval`, `py.available`, `py.free_threaded`, `py.version`. New types `py.Object` (methods `attr`, `to_f64` / `to_f32` / `to_i64` / `to_bool` / `to_str`, `to_f64_list` / `to_i64_list`, `len`) and `PyError` (`type_name`, `message`).
  - MIR: `py.Object` / `PyError` are not Perceus-managed. `W6030` resource pairing is limited to C imports, since Python objects are garbage-collected.
  - Runtime (`avocet-rt::python`):
    - CPython is loaded at run time with `LoadLibraryExW` / `dlopen(RTLD_GLOBAL)`, using `AVOCET_PYTHON_LIB` or an interpreter probe that also adds virtual-env `sys.path` entries. Nothing links against Python.
    - Automatic GIL scope (`PyGILState_Ensure` / `Release`) on every entry point, `PyObject_Vectorcall` on 3.12+ (`PyObject_Call` otherwise), and free-threaded 3.13+ detection.
    - Python exceptions become `PyError` values.
    - PEP 3118 exporter `avocet.Buffer` (`bf_getbuffer` / `bf_releasebuffer`) exposes the list's own slots read-only: contiguous for 64-bit elements, 8-byte stride for narrower ones. The list is pinned while a Python view is open (RFC-0004 rules 1 and 2), and `py.as_buffer` hands Python a `memoryview`.
  - Cranelift JIT and AOT: arguments are converted per static type (`avocet_py_arg`), called through `avocet_py_call`, and the `Result` box is built by the runtime. No library loading or linking is needed for Python.
  - MCP `avocet_query_symbol("py:numpy:mean")` (also `py:math.sqrt`, `py:numpy:linalg.norm`, `py:numpy`) returns the stub overloads, the projected Avocet signature, and a usage example. Unknown names return suggestions.
  - Example `docs/examples/ffi/numpy_normalize.avo` (`normalize_with_python`, `np.shares_memory` aliasing check, NumPy `ValueError` → `PyError`). It runs under `avocet test`, `avocet run`, and `avocet run --release` against NumPy 2.5 / CPython 3.12. Tests:
    - `crates/avocet-codegen-cranelift/tests/ffi_py_tests.rs`, including a check that `ndarray.ctypes.data` equals the Avocet list's data pointer.
    - `tests/ui/pass/jit_ffi_python.avo` with the `tests/ui/include/math.pyi` stub.
    - Runtime unit tests for conversions, exceptions, and buffers.
  - Spec bumped to `0.4.3`.
- **GPU kernel outlining & device-safe subset (Week 44: `avocet-mir`, `avocet-diag`, `avocet-codegen-mlir`, `avocet-cli`)**:
  - New `E5010` (`dynamic_rc_in_kernel`) MIR pass checks every closure passed to `std.par.map` / `zip_map` / `reduce`. A kernel may use numeric list elements, captured scalars, and scalar arithmetic. It rejects:
    - string literals and interpolation;
    - list, map, struct, tuple, closure, and `Some` / `Ok` / `Err` construction;
    - captured heap values;
    - `print`, C or Python calls, closure calls, and nested `std.par` launches;
    - non-numeric element types.

    User functions called from a kernel are checked transitively, with a secondary span at the offending construct.
  - `E5010` patches: a scalar read through a captured heap value (`g.scale`, `xs.len`) gets a `safe_auto_apply` patch that hoists it into a `let` before the statement. Other cases get a hint-only patch.
  - MLIR kernel outlining (`outline_gpu_kernels`) moves each device-safe `avocet.par_map` into `gpu.module @avocet_kernels`:
    - Each becomes a `gpu.func ... kernel` with one thread per element, guarded by `gid < n`, using `memref` loads and stores and `gpu.known_block_size` 256.
    - The host op becomes `avocet.gpu.launch`, and the dead `avocet.closure` and its `avocet.drop` are removed.
    - A dialect-level `E5010` check rejects Perceus ops left in a kernel body.
    - Kernels with constructs that have no GPU lowering yet (`if`, casts, calls) and reductions stay on the CPU path, and the reason is reported.
  - Two device backends generated from the same outlined kernel:
    - NVIDIA: NVVM LLVM IR (`nvptx64-nvidia-cuda`, `ptx_kernel`) and directly emitted PTX 7.0 / `sm_52`. Optional `llc` (NVVM → PTX) and `ptxas` (PTX → CUBIN) hooks.
    - Cross-vendor: SPIR-V 1.3 `GLCompute` binaries for Vulkan and WebGPU. Inputs and outputs are storage buffers in descriptor set 0, and `n` and the captures go in push constants. The `Int64` / `Float64` capabilities are added on demand. A structural validator is included.
    - Metal Shading Language source. `f64` kernels are reported as having no Metal source.
  - Floating-point arithmetic cannot be fused into FMA (PTX `.rn`, SPIR-V `NoContraction`), so device results stay bit-identical to the CPU path.
  - CLI: `avocet emit-mlir --gpu`, `--emit-ptx`, `--emit-nvvm`, `--emit-spirv`, and `--emit-msl`. Outlined kernels and CPU fallbacks are reported on stderr.
  - Fix: `avocet.field_get` now carries the struct field's real type. It was always `i64`, which mistyped every scalar read from a struct in MLIR.
  - Example `docs/examples/gpu/scale_add.avo` produces PTX, SPIR-V, and MSL from one source. Tests:
    - `crates/avocet-mir/tests/kernel_safety_tests.rs`: the `E5010` AI-JSON snapshot of `tests/ui/fail_gpu/err_kernel_dynamic_rc.avo`, and a self-healing loop over the hoist patches.
    - `crates/avocet-codegen-mlir/tests/gpu_kernel_tests.rs`: MLIR, PTX, NVVM, and MSL snapshots, and naga validation of every SPIR-V kernel.
    - When an NVIDIA driver is present, the CUDA driver JIT-compiles the PTX and runs four kernels (f32, f64, i32, hoisted struct captures) at a size that is not a multiple of the block size. The results are compared bit-for-bit with the CPU.
  - Spec bumped to `0.4.4`.
- **Native fat binary and HAL driver probing (Week 45)**
  - `avocet build --fat` embeds a versioned manifest with kernel ABI and cost metadata plus PTX, per-kernel SPIR-V, and available MSL in native sections. The same option works with `--emit-obj`.
  - `avocet-hal` discovers CUDA, Metal, and Vulkan devices through runtime driver loading. It provides a C ABI backend table with eight operations and a CPU implementation.
  - The standalone host program runs its existing CPU path. The CLI tests inspect ELF, COFF, and Mach-O objects and run the linked fat binary with CPU and unavailable-driver selections.
  - SIMD bufferization updates bounds-check operand types alongside the buffers, so `scale_add` also builds with `--release --fat`.
  - Workspace AOT compilation uses the same CPU lowering for `std.par` intrinsics as single-file builds.
  - Spec bumped to `0.4.5`.
- **HAL buffer residency and GPU dispatch (Week 46)**
  - Fat binaries route eligible element-wise kernels to CUDA, Vulkan, or Metal using the discrete and unified memory thresholds. AOT entry points preserve CPU SIMD fallback, including non-contracting scale-add arithmetic for outlined kernels.
  - Runtime buffers track host, device, synced, and unified residency. Dispatch pools power-of-two allocations and can reuse an unpinned, uniquely owned first input's device allocation for equal-type output.
  - `avocet run --fat` builds and runs a fat binary. `--strict-gpu` enables GPU dispatch and reports failure with exit code `102`.
  - Spec bumped to `0.4.6`.
- **DLPack and HAL profiling (Week 47)**
  - `py.to_dlpack`, `py.from_dlpack`, and `py.dlpack_to_list` provide managed CUDA and CPU tensor exchange. Python providers preserve the original pointer and DLPack deleter, with an explicit host readback.
  - `AVOCET_HAL_TRACE=1` emits JSON lines to stderr. MCP `avocet_profile_hal` aggregates transfer and fallback statistics and reports correlated readback/re-upload as `W5011` with a reviewable patch hint.
  - Spec bumped to `0.4.7`.
- **Release stabilization (Week 48)**
  - Native archives now include the matching AOT runtime. Windows archives also carry the runtime's Rust dependency libraries and compiler version.
  - The release gate checks FFI and Fat Binary regressions and executes the extracted native archive outside the checkout. See the [Phase 3B verification report](docs/reports/phase3b-v0.1.0-beta.3.md).
  - New integrated gate `crates/avocet-cli/tests/beta3_release_qa_e2e.rs` drives the `avocet` binary and its stdio MCP server:
    - `sqlite_query`, `numpy_normalize` and `torch_dlpack` under `avocet test`, `avocet run` and `avocet run --release`, with matching Debug and Release output.
    - A Fat Binary CPU-fallback trace fed to `avocet_profile_hal`, and `--strict-gpu` exit code `102`.
    - All 20 `E6010` / `E6022` / `W6030` / `E5010` fixture diagnostics carry a patch, and the MCP `avocet_check` → `avocet_apply_patch` loop applies all 9 safe patches.
    - Compact spec sync between the repository, the Korean translation and `avocet://spec/compact`.
  - The release workflow runs the new gate. Python and SQLite checks print `skipping:` when the host lacks them.

### Fixed
- **Flaky MCP slice latency check (`avocet-mcp`)**: `large_project_10k_lines_query_and_slice_under_10ms` took one Debug-build timing sample and failed under parallel test load (17.7 ms against a 10 ms limit; about 3.5 ms alone). It now takes the median of five incremental edits.

### Known limitations
- The Cranelift JIT inline fast paths for `list.set`/`push` do not consult the pin table yet. Rule 2 CoW is enforced in the runtime primitives (`avocet_list_set` / `avocet_list_push`) and in `avocet_drop_reuse`.
- C FFI codegen does not yet support variadic C functions, structs passed by value, or passing Avocet lists (`[u8]`) to C pointers. Lists store boxed 8-byte elements, so a zero-copy byte view needs a typed buffer (PEP 3118 exports to Python landed in Week 43; C pointers still cannot borrow list memory). Embedded array and struct fields are not readable through `p.field`.
- Header projection uses the built-in scanner rather than `libclang`: no libclang is available in this environment to build or test against. Conditional compilation is not evaluated, and function-like macros are ignored.
- The Python FFI passes positional arguments only (no keyword arguments) and cannot yet call methods on a `py.Object` (`arr.reshape(...)`). Use module functions or `py.eval`. `py.Object` / `PyError` handles are not released by Perceus, because the tree-MIR code generator emits no drops yet, so they live until process exit. Lists passed by value are copied into Python lists; use `py.as_buffer` to share them.
- GPU outlining covers element-wise `std.par.map` / `zip_map` over `i32` / `i64` / `f32` / `f64`, with arithmetic, negation, literals, and captured scalars.
  - Reductions, branching kernels, casts, and calls to scalar helpers still run on the CPU SIMD path.
  - Producer-consumer fusion is applied to the CPU `linalg` path only; each GPU kernel is outlined separately.
  - Native lists are materialized on the host after each GPU call. Integer division, remainder, and 32-bit integer outputs use CPU lowering to preserve existing integer behavior.
  - Verification on this machine:
    - SPIR-V: naga validation and execution on a Vulkan driver.
    - MSL: not compiled, since no Metal compiler is available here.
    - CUBIN: not produced, since `ptxas` is not installed.
  - Integer division by zero inside a GPU kernel is undefined on the device, whereas it traps on the CPU.

## [0.1.0-beta.2] - 2026-12-08

Phase 3A (Weeks 33–40) added MCP/LSP tooling, the editor extension, deterministic automatic-patch and guardrail measurements, handwritten SIMD runtime kernels, experimental MLIR vector IR, scalar core WebAssembly exports with WIT generation, and native cross-object compilation.

### Added
- **Full MCP Spec, Guardrails & Streamable HTTP (Weeks 33–34 — `avocet-mcp`, `avocet-hir`, `avocet-diag`)**:
  - Added `avocet_query_symbol` (signatures, contracts, invariants, call-site usages) and BFS token-budgeted `avocet_slice_context` backed by `salsa` incremental queries (`< 1 ms` Release response on 10k-line projects).
  - Added `avocet://project/api-index` and `avocet://diagnostics/live` MCP resources, `W9001` contract-weakening detection (`requires`/`ensures`/`invariant` guardrails), repeat-error `escalation_recommended: true`, and zero-dependency Streamable HTTP transport (`avocet mcp --transport http --bind`).
- **Built-in Language Server & VS Code/Cursor Extension (Weeks 35–36 — `avocet-lsp`, `tools/vscode-avocet/`, `tests/benchmarks/`)**:
  - Activated `avocet-lsp` (`avocet lsp`) sharing `avocet-mcp`'s `salsa` database for live diagnostics, hover, go-to-definition, completion, AI-JSON Quick Fix code actions, inline `test` CodeLens (`avocet.runTest` via Cranelift JIT), document symbols, and `avocet fmt` formatting.
  - Added zero-dependency VS Code / Cursor extension (`tools/vscode-avocet/`) with TextMate grammar, snippets, automatic `avocet lsp` & `avocet mcp` wiring, and OPC `.vsix` preview packager (`package-vsix.mjs`).
  - Published the [30-task deterministic automatic-patch and guardrail benchmark](tests/benchmarks/ai_self_healing_v1_report.md). **29/30 (96.7%)** passed using compiler patches and fixed fixtures with a two-iteration cap and zero LLM calls.
- **MLIR `linalg` → `affine` → `vector` SIMD & `std.par` (Week 37 — `avocet-codegen-mlir`, `stdlib/std/par.avo`, `runtime/avocet-rt`, `avocet-codegen-cranelift`)**:
  - Added canonical `stdlib/std/par.avo` (`map`, `zip_map`, `reduce`, `scale_add`, `dot_f32`/`f64`, `sum_*`).
  - Implemented producer-consumer loop fusion, `linalg.generic` lowering, One-Shot Bufferization with in-place FBIP reuse, FMA contraction (`vector.fma`), and `affine`/`vector` auto-vectorization for **AVX-512**, **AVX2**, **ARM NEON**, and **RISC-V RVV** (`vector.vscale`) with LLVM vector IR emission (`avocet emit-mlir --lower-linalg` / `--simd <target>`).
  - Added hardware AVX2+FMA / ARM NEON runtime SIMD kernels (`runtime/avocet-rt/src/simd.rs`) and Cranelift `std.par` lowering; verified `scale_add` (**91.9%**, `11.52 GB/s`) and fused `dot_reduce` (**91.3%**, `38.44 GB/s`) parity vs manual C AVX2+FMA `<immintrin.h>` (`tests/benchmarks/simd_report.md`).
- **Core WebAssembly (`wasm32-wasip2`) & WIT generation (Week 38)**:
  - Added single-threaded non-atomic RC lowering and WIT declaration generation for public types and functions.
  - The encoder emits core `.wasm` with scalar exports and contract traps. The experimental `.component.wasm` contains metadata and a core module. Canonical ABI lifts and component exports remain pending.
  - Node.js and Python host fixtures load the core module and call its exports.
- **ARM64 & RISC-V Cross-Compilation & 4-Target CI Matrix (Weeks 39–40 — `avocet-codegen-mlir`, `avocet-codegen-cranelift`, `runtime/avocet-rt`, `.github/workflows/`)**:
  - Enabled Cranelift `x86`, `arm64`, and `riscv64` native object cross-compilation (`avocet build --target=aarch64-unknown-linux-gnu|aarch64-apple-darwin|riscv64gc-unknown-linux-gnu|wasm32-wasip2`) and target-matched LLVM triples/datalayouts/SIMD ISAs (`avocet emit-mlir --target=...`).
  - Hardened `avocet-rt` with ARM64 NEON intrinsics and RISC-V RVV-friendly unrolled kernels, added 4-target QEMU CI job (`cross-target-matrix`), and published [`docs/reports/phase3a-v0.1.0-beta.2.md`](docs/reports/phase3a-v0.1.0-beta.2.md).

## [0.1.0-beta.1] - 2026-12-08

Phase 2 (Weeks 23–32) added Cranelift AOT binaries, library-level salsa incremental caching, MLIR text analysis and experimental LLVM IR, and package workspaces. Both native build modes use Cranelift AOT.

### Added
- **Cranelift AOT Native Binaries & Static `avocet-rt` Linking (Week 23 — `avocet-codegen-cranelift`, `avocet-cli`, `runtime/avocet-rt`)**:
  - Added `cranelift-object` `.o`/`.obj` emission and automatic host linker integration (MSVC `link.exe`, `cc`/`clang`/`gcc`) producing standalone executables statically linked against `avocet-rt`.
  - Wired `avocet build` (`--emit-obj`, `-o`) and `avocet run` CLI commands for single files and workspaces.
- **Fine-Grained `salsa` Incremental Cache & 10k-Line Benchmark (Week 24 — `avocet-hir`, `avocet-mir`, `avocet-codegen-cranelift`)**:
  - Span-free `ModuleInterface`/`ModuleExport` early-cutoff queries and span-independent structural MIR fingerprints (`hash_mir_fn`) enabling single-function recompilation.
  - The [10k-line library benchmark](tests/benchmarks/incremental_10k.md) recorded **8.22 ms** in the Release profile for a single-function edit (one recompiled, 439 cached). CLI builds use a fresh pipeline.
- **Structured Concurrency (`async`/`await` & `task.scope`) and Atomic RC Promotion (Weeks 25–26 — `avocet-mir`, `runtime/avocet-rt`, `stdlib/std/arena.avo`)**:
  - Coroutine state-machine lowering for `async fn`, structured `task.scope` scheduler with cooperative cancellation propagation and LIFO `defer` cleanup on cancel/timeout, and compile-time orphan-task escape check (`E2044`).
  - Iterative O(1)-stack `kind: 00 -> 01` (`ThreadLocal` → `SharedAtomic`) object-tree promotion across `s.spawn(...)` boundaries, verified under Linux nightly ThreadSanitizer (`tsan-audit` CI job, 0 data races).
  - Implemented `std.arena.Pool<T>` and generational value handles `Id<T>` for leak-free cyclic graphs and doubly-linked structures.
- **MLIR text emission, contract BCE & experimental LLVM IR (Weeks 27–29)**:
  - Activated `--features mlir` (default in `avocet-cli`) and implemented the `avocet` MLIR dialect (`avocet.dup`, `avocet.drop_reuse`, `avocet.alloc_at`, `avocet.assume`, `avocet.assert`, `avocet.par_map`, `avocet.task.scope`, `avocet.task.spawn`) with internal verifier and `mlir-opt` CI verification (`avocet emit-mlir`).
  - Implemented `avocet.assume` range/equality propagation eliminating **100%** of inner-loop bounds checks on contracted loops, and progressive lowering to `scf` + `memref` + `arith`.
  - Added MVS `noalias` and `@llvm.assume` to experimental LLVM IR (`--emit-llvm-ir`). The MLIR crate emits text and supports optional external `mlir-opt` verification.
- **Package Manager & Multi-Package Workspaces (Week 30 — `avocet-cli`)**:
  - Implemented `Avocet.toml` manifest parser/writer, deterministic FIPS 180-4 SHA-256 `Avocet.lock` lockfile, local `path` and `git` (`branch`/`tag`/`rev`) dependency resolution with cycle detection, and `avocet pkg init|add|lock|tree`.
  - Connected `avocet check`, `avocet test`, `avocet build [--release]`, and `avocet run [--release]` to multi-package workspaces.
- **Phase 2 CPU Benchmark Suite & Compiler Performance Tuning (Week 31 — `avocet-mir`, `avocet-codegen-mlir`, `avocet-codegen-cranelift`, `tests/benchmarks/`)**:
  - Added 4 core CPU benchmarks (`numeric_loop`, `sort_bench`, `tree_update`, `parser_scan`) with bit-for-bit C `-O3` and Rust `-C opt-level=3` reference implementations.
  - Added MIR hot-loop helper inlining (`inline.rs`), 100% FBIP preserved-field RC elision, MLIR hot-loop optimization (`hot_opt.rs`, `alwaysinline`/`add nsw i64`/stack `alloca`), Cranelift SSA register promotion, Granlund–Montgomery constant division/remainder strength reduction, direct `brif` condition lowering, unsigned range peepholes, flag-loop jump threading, `select` (`cmov`) if-conversion, contract/control-flow BCE, and zero-branch `$unique` FBIP leaf specialization.
- **Phase 2 QA, Benchmark Report & Cross-Platform Release Packaging (Week 32 — `docs/reports/`, `.github/workflows/`, `avocet-cli`)**:
  - Published the [Phase 2 QA report](docs/reports/phase2-v0.1.0-beta.1.md). Three workloads fell short of the C `-O3` target. [Week 31 CPU benchmark](tests/benchmarks/phase2_cpu_report.md)
  - Updated `docs/spec/avocet-spec.md` & `docs/spec/avocet-spec.ko.md` to `spec_version: 0.3.0` (`phase2_release: v0.1.0-beta.1`).
  - Added `beta1_release_qa_e2e.rs` release gate tests and upgraded `.github/workflows/release.yml` with release-profile KPI/MLIR/fuzz gates, native binary smoke tests, and bundled benchmark report + `stdlib/std/arena.avo`.

### Fixed
- **Cross-Platform CRLF Unterminated String Lexing (`avocet-lexer`)**: Stopped `lex_string` on `'\r'` as well as `'\n'` so unterminated string spans and patch columns match identically across Linux LF and Windows CRLF files.
- **Rust 1.99 Strict Clippy Compliance (`avocet-mir`, `avocet-codegen-cranelift`, `avocet-codegen-mlir`)**: Resolved all `collapsible_match` and `while_let_loop` lints for clean `--all-targets --all-features -- -D warnings`.

### Migration Notes (`v0.1.0-alpha.3` → `v0.1.0-beta.1`)
- Core language syntax remains frozen from `v0.1.0-alpha.2`; existing `.avo` files require no source changes.
- Multi-file projects can now adopt `Avocet.toml` manifests and deterministic `Avocet.lock` files via `avocet pkg init` and `avocet pkg lock`.
- Tasks spawned with `s.spawn(...)` that attempt to escape their enclosing `task.scope` are now statically rejected with `E2044`.

## [0.1.0-alpha.3] - 2026-12-07

Phase 2A (Weeks 13–22) added bidirectional typing, CFG MIR, MVS checks, Perceus analyses and runtime support, and native JIT regression coverage.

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
  - Added Linux nightly ASAN/LSAN for Rust runtime tests. The JIT guard reclaims allocations on teardown, which can mask leaks in compiled programs.
  - Expanded the suite to 204 `.avo` fixtures, including 84 end-to-end `alpha3_*` JIT fixtures, and 66 AI-JSON snapshots. The JIT test harness reclaims remaining allocations.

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
