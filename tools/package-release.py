#!/usr/bin/env python3
"""Build a native release archive and optionally smoke-test the extracted copy."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import zipfile


ROOT = Path(__file__).resolve().parents[1]
TARGETS = (
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "riscv64gc-unknown-linux-gnu",
    "aarch64-apple-darwin",
    "x86_64-pc-windows-msvc",
)
DOCS = (
    "CHANGELOG.md",
    "docs/installation-guide.md",
    "docs/spec/avocet-spec.md",
    "docs/spec/avocet-spec.ko.md",
    "docs/spec/ai-json-v1.0.schema.json",
    "docs/reports/phase2-v0.1.0-beta.1.md",
    "docs/reports/phase3a-v0.1.0-beta.2.md",
    "docs/reports/phase3b-v0.1.0-beta.3.md",
    "docs/reports/phase4a-v0.1.0-beta.4.md",
)


def build(target, offline):
    flags = ["--locked", "--offline"] if offline else ["--locked"]
    artifacts = {}
    executable = None
    command = [
        "cargo", "build", *flags, "--release", "--target", target,
        "-p", "avocet-cli", "-p", "avocet-rt", "--message-format=json-render-diagnostics",
    ]
    with subprocess.Popen(command, cwd=ROOT, stdout=subprocess.PIPE, text=True, encoding="utf-8") as cargo:
        for line in cargo.stdout:
            event = json.loads(line)
            if event["reason"] == "compiler-message":
                sys.stderr.write(event["message"].get("rendered") or "")
            if event["reason"] != "compiler-artifact":
                continue
            name = event["target"]["name"]
            if name == "avocet" and event["executable"]:
                executable = Path(event["executable"])
            if {"lib", "rlib", "proc-macro"}.intersection(event["target"]["kind"]):
                artifacts.setdefault(name, set()).update(map(Path, event["filenames"]))
        if cargo.wait():
            raise RuntimeError("release cargo build failed")
    if executable is None:
        raise RuntimeError("cargo did not report the avocet executable")
    return executable, artifacts


def copy_runtime(runtime, executable, artifacts, target, offline):
    windows = target.endswith("windows-msvc")
    runtime.mkdir()
    if not windows:
        shutil.copy2(executable.parent / "libavocet_rt.a", runtime)
        return

    flags = ["--locked", "--offline"] if offline else ["--locked"]
    tree = subprocess.check_output(
        ["cargo", "tree", *flags, "-p", "avocet-rt", "--target", target,
         "--edges", "normal", "--prefix", "none", "--format", "{p}"],
        cwd=ROOT, text=True,
    )
    crates = {line.split()[0].replace("-", "_") for line in tree.splitlines() if line.strip()}
    for crate in sorted(crates):
        libraries = {
            path for path in artifacts.get(crate, ())
            if path.suffix in {".rlib", ".dll"} and path.is_file()
        }
        if not libraries:
            raise RuntimeError(f"missing Rust library for {crate}")
        # Cargo can report both a profile-root rlib and the same hashed artifact in deps.
        hashed = {path for path in libraries if path.parent.name == "deps"}
        for path in sorted(hashed or libraries):
            shutil.copy2(path, runtime)

    stamp = subprocess.check_output(["rustc", "-vV"], cwd=ROOT, text=True)
    (runtime / "rustc-version.txt").write_text(stamp, encoding="utf-8")


def create_archive(directory, windows, staging):
    if windows:
        archive = staging / f"{directory.name}.zip"
        with zipfile.ZipFile(archive, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=6) as output:
            for path in sorted(directory.rglob("*")):
                if path.is_file():
                    output.write(path, path.relative_to(staging).as_posix())
    else:
        archive = staging / f"{directory.name}.tar.gz"
        with tarfile.open(archive, "w:gz", compresslevel=6) as output:
            output.add(directory, arcname=directory.name)
    return archive


def smoke_test(archive, package, executable_name, version):
    # The working directory is outside the repository so link discovery can only
    # find the runtime next to the extracted CLI.
    with tempfile.TemporaryDirectory(prefix="avocet-release-smoke-") as temporary:
        location = Path(temporary)
        if archive.suffix == ".zip":
            with zipfile.ZipFile(archive) as input_archive:
                input_archive.extractall(location)
        else:
            with tarfile.open(archive, "r:gz") as input_archive:
                input_archive.extractall(location, filter="data")
        cli = location / package / executable_name
        env = os.environ.copy()
        for key in ("AVOCET_RT_DIR", "CARGO_TARGET_DIR"):
            env.pop(key, None)
        env.update(AVOCET_BACKEND="cpu", AVOCET_HAL_TRACE="1")

        def run(*args, expected=0):
            result = subprocess.run(
                [str(arg) for arg in args], cwd=location, env=env,
                text=True, encoding="utf-8", capture_output=True,
            )
            if result.returncode != expected:
                raise RuntimeError(f"{args} exited {result.returncode}:\n{result.stdout}{result.stderr}")
            return result

        banner = run(cli, "--version").stdout.strip()
        if not banner.endswith(f" {version}"):
            raise RuntimeError(f"unexpected package version: {banner}")
        run(cli, "test", ROOT / "tests/ui/pass/bank_ok.avo")
        example = ROOT / "docs/examples/gpu/scale_add.avo"
        program = location / ("scale_add.exe" if cli.suffix == ".exe" else "scale_add")
        run(cli, "build", "--release", "--fat", example, "-o", program)
        output = run(program)
        expected_output = "c[0] = 2.5\nc[3] = 8.5"
        if output.stdout.strip() != expected_output or "no_selected_gpu" not in output.stderr:
            raise RuntimeError(f"unexpected Fat Binary smoke result:\n{output.stdout}{output.stderr}")
        strict = run(cli, "run", "--strict-gpu", example, expected=102)
        if "avocet GPU error" not in strict.stderr:
            raise RuntimeError(f"missing strict GPU diagnostic:\n{strict.stderr}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target", choices=TARGETS)
    parser.add_argument("--output", type=Path, default=Path("dist"))
    parser.add_argument("--tag", help="require this release tag to match the workspace version")
    parser.add_argument("--offline", action="store_true")
    parser.add_argument("--smoke", action="store_true", help="run the extracted native archive on this host")
    args = parser.parse_args()

    version = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))["workspace"]["package"]["version"]
    tag = f"v{version}"
    if args.tag is not None and args.tag != tag:
        parser.error(f"tag {args.tag!r} does not match workspace version {tag}")
    package = f"avocet-{tag}-{args.target}"
    args.output.mkdir(parents=True, exist_ok=True)
    binary, artifacts = build(args.target, args.offline)
    with tempfile.TemporaryDirectory(prefix=".avocet-package-", dir=args.output.resolve()) as temporary:
        staging = Path(temporary)
        directory = staging / package
        (directory / "stdlib/std").mkdir(parents=True)
        shutil.copy2(binary, directory)
        copy_runtime(directory / "avocet-runtime", binary, artifacts, args.target, args.offline)
        for source in DOCS:
            shutil.copy2(ROOT / source, directory)
        for source in sorted((ROOT / "stdlib/std").glob("*.avo")):
            shutil.copy2(source, directory / "stdlib/std")

        archive = create_archive(directory, args.target.endswith("windows-msvc"), staging)
        if args.smoke:
            smoke_test(archive, package, binary.name, version)
            print("Extracted archive smoke checks passed")
        with archive.open("rb") as source:
            checksum = hashlib.file_digest(source, "sha256").hexdigest()
        digest = archive.with_name(f"{archive.name}.sha256")
        digest.write_text(f"{checksum}  {archive.name}\n", encoding="ascii")
        archive.replace(args.output / archive.name)
        digest.replace(args.output / digest.name)
        print(f"{checksum}  {args.output / archive.name}")


if __name__ == "__main__":
    main()
