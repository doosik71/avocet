"""Regression tests for contract lifting and MCP dataset admission."""

from pathlib import Path
import tempfile
from textwrap import dedent
import unittest

from dataset import generate, validate_batch
from transpile import DEFAULT_AVOCET, DEFAULT_RUST_SOURCE, ConversionError, convert


class TranspileTests(unittest.TestCase):
    def test_assertions_move_only_when_visible_at_every_exit(self):
        source = dedent("""
            def bounded(x: int, flag: bool) -> int:
                assert x >= 0
                if flag:
                    return x
                result = x * 2
                assert result >= x
                return result

            def twice(x: int) -> int:
                assert 0 <= x <= 100
                result = x * 2
                assert result >= x
                return result
        """)
        code = convert(source, ".py")
        bounded, twice = code.split("\n\n")
        self.assertIn("requires", bounded)
        self.assertNotIn("ensures", bounded)
        self.assertIn("assert (avo_result >= x)", bounded)
        self.assertIn("ensures (result >= x)", twice)
        self.assertNotIn("assert", twice)

    def test_body_local_assertion_stays_in_body(self):
        code = convert(dedent("""
            pub fn twice(x: i64) -> i64 {
                assert!(0 <= x && x <= 100);
                let offset = x + x;
                let answer = offset;
                assert!(answer == offset);
                answer
            }
        """), ".rs")
        self.assertIn("requires", code)
        self.assertNotIn("ensures", code)
        self.assertIn("assert (answer == offset)", code)

    def test_unsupported_input_has_no_translation(self):
        cases = (
            (".py", "def f(x: int) -> int:\n    return x // 2"),
            (".py", "def f(x: int) -> bool:\n    return x and True"),
            (".py", "def f(x: int) -> int:\n    if x > 0:\n        return x"),
            (".rs", "pub fn f(mut x: i64) -> i64 { x += 1; x }"),
            (".rs", "pub fn f(x: i64) -> i64 { x / 2 }"),
            (".rs", "#[cfg(any())] pub fn f(x: i64) -> i64 { x }"),
        )
        for suffix, source in cases:
            with self.subTest(source=source), self.assertRaises(ConversionError):
                convert(source, suffix)

    def test_mcp_rejects_a_failed_or_missing_test(self):
        with tempfile.TemporaryDirectory() as work:
            sample = {"file": "sample.avo", "avocet": "fn value() -> i64 { return 2 }\n"}
            for test in ('test "wrong answer" { assert value() == 3 }\n', ""):
                with self.subTest(test=test), self.assertRaisesRegex(ConversionError, "MCP|avocet_run_tests"):
                    validate_batch([{**sample, "test": test}], DEFAULT_AVOCET, Path(work))

    def test_mcp_enforces_translated_postcondition(self):
        code = convert(dedent("""
            def capped(x: int) -> int:
                assert x >= 0
                answer = x * 2
                assert answer <= 9
                return answer
        """), ".py")
        sample = {
            "file": "sample.avo",
            "avocet": code,
            "test": 'test "postcondition" { assert capped(5) == 10 }\n',
        }
        with tempfile.TemporaryDirectory() as work:
            with self.assertRaisesRegex(ConversionError, "postcondition"):
                validate_batch([sample], DEFAULT_AVOCET, Path(work))

    def test_failed_generation_leaves_no_dataset(self):
        with tempfile.TemporaryDirectory() as work:
            output = Path(work) / "output"
            with self.assertRaises(FileNotFoundError):
                generate(output, 1, 67, Path(work) / "missing-avocet", DEFAULT_RUST_SOURCE, "rustc")
            self.assertFalse(output.exists())


if __name__ == "__main__":
    unittest.main()
