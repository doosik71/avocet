#!/usr/bin/env python3
"""Generate source/Avocet pairs and admit samples only after MCP verification."""

import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import tempfile

from corpus import MAX_SAMPLES, samples
from transpile import DEFAULT_AVOCET, DEFAULT_RUST_SOURCE, EXE, ConversionError, convert, format_files, literal

BATCH_SIZE = 24


def json_line(value):
    return json.dumps(value, ensure_ascii=False, sort_keys=True) + "\n"


def source_literal(value):
    return literal(value)[0]


def run_rust_oracle(batch, scratch, rustc):
    if not batch:
        return []
    code = []
    calls = []
    for index, sample in enumerate(batch):
        code.append(f"mod case_{index} {{\n{sample['source']}}}")
        for args in sample["inputs"]:
            arguments = ", ".join(map(source_literal, args))
            calls.append(f'    println!("{{}}", case_{index}::{sample["family"]}({arguments}));')
    source = scratch / "oracle.rs"
    binary = scratch / f"oracle{EXE}"
    source.write_text("\n".join([*code, "fn main() {", *calls, "}"]), encoding="utf-8")
    subprocess.run(
        [rustc, "--edition=2024", "-C", "overflow-checks=yes", str(source), "-o", str(binary)],
        check=True, timeout=120,
    )
    proc = subprocess.run([str(binary)], check=True, capture_output=True, encoding="utf-8", timeout=30)
    results = [json.loads(line) for line in proc.stdout.splitlines()]
    if len(results) != len(calls):
        raise ConversionError("Rust oracle returned an unexpected number of results")
    return results


def translated_samples(batch, scratch, rustc, rust_source):
    # Only built-in synthetic source templates are executed by either oracle.
    rust_results = iter(run_rust_oracle(
        [sample for sample in batch if sample["language"] == "rust"], scratch, rustc,
    ))
    for sample in batch:
        family = sample["family"]
        if sample["language"] == "python":
            namespace = {}
            exec(compile(sample["source"], sample["id"], "exec", optimize=0), namespace)
            results = [namespace[family](*args) for args in sample["inputs"]]
            suffix = ".py"
        else:
            results = [next(rust_results) for _ in sample["inputs"]]
            suffix = ".rs"
        try:
            avocet = convert(sample["source"], suffix, rust_source, sample["id"])
        except ConversionError as error:
            raise ConversionError(f"{sample['id']}: {error}") from error
        tests = [f'test "{sample["id"]} matches source" {{']
        for args, expected in zip(sample["inputs"], results):
            arguments = ", ".join(map(source_literal, args))
            tests.append(f"    assert {family}({arguments}) == {source_literal(expected)}")
        tests.append("}")
        yield {
            **sample,
            "avocet": avocet,
            "expected": results,
            "test": "\n".join(tests) + "\n",
            "file": f"avo/{sample['id']}.avo",
        }


def rpc(method, params, request_id=None):
    message = {"jsonrpc": "2.0", "method": method, "params": params}
    if request_id is not None:
        message["id"] = request_id
    return message


def call_tool(name, args, request_id):
    return rpc("tools/call", {"name": name, "arguments": args}, request_id)


