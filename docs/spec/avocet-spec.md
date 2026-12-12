---
uri: avocet://spec/compact
spec_version: 0.4.13
language: avocet
file_extension: .avo
cli: avocet
phase1_freeze: v0.1.0-alpha.2
phase2_release: v0.1.0-beta.1
phase3a_release: v0.1.0-beta.2
phase3b_release: v0.1.0-beta.3
phase4a_release: v0.1.0-beta.4
target: Global AI Coding Agents (Vibe Coding / MCP)
approx_tokens: ~3,850
---

# Avocet Language Compact Specification

Avocet is a statically typed, natively compiled, heterogeneous language (CPU, WASM, GPU). It combines Python's conciseness, Rust's memory safety, and C's execution speed—without explicit lifetimes (`'a`) or a garbage collector.

## 1. Golden Rules

1. **Braces, no semicolons:** Always wrap blocks in `{}`. Never end statements with `;`.
2. **Dot separator only:** Use `.` for modules, enum variants, and associated functions (`std.fs`, `Unit.Kelvin`). `::` is a syntax error.
3. **Word logical operators:** Use `and`, `or`, `not`. Never use `&&`, `||`, `!`.
4. **Explicit boundaries, inferred bodies:** Annotate function parameters and specify the return type for functions that return a value. Functions returning `()` may omit `-> ()`. Local `let` bindings infer types.
5. **No implicit numeric casting:** Convert explicitly via constructors (`f64(n)`, `i64(u)`).
6. **Preserve arithmetic intent:** For a fractional result from integer inputs, cast the operands before division (`f64(a) / f64(b)`). Casting the integer quotient retains its truncation.

---

## 2. Syntax & Type Cheatsheet

| Concept | Avocet Syntax | Notes |
| :--- | :--- | :--- |
| Immutable / Mutable | `let x = 10` / `let mut y = 0` | Immutable by default |
| Destructuring | `let (a, b) = pair` / `let (x, (y, _)) = f()` | Tuple, name and `_` patterns, nested freely. A pattern that may not match (`Some(v)`, a variant, a literal) is `E4012`: use `match` |
| Constant | `const MAX: u32 = 100` | Explicit type required |
| Primitives | `i8..i64`, `u8..u64`, `f32`, `f64`, `bool`, `str` | UTF-8 strings. An integer literal must fit its type (`E4001`); `-` directly before a literal is part of it, so `-9223372036854775808` is `i64`'s minimum. `+ - * /`, negation and compound assignment on `i8`–`i32`/`u8`–`u32`, and conversions to them (`u8(n)`), trap with `E3021` when the result does not fit the type |
| Collections | `[T]` (list), `{K: V}` (map), `(A, B)` (tuple) | `[1, 2]`, `{"a": 1}`, empty map `{:}` |
| Interpolation | `"val={x}, fmt={y:.2}"` | Native in string literals (`{{`/`}}` escapes); `{...}` may hold string literals (`"{xs.join(",")}"`) |
| String escapes | `\n` `\r` `\t` `\0` `\"` `\'` `\\` `\{` `\}`, `\x41`, `\u{AC00}` | `\xHH` is ASCII only (`00`–`7F`); `\u{...}` takes 1–6 hex digits of a Unicode scalar value. Any other escape is `E1005`. `\0` is an ordinary character, but C sees a string end there (`as_c_str`) |
| Optional | `T?` (`Option<T>` sugar), value `none` | Never `null`/`nil`/`None` |
| Result | `Result<T, E>` (`Ok(v)` / `Err(e)`) | Exhaustive error paths (`.map`, `.map_err`) |
| Lambda | `\|a, b\| a + b`, `\|\| expr`, `\|x\| { ... }` | Bidirectional type inference |
| Imports & Privacy | `use std.http` / `use std.json as j` | Cross-module access requires `pub` (`E4011`). When the CLI takes a `.avo` path directly, `use geo.shapes` resolves to `geo/shapes.avo` relative to the entry file's directory. The current manifest build resolves `use geo` to the dependency package's entry module. Qualify imported types with the module name or alias (`sh.Box`, `sh.Shape.Dot(p)`). An unresolved `use` is `E4002` |
| Build & Run | `avocet build [--release]` / `avocet run [--release] [-- ARGS]` | Debug uses Cranelift AOT. Release uses MLIR and LLVM `-O3` for supported host programs, with a warning and Cranelift fallback when needed. |
| Entry Point | `pub fn main()` / `pub fn main() -> i32` | No parameters: read arguments with `std.env.args()`. The returned `i32` is the exit status; `std.process.exit(code)` ends the process early |
| API Signature | `pub extern fn read_text(path: str) -> Result<str, str>` | Top-level metadata declaration. `avocet doc` includes declarations marked `pub` |
| Packages | `Avocet.toml`, `Avocet.lock`, `avocet pkg <init\|add\|lock\|tree>` | Local path & Git deps, multi-package workspaces |
| Canonical Format | `avocet fmt <paths> [--check]` | Idempotent One-Obvious-Way AST formatter |

