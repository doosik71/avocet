#!/usr/bin/env python3
"""Run the Week 72 public example and demo gate on Linux x86_64."""

import argparse
from contextlib import closing
import http.client
import json
import math
import os
from pathlib import Path
import platform
import re
import selectors
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory

import numpy
from wasm.host_component import call, instance


ROOT = Path(__file__).resolve().parents[1]
EXAMPLES = ROOT / "docs/examples"
PROFILES = ("debug", "release")
REPEATS = 3
TOLERANCE = 1e-6
SERVER = EXAMPLES / "recipes/15-loopback-server.avo"
NUMPY_INPUT = [2.0, 4.0, 4.0, 4.0, 5.0, 5.0, 7.0, 9.0]
NUMPY_EXPECTED = [-1.5, -0.5, -0.5, -0.5, 0.0, 0.0, 1.0, 2.0]
GPU_INPUT = [(x, 0.5, 2.0) for x in (1.0, 2.0, 3.0, 4.0)]
GPU_EXPECTED = [2.5, 4.5, 6.5, 8.5]
OUTPUTS = {
    "hello": "Hello, Avocet!",
    "01-recursion": "6! = 720",
    "06-dot-product": "dot=21",
    "07-order-quote": "total=19",
    "08-explicit-conversion": "3",
    "09-text-report": (
        "skip dave\nalice |  12|000c\ncarol |   7|0007\nbob   |   7|0007\n"
        "ALICE CAROL BOB\ntotal=26 max=12\nbrown,fox,quick,the 3.142 2.5\n"
        "len=2 stale=false reused=true gen=2\ndangling=true"
    ),
    "10-arena-cycle": "cycle sum=40",
    "11-file-report": (
        "file=requests.csv ext=csv entries=5\ntotal=350ms slow=search,search,upload\n"
        "listing=requests.csv\nmissing=NotFound\ncleaned=true exists=false"
    ),
    "13-fetch-dashboard": "/profile /alerts",
    "14-register-user": "registered user 1",
    "function-values": "42",
    "map-lookup": "9",
    "task-scope": "42",
}


def run(*args, env=None):
    result = subprocess.run(args, cwd=ROOT, env=env, capture_output=True, text=True, timeout=90)
    if result.returncode:
        raise RuntimeError(f"{args} exited {result.returncode}\n{result.stdout}{result.stderr}")
    return result


def check(avocet, source):
    report = json.loads(run(avocet, "check", "--error-format=ai-json", source).stdout)
    assert report["status"] == "ok" and report["summary"]["errors"] == 0, report
    assert all(item["code"] != "E4017" for item in report["diagnostics"]), report


def inline_tests(avocet, source):
    result = run(avocet, "test", source)
    assert re.search(r"\b[1-9]\d* passed; 0 failed\b", result.stdout), result.stdout


def build(avocet, source, output, profile, *flags, require_llvm=False):
    options = ("--release",) if profile == "release" else ()
    result = run(avocet, "build", *options, *flags, "-o", output, source)
    assert output.is_file(), output
    if profile == "debug":
        assert "Built [debug]" in result.stdout, result.stdout
        return "Cranelift"
    if "[LLVM -O3:" in result.stdout:
        return "LLVM -O3"
    assert not require_llvm, f"{source}: {result.stdout}{result.stderr}"
    assert "Cranelift" in result.stdout + result.stderr, result
    return "Cranelift fallback"


def log(demo, target, backend, repetitions, result):
    print(json.dumps(dict(demo=demo, target=target, backend=backend,
                          repetitions=repetitions, result=result)), flush=True)


def check_values(actual, expected):
    assert len(actual) == len(expected), (actual, expected)
    assert all(math.isclose(a, e, rel_tol=0, abs_tol=TOLERANCE)
               for a, e in zip(actual, expected)), (actual, expected)


def vectors(lines, count, length):
    assert len(lines) == count * (length + 1), lines
    for offset in range(0, len(lines), length + 1):
        assert int(lines[offset]) == length, lines
        yield [float(value) for value in lines[offset + 1:offset + 1 + length]]