def validate_batch(batch, avocet, scratch):
    files = [
        {"path": str(scratch / sample["file"]), "content": sample["avocet"] + "\n" + sample["test"]}
        for sample in batch
    ]
    payload = [
        rpc("initialize", {
            "protocolVersion": "2024-11-05", "capabilities": {},
            "clientInfo": {"name": "avocet-dataset", "version": "1"},
        }, 1),
        rpc("notifications/initialized", {}),
        call_tool("avocet_check", {"files": files, "include_patches": False}, 2),
        call_tool("avocet_run_tests", {"target_files": [file["path"] for file in files]}, 3),
    ]
    proc = subprocess.run(
        [str(avocet), "mcp"], input="".join(map(json_line, payload)), encoding="utf-8",
        cwd=scratch, capture_output=True, timeout=120,
    )
    if proc.returncode:
        raise ConversionError(f"MCP server exited with code {proc.returncode}: {proc.stderr.strip()}")
    replies = {}
    for line in proc.stdout.splitlines():
        response = json.loads(line)
        if "id" in response:
            replies[response["id"]] = response
    if "protocolVersion" not in replies.get(1, {}).get("result", {}):
        raise ConversionError("MCP initialization failed")
    for request_id, tool in ((2, "avocet_check"), (3, "avocet_run_tests")):
        response = replies.get(request_id, {})
        result = response.get("result", {})
        if result.get("isError") is not False:
            raise ConversionError(f"{tool} failed: {response or 'missing response'}")
        report = json.loads(result["content"][0]["text"])
        if report.get("status") != "ok":
            raise ConversionError(f"{tool} rejected the batch: {json.dumps(report)}")
    actual = {
        Path(result["file"]).name: (result["status"], result["passed"], result["failed"])
        for result in report["results"]
    }
    expected = {Path(file["path"]).name: ("ok", 1, 0) for file in files}
    if actual != expected or len(report["results"]) != len(files):
        raise ConversionError(f"MCP did not pass exactly one test per sample: {actual}")


def generate(output, count, seed, avocet, rust_source, rustc):
    if output.exists() or output.is_symlink():
        raise ConversionError(f"output path already exists: {output}")
    output.parent.mkdir(parents=True, exist_ok=True)
    # Keep the verified bundle on the destination filesystem for a single rename.
    with tempfile.TemporaryDirectory(prefix=".avocet-dataset-", dir=output.parent) as work:
        work = Path(work)
        bundle = work / "bundle"
        (bundle / "avo").mkdir(parents=True)
        candidates = list(samples(count, seed))
        hashes = set()
        assertions = 0
        languages = {"python": 0, "rust": 0}
        with (bundle / "pairs.jsonl").open("w", encoding="utf-8", newline="\n") as pairs:
            for offset in range(0, count, BATCH_SIZE):
                batch = list(translated_samples(
                    candidates[offset:offset + BATCH_SIZE], work, rustc, rust_source,
                ))
                files = [bundle / sample["file"] for sample in batch]
                for path, sample in zip(files, batch):
                    path.write_text(sample["avocet"], encoding="utf-8", newline="\n")
                format_files(avocet, files)
                for path, sample in zip(files, batch):
                    sample["avocet"] = path.read_text(encoding="utf-8")
                validate_batch(batch, avocet, bundle)
                for sample in batch:
                    code = sample["avocet"]
                    digest = hashlib.sha256(code.encode("utf-8")).hexdigest()
                    if digest in hashes:
                        raise ConversionError(f"duplicate target code: {sample['id']}")
                    hashes.add(digest)
                    languages[sample["language"]] += 1
                    assertions += len(sample["inputs"])
                    pairs.write(json_line(sample))
        summary = {
            "schema_version": 1, "seed": seed, "verified_samples": len(hashes),
            "verified_assertions": assertions, "languages": languages,
            "verification": ["avocet_check", "avocet_run_tests"],
        }
        (bundle / "manifest.json").write_text(json_line(summary), encoding="utf-8", newline="\n")
        bundle.rename(output)
    return summary


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="new directory for the verified dataset")
    parser.add_argument("--count", type=int, default=1024)
    parser.add_argument("--seed", type=int, default=67)
    parser.add_argument("--avocet", type=Path, default=DEFAULT_AVOCET)
    parser.add_argument("--rust-source", type=Path, default=DEFAULT_RUST_SOURCE)
    parser.add_argument("--rustc", default="rustc")
    args = parser.parse_args()
    if not 1 <= args.count <= MAX_SAMPLES:
        parser.error(f"--count must be between 1 and {MAX_SAMPLES}")
    rustc = str(Path(args.rustc).resolve()) if Path(args.rustc).is_file() else args.rustc
    try:
        summary = generate(
            args.output.absolute(), args.count, args.seed,
            args.avocet.resolve(), args.rust_source.resolve(), rustc,
        )
        print(json_line(summary), end="")
    except (OSError, ValueError, SyntaxError, subprocess.SubprocessError) as error:
        parser.exit(1, f"dataset: {error}\n")


if __name__ == "__main__":
    main()