### First-Line Shebang

Avocet treats a line starting with `#!` at byte offset zero of an `.avo` source as a comment ending at LF, CRLF, or EOF. Leading whitespace, a UTF-8 BOM, or an earlier line leaves `#!` subject to normal lexical rules. The formatter keeps the line and its contents at the start of the file, and diagnostics use original source positions. Avocet tools leave the line's contents uninterpreted. The CLI entry point is `avocet run`. [Week 73 acceptance criteria](../milestone.md#동결-전-스크립팅-계약)

### Package Modules and Exports

In a manifest build, a package can import its own `.avo` files using `use`. For local imports, resolve dotted paths relative to the package entry file's directory, including from nested modules. A custom `[package].entry` sets that directory in the same way.

The optional `[package].exports` array lists the exact dotted module paths available to other packages. An omitted or empty list keeps every submodule internal. The entry module remains available as `use pricing`. Within an exported module, only `pub` items are available to other modules. Every listed module is a compilation root alongside the entry module, even when the entry module does not import it.

```toml
[package]
name = "pricing"
version = "0.1.0"
exports = ["amounts"]
```

With `src/lib.avo` as the entry file, a consumer can import `src/amounts.avo` as `use pricing.amounts`. A file such as `src/internal.avo` is accessible only within `pricing` unless its module path is listed.

If the first segment of a `use` path matches a dependency package name available to the importing package, resolve the entire path in that package. `use pricing.amounts` looks for `amounts` in the `pricing` package's exports. A missing or private submodule is an error. The resolver does not search the importing package's local `pricing/amounts.avo`, even when that file exists. Local path lookup applies when there is no matching package name. Standard library and FFI imports follow their existing rules.

Native builds support calls across package modules. WebAssembly builds currently report a lowering error for those calls.

### External Function Declarations

Use `[pub] extern [async] fn` at the top level to record a function signature for documentation. The signature can include generic parameters, a return type, and `requires` or `ensures` clauses. End the declaration after the signature or its last contract clause, without a body or semicolon.

```avocet
pub extern fn read_text(path: str) -> Result<str, str>
pub extern async fn get_json<T: Deserialize>(url: str) -> Result<T, str>
pub extern fn sleep(d: Duration)
```