def public_examples(avocet, work):
    observed = set()
    for directory in ("tutorials", "recipes"):
        for source in sorted((EXAMPLES / directory).glob("*.avo")):
            if source == SERVER:
                continue  # The external client drives this executable below.
            check(avocet, source)
            inline_tests(avocet, source)
            executable = bool(re.search(r"^pub fn main\(", source.read_text(), re.M))
            assert executable == (source.stem in OUTPUTS), source
            observed.add(source.stem)
            for profile in PROFILES:
                if not executable:
                    build(avocet, source, work / f"{source.stem}.o", profile, "--emit-obj")
                    continue
                binary = work / source.stem
                build(avocet, source, binary, profile)
                output = run(binary).stdout.strip()
                expected = OUTPUTS[source.stem]
                if source.stem == "11-file-report":
                    # The elapsed-time observation can vary with the runner's load.
                    output = re.sub(r" fast=(true|false)$", "", output)
                assert output == expected, (source, profile, output)
    assert OUTPUTS.keys() <= observed, OUTPUTS.keys() - observed
    packages = work / "packages"
    shutil.copytree(EXAMPLES / "packages", packages, ignore=shutil.ignore_patterns("Avocet.lock"))
    check(avocet, packages / "pricing")
    inline_tests(avocet, packages / "pricing")
    check(avocet, packages / "checkout")
    inline_tests(avocet, packages / "checkout")
    for profile in PROFILES:
        binary = work / "checkout"
        build(avocet, packages / "checkout", binary, profile)
        assert run(binary).stdout.strip() == "total=17"
    wasm = work / "hello.wasm"
    run(avocet, "build", "--target=wasm32-wasip2", "-o", wasm, EXAMPLES / "tutorials/hello.avo")
    hello = run(sys.executable, "-B", ROOT / "tests/wasm/host_component.py", "command",
                wasm.with_suffix(".component.wasm"))
    assert hello.stdout.strip() == OUTPUTS["hello"], hello.stdout
    print(f"Public examples passed: {len(observed)} tutorial/recipe sources and checkout/pricing", flush=True)


