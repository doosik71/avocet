#!/usr/bin/env python3
"""Week 38 Zero-Wrapper Python (wasmtime) Host for Avocet WebAssembly Component.

Usage:
    python tests/wasm/host_python_wasmtime.py <path/to/math_wallet.wasm>
"""

import json
import sys

import wasmtime


def main() -> None:
    if len(sys.argv) < 2:
        raise SystemExit("usage: host_python_wasmtime.py <path/to/math_wallet.wasm>")

    wasm_path = sys.argv[1]
    store = wasmtime.Store()
    module = wasmtime.Module.from_file(store.engine, wasm_path)
    instance = wasmtime.Instance(store, module, [])
    exports = instance.exports(store)

    assert exports["add_i64"](store, 17, 25) == 42
    assert exports["add-i64"](store, 100, -58) == 42
    assert abs(exports["weighted_score"](store, 10.0, 2.5, 3.0) - 32.5) < 1e-12
    assert exports["sum_upto"](store, 100) == 5050
    assert exports["fibonacci"](store, 10) == 55
    assert exports["safe_withdraw"](store, 1000, 400) == 600
    assert exports["make_and_sum_point"](store, 7, 3) == 73

    trapped = False
    try:
        exports["safe_withdraw"](store, 100, 500)
    except wasmtime.Trap:
        trapped = True
    assert trapped, "expected wasmtime.Trap when contract fails"

    print(
        json.dumps(
            {
                "host": "python-wasmtime",
                "status": "ok",
                "add_i64": 42,
                "sum_upto_100": 5050,
                "fib_10": 55,
                "safe_withdraw": 600,
                "point_sum": 73,
                "contract_trap_verified": trapped,
            }
        )
    )


if __name__ == "__main__":
    main()