`avocet doc` includes public signatures and their contract text. The compiler treats these declarations as metadata, with no callable symbol or runtime contract check. Import a standard-library module such as `use std.fs` to call its built-in API. Import C and Python functions with `use c` and `use py`. [Zero-Cost C & Python FFI](#7-zero-cost-c--python-ffi)

### Data Definitions & Control Flow

```avocet
pub struct User {
    pub id: u64
    pub name: str
    pub age: u8 = 0
    invariant age <= 150       // Checked on construction and direct field assignment
}

pub enum Status {
    Active
    Suspended(str)
}

pub enum Maybe<T> {              // Generic enums: `Maybe.Just(5)` is `Maybe<i64>`
    Just(T)
    Nothing
}

pub struct Box<T> {
    value: T
}
let b = Box<str> { value: "a" } // Explicit type arguments on a struct literal
let mut t = (1, "one")
t.0 = 2                          // Tuple element assignment (copy-on-write when shared)

pub trait Display {
    fn show(self) -> str
}

impl Display for User {
    fn show(self) -> str {
        return "{self.name} (#{self.id})"
    }
}

// `if` and `match` are expressions
let msg = match status {
    Status.Active       => "ok"
    Status.Suspended(r) => "blocked: {r}"
}

for item in items { ... }
while cond { ... }
```

### Core Library (`std.core`, `std.collections`, `std.arena`, `std.fs`, `std.path`, `std.time`, `std.env`, `std.io`, `std.process`)

Built-in methods need no `use`. Every list method returns a new value; only `push` mutates. Closures passed to `map`/`filter`/... may capture locals but cannot `return` or use `?` (`E4015`). An unknown method is `E4008`, with a safe rename patch for common names from other languages (`length` → `len`, `to_uppercase` → `to_upper`).

| Receiver | Methods |
| :--- | :--- |
| `str` | `len`, `is_empty`, `contains`, `starts_with`, `ends_with`, `find(s) -> i64?`, `trim`, `trim_start`, `trim_end`, `to_upper`, `to_lower`, `replace(from, to)`, `repeat(n)`, `split(sep) -> [str]`, `lines`, `chars`, `slice(start, end)` (byte offsets), `compare(s) -> i64`, `parse_int() -> i64?`, `parse_float() -> f64?`, `pad_left(width, fill)`, `pad_right(width, fill)`; `<`/`<=`/`>`/`>=` compare strings |
| numbers | `to_str`, `abs`, `min(x)`, `max(x)`, `clamp(lo, hi)`; floats add `to_fixed(digits)` |
| `[T]` | `len`, `is_empty`, `push`, `get(i) -> T?`, `first`, `last`, `contains`, `index_of -> i64?`, `slice(start, end)`, `concat`, `reversed`, `sorted` (numbers, `bool`, `str`), `sort_by(\|a, b\| a < b)` (stable), `sum`, `min`/`max -> T?`, `join(sep)` (`[str]`), `map`, `filter`, `any`, `all`, `count`, `find -> T?`, `fold(init, \|acc, x\| ...)` |
| `Pool<T>` | `Pool.new<T>()`, `Pool.with_capacity<T>(n)`, `insert(v) -> Id<T>`, `get(id) -> T?`, `set(id, v) -> bool`, `remove(id) -> T?`, `contains`, `len`, `is_empty`, `clear` |
| `Id<T>` | `index`, `generation` (`u32`), `==`; `Id<T>?` costs no allocation |
| `std.fs` | `read_text`, `read_lines`, `write_text`, `write_new`, `append_text`, `exists`, `is_file`, `is_dir`, `create_dir` (with parents), `list_dir` (sorted), `file_size`, `modified_ms`, `copy`, `rename`, `rename_new`, `remove_file`, `remove_dir`, `remove_dir_all`, `temp_dir`, `current_dir`. Fallible calls return `Result<T, str>`; the error starts with a stable kind: `NotFound: `, `PermissionDenied: `, `AlreadyExists: `, `DirectoryNotEmpty: `, ... `write_text` and `rename` replace an existing target; `write_new` and `rename_new` fail with `AlreadyExists: ` and leave it untouched (one atomic step; `rename_new` moves only files outside Windows) |
| `std.path` | Lexical, `/` on every OS: `join`, `parent -> str?`, `file_name`, `stem`, `extension`, `with_extension`, `is_absolute`, `normalize`, `components`, `to_native`, `separator` |
| `std.env` | `args() -> [str]` (the program path, then each argument, as UTF-8; a JIT `test` sees `[source file]`), `var(name) -> str?` |
| `std.io` | `eprint(text)`, `eprintln(text)`: standard error, unbuffered; `print` writes standard output. `read_line() -> Result<str?, std.io.IoError>` reads standard input |
| `std.process` | `exit(code)`: flushes standard output and ends the process with status `code`, skipping pending `defer` bodies. A body may end with it instead of `return`. In `avocet test` it ends the whole run |
| `std.time` | `now() -> Instant`, `unix_ms()`, `sleep(d)`, `sec`/`ms`/`us`/`ns(n)`, `secs_f64(x) -> Duration`. `Duration`: `+`, `-`, `==`, `<`, `as_nanos`/`as_micros`/`as_millis`/`as_secs`, `as_secs_f64`, `mul`, `div`, `abs`, `"{d}"` → `1.5s`. `Instant`: `elapsed`, `since(earlier)`, `plus(d)`, `<` |

Format specs in interpolation: `{value:[[fill]align][+][0][width][.precision][type]}` with align `<` `>` `^` and type `x` `X` `b` `o` (integers) or `e` (floats, scientific). `str`/`bool` accept only fill, align and width. Invalid specs are `E4016`.

Modules are called as `std.fs.read_text(p)` or, after `use std.fs`, as `fs.read_text(p)`. `std.fs`, `std.path`, and `std.time` run on native targets and in `wasm32-wasip2` components. Guest file access requires a host-preopened directory. The guest `fs.temp_dir()` returns `/tmp`, which the host must preopen for temporary file access. `std.io.read_line` also runs in `wasm32-wasip2`. `std.env`, `std.process`, and `std.io` stderr helpers are native-only.

### Standard Input

Synchronous `std.io.read_line()` uses the process stdin on native targets and the host-provided stdin on `wasm32-wasip2`. An empty line returns `Ok(Some(""))` and EOF before any bytes returns `Ok(none)`. It removes LF and CRLF terminators and returns an unterminated final line once. On read failure or invalid UTF-8, `std.io.IoError.message` contains an error kind followed by the stdin error details. Invalid UTF-8 uses the `InvalidData` kind. Tests executed by the MCP or LSP server receive an `Unsupported` error for standard input.

### Subprocesses (Planned for Week 74)

Async `std.process.run` is planned for native targets. It launches an executable directly with an argument list and accepts optional input bytes. It closes the child's stdin after sending those bytes, or immediately when input is omitted. It drains stdout and stderr into separate bounded byte buffers while sending input. Normal completion returns the child's exit status (including nonzero status or host-reported signal termination) and captured output. Launch or I/O failures, exceeded limits, and timeouts are errors. An I/O failure, timeout, output-limit violation, or cancellation terminates and reaps the direct child before cleanup completes. `wasm32-wasip2` reports subprocess execution as unsupported.

[Acceptance criteria](../milestone.md#동결-전-스크립팅-계약)

### JSON (`std.json`)

`encode<T: Serialize>(value: T) -> str` and `decode<T: Deserialize>(text: str) -> Result<T, JsonError>` use type layouts resolved at compile time. `encode` infers `T`, and `decode<T>` takes an explicit type. The compiler derives both marker traits from the type's structure. Generic functions can use these markers as bounds, for example `fn to_json<T: json.Serialize>(value: T) -> str` after `use std.json`.

The native codec supports unit as `null`, booleans, strings, integers through `i64` and `u32`, floats, lists of scalar values or strings, and tuples of those scalar, string, or list types. String-keyed maps support scalar, string, list, and nested map values, with map integers limited to `i64`. Records support `()`, `bool`, `i64`, `f32`, `f64`, `str`, lists of those scalar types or strings except `()`, and nested records. Records must be concrete and acyclic, with at most eight levels of record nesting. Scalar and scalar-list optionals can be encoded as `null` or their contents. Optional decoding, optional record fields, enums, generic records, callables, and WebAssembly are currently unsupported.

Record fields encode in declaration order, and map keys encode in bytewise order. Decode requires every record field, including fields with declaration defaults, and rejects unknown or duplicate fields, duplicate map keys, malformed input, and out-of-range numbers. `JsonError` exposes `msg: str`, `line: i64`, and `column: i64` from the parser. Non-finite float values encode as `null`. Decoded records run their construction invariants before returning, and a failed invariant raises the usual `E3014` contract trap.

Core WebAssembly sends `print` output to WASI Preview 1 `fd_write`. The WASI Preview 2 component adapts that output to the Preview 2 stdout stream and exposes public functions through the canonical ABI. `print` supports strings, signed integers, and booleans. The guest uses growable linear memory for lists, strings, enum payloads, and pools. Full heap reclamation, floating-point output, explicit interpolation formats, and WASM `std.par` kernels remain future work.

```avocet
let names = scores.filter(|s| s.points > 5).sort_by(|a, b| a.points > b.points).map(|s| s.name)
let line = names.join(", ")
print("{line} | {total:>6} | {ratio:.2} | {code:04x}")

let mut graph = Pool.new<Vertex>()
let a = graph.insert(Vertex { edges: [] })
graph.remove(a)                       // `a` is now stale: graph.get(a) == none
```

---

## 3. Memory Model & Aliasing Rules (MVS + Perceus)

Avocet uses **Mutable Value Semantics (MVS)** and compiler-managed **Perceus** reference counting with in-place reuse (FBIP).

1. **Second-class references:** References (`&T`, `&mut T`) do not exist as storable types; you cannot store references in structs or return them from functions.
2. **Value passing & `mut` params:**
   - Default params (`u: User`) are passed as zero-copy read-only borrows.
   - Use `mut` (`bal: mut i64`) only when mutating the caller's variable in place.
3. **Exclusive Mutable Access (`E2041`):**
   - Never pass the same variable to two `mut` parameters in a single call.
   - `transfer(acc, acc, 100)` → Compile error (`aliasing_violation`). Use `acc.clone()` if an independent copy is intended.
4. **Independent values (copy-on-write):** Assigning, passing or storing a value (`let b = a`, an argument, a field, an element, `Some(a)`) shares one object and copies nothing. An in-place update reaches only the binding it names. In-place updates are:
   - field and element assignments, compound and nested ones included (`o.inner.items[i] += 1`);
   - `push`;
   - `Pool` `insert`/`set`/`remove`/`clear`;
   - updates through a `mut` parameter.

   Each record, tuple, list or pool on the update's path that another binding also holds is copied first. The copy is one level deep: its children gain a reference. Then the copy is updated. A value no other binding holds is updated in place with no copy (Perceus/FBIP). Strings are immutable. Every target behaves the same: JIT, native executables and WebAssembly.
5. **No pointer cycles:** A value holds values, never references to bindings. `a.next = Some(a)` stores the value `a` had before the assignment: `Some(a)` holds that value, so the update copies `a` first. The result is a chain of two nodes, not a loop. Every object graph is acyclic, and reference counting reclaims it completely. Model cyclic graphs with `std.arena.Pool<T>` and value handles `Id<T>`.
6. **Closures:** A closure passed inline to a collection adapter runs during the call and can access the enclosing function's locals. Inline `std.par` closures must be pure. A first-class closure can be stored, passed or returned. It captures a snapshot of each immutable binding when created, sharing heap values through Perceus. It cannot capture a `mut` binding or a scope capability. Copy-on-write preserves previously captured snapshots and prevents an update from forming an ownership cycle.
7. **Foreign boundary:** A native `py.Object` wrapper owns one Python reference. Its last Perceus release calls `Py_DecRef` with the GIL held. C handles are released with `defer ffi { ... }`. A value crossing the boundary is either a copy or a borrow pinned for the call or view. Updating a pinned value copies it first.

Native maps accept `i64`, `bool`, and `str` keys. Duplicate literal keys keep their last value. `m[key]` reads a value and traps when the key is absent. Assignment to a mutable map entry inserts or replaces the value using copy-on-write. `m.len` counts entries.

---

## 4. Error Handling & Null Safety

- **No exceptions:** `try`, `catch`, `throw`, `finally` do not exist.
- **`?` propagation:** Unwraps `Ok(v)` / `Some(v)` or returns `Err(e)` / `none` immediately.
- **`??` coalescing:** `let port = opt_port ?? 8080`
- **Exhaustive `match`:** All enum variants (or `_`) must be handled. `E4012` names each missing case down to nested patterns, e.g. `Some(Ev.Key(_))`.

```avocet
pub fn read_port(path: str) -> Result<i32, AppError> {
    let raw = std.fs.read_text(path).map_err(|_| AppError.Io)?
    let cfg = std.json.decode<Config>(raw).map_err(|e| AppError.Parse(e.msg))?
    return Ok(cfg.port)
}
```

---

## 5. Contracts & Inline Tests

- `requires <expr>`: Precondition proven by caller (also used by MLIR to eliminate bounds checks).
- `ensures <expr>`: Postcondition. Reference entry values with `old(expr)` and return value with `result`.
- `invariant <expr>`: Checked when a native program constructs the struct or assigns directly to one of its fields, including assignments inside methods. A violation raises `E3014`.
- Integer `/`, `%` and `/=` raise `E3020` for a zero divisor in native code.
- Arithmetic on a sized integer narrower than 64 bits (`i8`–`i32`, `u8`–`u32`) and a conversion to one raise `E3021` (`integer_overflow`) when the result is outside the type's range.
- `test "<name>" { ... }`: Co-located unit tests using `assert <expr>`. A test that does not compile (an error inside its block, or a construct code generation does not support) fails alone with its diagnostic; the other tests still run. An error outside every test stops the run.

```avocet
pub fn withdraw(balance: mut i64, amount: i64) -> i64
    requires amount > 0
    requires balance >= amount
    ensures  balance == old(balance) - amount
    ensures  result == balance
{
    balance -= amount
    return balance
}

test "withdraw updates balance" {
    let mut b = 1000
    assert withdraw(b, 400) == 600
    assert b == 600
}
```

---

## 6. Concurrency, Resource Cleanup & Heterogeneous Parallelism

### 6.1. Structured Concurrency & `defer`

The native backend generates coroutine frames for supported word-sized values, including integers, booleans, strings, and native heap layouts. `await f()` drives the callee's poll loop on the calling thread. `task.sleep_ms(n)` suspends the frame for a positive duration, and `task.is_cancelled()` reads the current task token. Native task calls accept inline closures with immutable captures and support non-suspending `defer` bodies. `check` reports `E4017` for unsupported native types and operations.

- Spawn async tasks **only** inside `task.scope(|s| ...)`. Orphan tasks escaping a scope are rejected at compile time (`E2044`).
- Objects crossing an `s.spawn(...)` boundary are automatically promoted from non-atomic (`kind=00`) to atomic (`kind=01`) RC.
- `s.cancel()` requests cancellation of all children. A child's `Err` also requests cancellation of its siblings. Scope exit cancels outstanding tasks and waits for their cleanup. Cancellation is cooperative at suspension points.
- `defer <expr|block>` runs in LIFO order on scope exit (normal return, `?` error propagation, or task cancellation).
- `task.timeout(ms, || ...)` cancels and joins its callback on expiry. Native fallible callbacks use `str` or an enum with a `Timeout(str)` variant as their error type.
- `std.fs.read_text_async(path)` and `std.fs.write_text_async(path, text)` perform blocking filesystem operations on the worker pool and preserve the corresponding synchronous functions' `Result` types.
- Native `std.net` provides TCP and TLS listeners and streams. Native `std.http` provides HTTP/1.1 and HTTP/2 clients and servers. Socket waits participate in task cancellation and fallible operations return `Result<T, str>`. See the [networking API](../../stdlib/std/network.md).

```avocet
pub async fn fetch_pair(u1: str, u2: str) -> Result<(str, str), str> {
    return await task.scope(|s| async {
        let t1 = s.spawn(|| std.http.get_text(u1))
        let t2 = s.spawn(|| std.http.get_text(u2))
        return Ok((await t1?, await t2?))
    })
}
```

### 6.2. MLIR Data Parallelism (`std.par`) — CPU SIMD & GPU Offload

Use `std.par` (`map`, `zip_map`, `reduce`) for compute kernels. The MLIR backend lowers these to CPU SIMD (AVX/NEON) or GPU kernels.

- **GPU Kernel Safety Rule (`E5010: dynamic_rc_in_kernel`):** Closures passed to `std.par.*` must remain pure and allocation-free (no dynamic heap RC or string formatting).
  - **Allowed:** numeric list elements, captured scalars, scalar arithmetic, and calls to functions that follow the same rules.
  - **Rejected:** strings, list/map/struct/tuple/closure/`Some`/`Ok` construction, captured heap values, `print`, C/Python calls, closure calls, and nested `std.par`.
  - **Fix for captured heap reads:** read the scalar on the host first (`let g_scale = g.scale`); the `E5010` patch does this automatically.
- **GPU Outlining:** `avocet emit-mlir --gpu` moves element-wise kernels into a `gpu.module` and emits:
  - NVIDIA PTX (`--emit-ptx`, `--emit-nvvm`);
  - SPIR-V for Vulkan/WebGPU (`--emit-spirv`);
  - Metal (`--emit-msl`; no `f64`).

  CPU SIMD and GPU scale-add and affine maps round multiplication and addition separately. Reductions can accumulate in a different order from a scalar loop. Kernels without a GPU lowering stay on CPU.
- **Pair with `requires`:** Add length-equality preconditions so MLIR eliminates inner loop bounds checks.

```avocet
pub fn scale_add(a: [f32], b: [f32], alpha: f32) -> [f32]
    requires a.len == b.len
{
    return std.par.zip_map(a, b, |x, y| alpha * x + y)
}
```

---

- **Native fat binary.** `avocet build --fat <file-or-project>` embeds the outlined PTX, SPIR-V, and available MSL alongside the CPU program. `avocet run --fat` builds and runs it. The HAL can route eligible element-wise kernels to a GPU at 64 KiB of input and output on discrete devices or 16 KiB on unified devices. Driver errors and GPU OOM fall back to CPU execution. Set `AVOCET_BACKEND=cpu` to use the CPU directly. `--strict-gpu` attempts eligible, nonempty kernels regardless of size and reports dispatch failure with exit status `102`.

### Current backend limitations

Native `check` reports `E4017` for unsupported map and closure layouts, mutable closure captures, and unsupported async execution constructs. Map values and closure environments support word-sized scalars, strings, scalar and string lists, native maps, callable values, and Python handles. Map iteration remains outside native code generation. Collection adapters and inline `std.par` kernels support their documented lambda forms. `await` outside an async function or block is `E4018`. Core WebAssembly supports scalar function exports. Unsupported target operations fail the build.

With `AVOCET_STRICT_ALLOC_AUDIT=1`, `avocet check` reports heap-using bodies selected for the tree emitter. It emits `E4017` when the body has a `u64` binding or return type and `W4019` for other tree bodies with heap values. The warning preserves execution through the existing backend.

## 7. Zero-Cost C & Python FFI

### 7.1. C FFI (`use c`)

Import C headers directly—no manual `extern "C"` wrappers required.

- Wrap raw C calls in `ffi { ... }`. Avocet automatically pins passed buffers (`flags.pinned = 1`) for the duration of the call.
- **Null check mandatory (`E6022`):** C pointers map to `ffi.Ptr<T>?`. Unwrap with `?` or `??`.
- **Non-escaping views (`E6010`):** Foreign memory wrapped in `ffi.View<T>` cannot be stored in structs or returned. Call `.to_owned()` to copy into Avocet heap memory.
- **Synchronous callbacks:** A C function declared as `int64_t invoke(int64_t (*callback)(void *, int64_t), void *context, int64_t value)` accepts `ffi { c.invoke(closure, value) }` for a `fn(i64) -> i64` value. Avocet provides the context and pins captured strings and lists during the call. C must call back on the calling thread before returning and must not retain the callback or context. Python accepts ordinary converted arguments and does not receive an owning reference to an Avocet closure.
- **Resource cleanup (`W6030`):** Always pair C handle creators (`*_open`, `*_create`, `malloc`) with `defer ffi { ... }`.
- **Async/long-lived C pointers:** Use `let guard = ffi.pin(buf)` (`ffi.PinGuard<T>`) when C retains a pointer past the call boundary. Release it with `defer guard.release()` (`W6030` otherwise).
- **Pinning rules (RFC-0004):** (1) arguments of a foreign call are pinned for the call and their `drop` is delayed until after it; (2) a pinned object is never FBIP-reused or freed in place — a re-entrant mutation copies it first (CoW) and the old buffer is freed at the final unpin; (3) `ffi.View<T>` is second-class (no struct field, return, or `Ok`/`Some` payload); (4) `ffi.pin` guards outlive the call until `release()`.
- **Diverging `return` expression:** `return [expr]` may appear where a value is expected, e.g. `let p = ffi { c.getenv(k.as_c_str()) } ?? return none` — the `E6022` auto-patch emits exactly this guard.
- **Header projection (Week 42):** `use c` scans prototypes, `typedef` chains, integer `#define`s / enumerators (`sqlite.SQLITE_ROW` folds to an `i32` literal) and `c_layout` structs (`p.field` reads a scalar or pointer field through `ffi.Ptr<S>`; pointer fields are `ffi.Ptr<T>?`). `long` / `size_t` follow the target data model (LP64 / LLP64 / ILP32). Pass `none` for an optional C pointer argument (`NULL`).
- **Codegen & linking:** calls use the platform C ABI with no generated wrapper. `ffi.Ptr<T>?` is a raw pointer (`0` = `none`); `s.as_c_str()` is zero-copy (strings are NUL-terminated; literals point into static data). The library defaults to the header stem (`sqlite3.h` → `-lsqlite3`). Override it with `avocet build|run|test -l <lib> -L <dir>`, and add header paths with `-I <dir>` or `AVOCET_C_INCLUDE_PATH`. Not yet supported in codegen: variadic functions, structs passed by value, and passing Avocet lists to C.
- **MCP:** `avocet_query_symbol("c:sqlite3.h:sqlite3_open")` returns the C prototype, the projected Avocet signature, nullability, and the paired `defer` release. `c::sqlite3.h::sqlite3_open` (and `py::numpy::mean`) is accepted as the same query.

```avocet
use c "sqlite3.h" as sqlite

pub fn sqlite_ver(path: str) -> Result<str, DbError> {
    let mut db: ffi.Ptr<sqlite.sqlite3>? = none
    let rc = ffi { sqlite.sqlite3_open(path.as_c_str(), ffi.addr_of(db)) }
    let handle = db ?? return Err(DbError.OpenFailed(rc))
    defer ffi { sqlite.sqlite3_close(handle) }

    let raw = ffi { sqlite.sqlite3_libversion() } ?? return Err(DbError.Unknown)
    return Ok(ffi.c_str_view(raw).to_owned())
}
```

### 7.2. Python FFI (`use py`)

Calls CPython in-process via C-API. All Python exceptions map to `Result<T, PyError>` (propagate with `?`).

- **CPU buffers.** `py.as_buffer(data)?` exports a read-only, zero-copy PEP 3118 view of a numeric or boolean list. `py.as_writable_buffer(data)?` exports a contiguous writable snapshot with each element stored at the width of its original type. Python can retain and modify the snapshot independently of the Avocet list. Both functions return `Result<py.Object, PyError>`. [Writable buffer example](../examples/ffi/writable_buffer.avo)
- **DLPack tensors.** `py.to_dlpack(data)?` creates an owned CPU tensor from a numeric list, regardless of the compute backend. `py.from_dlpack(value)?` returns a one-shot provider over the original CPU or CUDA allocation. `py.dlpack_to_list(value)?` materializes a dense one-dimensional tensor as a host list. Use `std.tensor.Tensor<T>` for shaped tensors, broadcasting, matrix multiplication, and explicit CUDA placement. [Tensor API](../../stdlib/std/tensor.md)
- **Thread Isolation:** Never send raw `py.Object` directly across `task.scope` `spawn` boundaries; convert to Avocet value types or wrap with `py.Shared<T>`.
- **Stub typing (Week 43):** `use py "m"` reads the module's `.pyi` stubs: next to the file, `-I` dirs, `AVOCET_PY_STUB_PATH`, then the host interpreter's `sys.path`, so packages that ship stubs (NumPy) work as installed. Overloads, PEP 695 generics and re-exports (`from numpy._core.fromnumeric import mean`) are followed. Every call and attribute read (`math.pi?`) returns `Result<T, PyError>`. `T` comes from the stub (`float` → `f64`, `int` → `i64`, `bool`, `str`, `None` → `()`, `list[float]` → `[f64]`); when the stub gives no single type, the context picks it (`let m: f32 = np.mean(a)?`); otherwise it is `py.Object`. Diagnostics: `E4002` (name not in the stub), `E4003` (positional arity), `E4001` (argument type or not convertible). Modules without stubs are called dynamically.
- **Values:** arguments convert from their static Avocet types: numbers, `bool`, `str`, lists of those (copied into Python lists), and `py.Object`. `py.Object` methods: `attr(name)`, `to_f64()`, `to_f32()`, `to_i64()`, `to_bool()`, `to_str()`, `to_f64_list()`, `to_i64_list()`, `len()`, each returning `Result<_, PyError>`. `PyError` has `type_name()` and `message()`. Built-ins: `py.as_buffer(xs)`, `py.eval(src)`, `py.available()`, `py.free_threaded()`, `py.version()`.
- **Runtime.** CPython is loaded when the program runs through `AVOCET_PYTHON_LIB` or an interpreter found through `AVOCET_PYTHON` / `python3` / `python`. Calls and native object destruction attach to CPython and acquire the GIL on builds that enable it. A `memoryview` keeps its backing list pinned while views are open. The ownership path inserts Perceus drops for `py.Object` and `PyError` when the body supports native CFG lowering. Not yet supported: keyword arguments and calling methods on a `py.Object`.
- **MCP:** `avocet_query_symbol("py:numpy:mean")` returns the stub overloads and the projected Avocet call signature.

```avocet
use py "numpy" as np
use py "torch" as torch

pub fn z_score(data: [f32]) -> Result<[f32], PyError>
    requires data.len > 0
{
    let arr = py.as_buffer(data)?
    let mean: f32 = np.mean(arr)?
    let sd: f32 = np.std(arr)?
    if sd == 0.0 { return Ok(data) }
    return Ok(std.par.map(data, |x| (x - mean) / sd))
}

pub fn torch_gelu(data: [f32]) -> Result<py.Object, PyError> {
    let input = py.to_dlpack(data)?
    let tensor: py.Object = torch.from_dlpack(input)?
    let output: py.Object = torch.nn.functional.gelu(tensor)?
    return py.from_dlpack(output)
}
```

---

## 8. Forbidden Patterns (Anti-Hallucination Checklist)

| Forbidden (Other Languages) | Correct Avocet | Error / Reason |
| :--- | :--- | :--- |
| `fn f<'a>(x: &'a str)` | `fn f(x: str)` | No lifetimes or `&` syntax |
| `std::fs::read` / `Unit::Kelvin` | `std.fs.read` / `Unit.Kelvin` | Never use `::` |
| `if a && !b \|\| c` | `if a and not b or c` | Word operators only |
| `null` / `nil` / `None` | `none` (with type `T?`) | Lowercase `none` only |
| `try { ... } catch (e) { ... }` | `match res { Ok(v) => ... Err(e) => ... }` | No exceptions |
| `let x = 10;` | `let x = 10` | No semicolons |
| `class Sub extends Base` | `struct` + `trait` + `impl` | Composition only |
| `let f: f64 = int_val` | `let f: f64 = f64(int_val)` | No implicit casts |
| Assigning to an immutable parameter | `let mut local = input`, then update `local` | `E2042`. A `mut` parameter writes into the caller's value |
| Using `value: T?` or `Result<T, E>` as `T` | Use `??` with the fallback required by the task, or `?` when propagation is required and the return type supports it | `E4001`. The suggested default is a placeholder |
| `return ffi.c_str_view(p)` | `return ffi.c_str_view(p).to_owned()` | `E6010` view escape |
| `std.par.map(xs, \|x\| "{x}")` | Keep `std.par` pure / scalar only | `E5010` dynamic RC in kernel |
| `", ".join(xs)` / `xs.sort()` / `s.length()` | `xs.join(", ")` / `xs.sorted()` / `s.len` | `E4008` (rename patch where safe) |
| `return` / `?` inside a `map`/`filter` closure | Use a `for` loop | `E4015` closure control flow |
| Deleting `requires`/`invariant` to pass | Add caller guard or fix logic | `W9001` contract weakened |

---

## 9. AI Agent MCP Self-Healing Protocol

`avocet spec` prints the exact embedded `avocet://spec/compact` resource to stdout without a network connection or MCP session.

1. **Query before coding:** Call `avocet_query_symbol` for standard library, C headers (`"c:header.h:fn"`), or Python modules (`"py:mod:fn"`) before guessing signatures.
2. **Validate in memory first:** Before writing to disk, call `avocet_check(files, include_patches=true)` to receive AI-JSON diagnostics.
3. **Apply deterministic patches:** Consider the latest `safe_auto_apply: true` patches first. Pass `<diagnostic.id>:<patch.patch_id>` to `avocet_apply_patch` when the edit preserves the required behavior. A `review_unsupported_operation` patch contains guidance for manual review. Review edits that change a public signature, choose a fallback, or affect arithmetic semantics against the task.
4. **Escalation guardrail:** If the same `(file, code, line)` error repeats twice or `escalation_recommended: true` is returned, stop guessing and ask the user with a structured summary.
5. **Verify before saving:** Run `avocet_run_tests` to confirm inline `test` blocks and `ensures` postconditions pass before committing to disk.
