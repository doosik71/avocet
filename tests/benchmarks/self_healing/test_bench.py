"""Regressions for benchmark scoring and model recording."""

from collections import Counter
from contextlib import nullcontext
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import bench
from cases import CASES


class BenchmarkTests(unittest.TestCase):
    def test_case_counts(self):
        self.assertEqual(len({case.id for case in CASES}), 100)
        self.assertEqual(sorted(Counter(c.domain for c in CASES).values()), [20] * 5)

    def test_turns_can_exceed_the_kpi_window(self):
        task = CASES[0]
        responses = []
        for last, replacement in (
            (len(task.source.splitlines()), "first edit"),
            (1, "second edit"),
            (1, "third edit"),
        ):
            responses.append({"response": json.dumps({"start": 1, "end": last, "code": replacement})})

        def verify(client, avocet, case, source):
            ok = source == "third edit\n"
            return ok, {"diagnostics": []}, "", None

        with (
            patch.object(bench, "sandboxed_mcp", return_value=nullcontext(None)),
            patch.object(bench, "evaluate", side_effect=verify),
            patch.object(bench, "complete", side_effect=responses),
        ):
            row = bench.run_task(task, None, "system prompt", "model", "local", 30)
            replay = bench.run_task(task, None, "system prompt", "model", None, 0, row)
            with self.assertRaisesRegex(bench.BenchError, "request changed"):
                bench.run_task(task, None, "changed prompt", "model", None, 0, row)
        with (
            patch.object(bench, "sandboxed_mcp", return_value=nullcontext(None)),
            patch.object(bench, "evaluate", side_effect=verify),
            patch.object(bench, "complete", side_effect=responses[1:]) as complete,
        ):
            reused = bench.run_task(
                task, None, "system prompt", "model", "local", 30, first_turn=row["turns"][0],
            )
            with self.assertRaisesRegex(bench.BenchError, "first request changed"):
                bench.run_task(
                    task, None, "changed prompt", "model", "local", 30, first_turn=row["turns"][0],
                )
        self.assertEqual(complete.call_count, 2)
        self.assertEqual(reused["turns"], row["turns"])
        changed = [row["turns"][0], {**row["turns"][1], "request_hash": "changed"}, row["turns"][2]]
        with (
            patch.object(bench, "sandboxed_mcp", return_value=nullcontext(None)),
            patch.object(bench, "evaluate", side_effect=verify),
            patch.object(bench, "complete", side_effect=responses[1:]) as complete,
        ):
            reused_prefix = bench.run_task(
                task, None, "system prompt", "model", "local", 30, previous_turns=changed,
            )
        self.assertEqual(complete.call_count, 2)
        self.assertEqual(reused_prefix["turns"], row["turns"])
        self.assertEqual(len(row["turns"]), 3)
        self.assertEqual(replay["final_source"], "third edit\n")
        result = bench.summary([row])["total"]
        self.assertEqual(result["success_within_two"], 0)
        self.assertEqual(result["over_two_turns"], 1)

    def test_truncated_recording_is_rejected(self):
        with tempfile.TemporaryDirectory() as folder:
            recording = Path(folder) / "record.jsonl"
            recording.write_text('{"case_count": 1}\n', encoding="utf-8")
            with self.assertRaisesRegex(bench.BenchError, "incomplete"):
                bench.read_replay(recording)

    def test_fenced_json_is_still_one_model_edit(self):
        result = bench.action(
            None, '```json\n{"start":1,"end":1,"code":"return 2"}\n```', "return 1\n", {"diagnostics": []},
        )
        self.assertEqual(result, ("return 2\n", "", False))

    def test_runtime_diagnostic_selects_one_public_reproducer(self):
        task = next(case for case in CASES if case.id == "exit_for")
        first_line = len(bench.test_prefix(task, task.source).splitlines()) + 1
        report = {"results": [{"outcomes": [
            {"diagnostic": {"spans": [{"line": first_line + 1}]}},
        ]}]}
        self.assertEqual(bench.initial_example(task, report), 'exit_for("usage") == 2')


if __name__ == "__main__":
    unittest.main()