def http_demo(avocet, work):
    check(avocet, SERVER)
    cases = [("/health", 200, b"ready"), ("/missing", 404, b"not found")]
    for profile in PROFILES:
        binary = work / "loopback-server"
        backend = build(avocet, SERVER, binary, profile)
        with subprocess.Popen([binary], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as server:
            try:
                with selectors.DefaultSelector() as ready:
                    ready.register(server.stdout, selectors.EVENT_READ)
                    assert ready.select(15), "loopback server did not announce its address"
                host, port = server.stdout.readline().strip().rsplit(":", 1)
                assert host == "127.0.0.1", host
                for _ in range(REPEATS):
                    for path, status, body in cases:
                        with closing(http.client.HTTPConnection(host, int(port), timeout=5)) as client:
                            client.request("GET", path)
                            response = client.getresponse()
                            assert (response.status, response.read()) == (status, body), path
                with closing(http.client.HTTPConnection(host, int(port), timeout=5)) as client:
                    client.request("GET", "/stop")
                    try:
                        client.getresponse()
                    except http.client.RemoteDisconnected:
                        pass
                    else:
                        raise AssertionError("expected the shutdown connection to close")
                stdout, stderr = server.communicate(timeout=15)
                assert server.returncode == 0 and not stdout and not stderr, (stdout, stderr)
            finally:
                if server.poll() is None:
                    server.kill()
        log("http", profile, backend, REPEATS,
            {"responses": [[status, body.decode()] for _, status, body in cases], "exit": 0})


def portable(avocet, work, demo, source, export, inputs, expected):
    # Use the same scalar function body for the native driver and the WIT export.
    native = work / f"{demo}.avo"
    calls = []
    for index, row in enumerate(inputs):
        names = [f"arg_{index}_{column}" for column in range(len(row))]
        calls.extend(f"    let {name}: f32 = {value!r}" for name, value in zip(names, row))
        calls.append(f"    print({export}({', '.join(names)}))")
    native.write_text(source.read_text() + "\npub fn main() {\n" + "\n".join(calls) + "\n}\n")
    check(avocet, native)
    for profile in PROFILES:
        binary = work / f"{demo}-scalar"
        backend = build(avocet, native, binary, profile, require_llvm=profile == "release")
        for _ in range(REPEATS):
            actual = [float(x) for x in run(binary).stdout.splitlines()]
            check_values(actual, expected)
        log(demo, profile, backend, REPEATS, actual)
    wasm = work / f"{demo}.wasm"
    run(avocet, "build", "--target=wasm32-wasip2", "-o", wasm, source)
    interface = f"avocet:{source.stem.replace('_', '-')}/exports@0.1.0"
    store, app = instance(str(wasm.with_suffix(".component.wasm")))
    with store:
        for _ in range(REPEATS):
            actual = [call(store, app, interface, export.replace("_", "-"), *row) for row in inputs]
            check_values(actual, expected)
    log(demo, "wasm32-wasip2", "Wasmtime WIT", REPEATS, actual)


def numpy_demo(avocet, work):
    source = EXAMPLES / "ffi/numpy_normalize.avo"
    check(avocet, source)
    inline_tests(avocet, source)
    for profile in PROFILES:
        binary = work / "numpy"
        backend = build(avocet, source, binary, profile)
        for _ in range(REPEATS):
            version, *lines = run(binary).stdout.splitlines()
            assert version.startswith("python 3."), version
            actual, = vectors(lines, 1, len(NUMPY_EXPECTED))
            check_values(actual, NUMPY_EXPECTED)
        log("numpy", profile, f"{backend} + CPython/NumPy {numpy.__version__}", REPEATS, actual)
    portable(avocet, work, "numpy-portable", EXAMPLES / "ffi/normalize_value.avo", "normalize_value",
             [(x, 5.0, 2.0) for x in NUMPY_INPUT] + [(3.0, 3.0, 0.0), (0.1, 0.0, 2.0)],
             NUMPY_EXPECTED + [3.0, 0.05])


def gpu_demo(avocet, work):
    source = EXAMPLES / "gpu/scale_add.avo"
    check(avocet, source)
    inline_tests(avocet, source)
    portable(avocet, work, "gpu-portable", EXAMPLES / "gpu/scale_add_cpu.avo",
             "scale_add_value", GPU_INPUT, GPU_EXPECTED)
    env = dict(os.environ, AVOCET_BACKEND="vulkan", AVOCET_HAL_TRACE="1")
    for profile in PROFILES:
        binary = work / "gpu"
        backend = build(avocet, source, binary, profile, "--strict-gpu")
        result = run(binary, env=env)
        for actual in vectors(result.stdout.splitlines(), REPEATS, len(GPU_EXPECTED)):
            check_values(actual, GPU_EXPECTED)
        dispatches = [json.loads(line) for line in result.stderr.splitlines() if line.startswith("{")]
        assert len(dispatches) == REPEATS, result.stderr
        for event in dispatches:
            assert (event["event"], event["operation"], event["backend"], event["outcome"],
                    event["fallback_reason"], event["elements"]) == (
                        "avocet_hal", "dispatch", "vulkan", "gpu", None, len(GPU_EXPECTED)), event
        icd = Path(os.environ.get("VK_ICD_FILENAMES", ""))
        driver = "Vulkan (lavapipe software)" if icd.name.startswith("lvp_icd") else "Vulkan"
        log("gpu", profile, f"{backend} + {driver}", REPEATS, actual)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("avocet", type=Path)
    args = parser.parse_args()
    if platform.system() != "Linux" or platform.machine() != "x86_64":
        parser.error(f"expected Linux x86_64, found {platform.platform()}")
    if sys.flags.optimize:
        parser.error("run the verification with Python assertions enabled")
    os.environ["AVOCET_PYTHON"] = sys.executable
    avocet = args.avocet.resolve(strict=True)
    with TemporaryDirectory(prefix="avocet-freeze-") as scratch:
        for gate in (http_demo, numpy_demo, gpu_demo, public_examples):
            gate(avocet, Path(scratch))
    print("Week 72 gate passed: 12 demo paths, 0 skipped", flush=True)


if __name__ == "__main__":
    main()
