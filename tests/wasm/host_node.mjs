// Week 38 Zero-Wrapper Node.js Host for Avocet WebAssembly (`wasm32-wasip2`) Component
// Usage: node tests/wasm/host_node.mjs <path/to/math_wallet.wasm> <path/to/math_wallet.wit>

import assert from "node:assert/strict";
import fs from "node:fs";

const [wasmPath, witPath] = process.argv.slice(2);
assert.ok(wasmPath, "usage: node host_node.mjs <wasm> <wit>");

const wasmBytes = fs.readFileSync(wasmPath);
assert.equal(WebAssembly.validate(wasmBytes), true, "WebAssembly.validate failed");

const module = await WebAssembly.compile(wasmBytes);
// Verify embedded `avocet.wit` custom section matches generated `.wit` file
const witSections = WebAssembly.Module.customSections(module, "avocet.wit");
assert.equal(witSections.length, 1, "expected 1 embedded avocet.wit custom section");
const embeddedWit = new TextDecoder().decode(witSections[0]);
if (witPath) {
  const diskWit = fs.readFileSync(witPath, "utf8");
  assert.equal(embeddedWit, diskWit, "embedded WIT custom section must match .wit file");
}
assert.ok(embeddedWit.includes("record point2-d") || embeddedWit.includes("record point2d"));
assert.ok(embeddedWit.includes("enum currency"));
assert.ok(embeddedWit.includes("variant payment-status"));

// Instantiate with zero JS wrapper glue!
const { exports } = await WebAssembly.instantiate(module, {});

assert.ok(exports.memory instanceof WebAssembly.Memory, "expected exported linear memory");
assert.equal(typeof exports.cabi_realloc, "function", "expected Canonical ABI cabi_realloc");

// Test both Avocet snake_case and WIT kebab-case exports
assert.equal(exports.add_i64(17n, 25n), 42n);
assert.equal(exports["add-i64"](100n, -58n), 42n);

assert.ok(Math.abs(exports.weighted_score(10.0, 2.5, 3.0) - 32.5) < 1e-12);
assert.ok(Math.abs(exports["weighted-score"](4.0, 1.0, 2.5) - 11.0) < 1e-12);

assert.equal(exports.sum_upto(100n), 5050n);
assert.equal(exports.fibonacci(10n), 55n);
assert.equal(exports.safe_withdraw(1000n, 400n), 600n);

// Struct allocation + field load using single-threaded non-atomic Perceus RC in linear memory
assert.equal(exports.make_and_sum_point(7n, 3n), 73n);

// Verify Canonical ABI `cabi_realloc` allocates 8-byte aligned linear memory
const ptr1 = exports.cabi_realloc(0, 0, 8, 32);
const ptr2 = exports.cabi_realloc(0, 0, 8, 32);
assert.ok(ptr1 >= 65536 && ptr1 % 8 === 0, `unexpected ptr1=${ptr1}`);
assert.equal(ptr2, ptr1 + 32, `unexpected ptr2=${ptr2}`);

// Verify runtime contract enforcement traps cleanly via WASM `unreachable`
let trapped = false;
try {
  exports.safe_withdraw(100n, 500n);
} catch (err) {
  trapped = err instanceof WebAssembly.RuntimeError;
}
assert.equal(trapped, true, "expected WebAssembly.RuntimeError when balance < amount");

console.log(
  JSON.stringify({
    host: `node-${process.version}`,
    status: "ok",
    add_i64: Number(exports.add_i64(17n, 25n)),
    weighted_score: exports.weighted_score(10.0, 2.5, 3.0),
    sum_upto_100: Number(exports.sum_upto(100n)),
    fib_10: Number(exports.fibonacci(10n)),
    safe_withdraw: Number(exports.safe_withdraw(1000n, 400n)),
    point_sum: Number(exports.make_and_sum_point(7n, 3n)),
    contract_trap_verified: trapped,
  })
);
