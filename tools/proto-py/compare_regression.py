#!/usr/bin/env python3
"""Automated regression comparator: Phase 0 Python prototype vs Rust `avocet` compiler.

Verifies 100% parity on status, diagnostic codes, categories, span roles, and
auto-fixable patches across the core demos and MVS/runtime fixtures. Forbidden
syntax fixtures also compare diagnostic messages, span coordinates and edits.
"""

from __future__ import annotations

import json
import subprocess
import sys
from pathlib import Path
from typing import Any

import avocet_proto

ROOT = Path(__file__).resolve().parents[2]

CASES = [
    ("test", "tests/ui/pass/bank_ok.avo"),
    ("check", "tests/ui/pass/bank_alias.avo"),
    ("test", "tests/ui/pass/bank_contract.avo"),
    ("check", "tests/ui/fail_mir/err_alias_swap.avo"),
    ("check", "tests/ui/fail_mir/err_immut_assign.avo"),
    ("check", "tests/ui/fail_mir/err_immut_mut_arg.avo"),
    ("test", "tests/ui/fail_runtime/err_postcondition_bug.avo"),
    ("test", "tests/ui/fail_runtime/err_assert_failed.avo"),
    ("check", "tests/ui/fail_syntax/err_semicolon.avo"),
    ("check", "tests/ui/fail_syntax/err_double_colon.avo"),
    ("check", "tests/ui/fail_syntax/err_c_logical_ops.avo"),
    ("check", "tests/ui/fail_syntax/err_null_literals.avo"),
]


def run_rust_avocet(avocet_bin: str, mode: str, rel_path: str) -> dict[str, Any]:
    cmd = [avocet_bin, mode, "--error-format=ai-json", rel_path]
    proc = subprocess.run(cmd, cwd=ROOT, capture_output=True, text=True, check=False)
    if not proc.stdout.strip():
        raise RuntimeError(f"Rust CLI produced no stdout for {rel_path}: {proc.stderr}")
    return json.loads(proc.stdout)


def extract_parity_signature(report: dict[str, Any]) -> dict[str, Any]:
    return {
        "schema_version": report["schema_version"],
        "status": report["status"],
        "diagnostics": [
            {
                "code": d["code"],
                "severity": d["severity"],
                "category": d["category"],
                "span_roles": [s["role"] for s in d["spans"]],
                "has_auto_fix_edit": any(bool(p.get("edits")) for p in d.get("patches", [])),
            }
            for d in report["diagnostics"]
        ],
    }


def compare_syntax_details(report: dict[str, Any]) -> list[dict[str, Any]]:
    return [
        {
            "code": diagnostic["code"],
            "message": diagnostic["message"],
            "spans": [
                {key: span[key] for key in ("role", "line", "col_start", "col_end", "label")}
                for span in diagnostic["spans"]
            ],
            "patches": [
                {
                    "safe_auto_apply": patch["safe_auto_apply"],
                    "strategy": patch["strategy"],
                    "edits": [
                        {**edit, "file": edit["file"].replace("\\", "/")}
                        for edit in patch["edits"]
                    ],
                }
                for patch in diagnostic.get("patches", [])
            ],
        }
        for diagnostic in report["diagnostics"]
    ]


def main(argv: list[str]) -> int:
    avocet_bin = argv[1] if len(argv) > 1 else str(ROOT / "target" / "debug" / "avocet")
    mismatches = 0

    for mode, rel_path in CASES:
        src = (ROOT / rel_path).read_text(encoding="utf-8")
        py_report = avocet_proto.run_source(rel_path, src, execute_tests=(mode == "test"))
        rs_report = run_rust_avocet(avocet_bin, mode, rel_path)

        py_sig = extract_parity_signature(py_report)
        rs_sig = extract_parity_signature(rs_report)
        if "/fail_syntax/" in rel_path:
            py_sig["syntax_details"] = compare_syntax_details(py_report)
            rs_sig["syntax_details"] = compare_syntax_details(rs_report)

        if py_sig != rs_sig:
            mismatches += 1
            print(f"[MISMATCH] {mode} {rel_path}")
            print("  Python:", json.dumps(py_sig, indent=2))
            print("  Rust:  ", json.dumps(rs_sig, indent=2))
        else:
            print(f"[OK] {mode:5s} {rel_path} -> status={rs_sig['status']} diags={len(rs_sig['diagnostics'])}")

    return 1 if mismatches else 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
