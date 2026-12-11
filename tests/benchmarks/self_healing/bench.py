#!/usr/bin/env python3
"""Measure Avocet repairs with live local model calls or recorded model responses."""

import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from dataclasses import asdict
from hashlib import sha256
import json
from pathlib import Path
from queue import Empty, Queue
import re
import subprocess
from threading import Thread
import time
from urllib.request import Request, urlopen

from cases import CASES

ROOT = Path(__file__).resolve().parents[3]
SOURCE_PATH = "/case/task.avo"
TEST = "benchmark acceptance"
RPC_TIMEOUT = 15
HEADER = Path(__file__).with_name("avocet_demo_bench.h").resolve()
MODEL_SEED = 68
MODEL_OPTIONS = {"seed": MODEL_SEED, "temperature": 0, "num_ctx": 4096, "num_predict": 256}
SCHEMA = {
    "type": "object",
    "properties": {
        "start": {"type": "integer"},
        "end": {"type": "integer"},
        "code": {"type": "string"},
    },
    "required": ["start", "end", "code"],
    "additionalProperties": False,
}
RULES = """Fix the Avocet source according to the required behavior. Give only JSON.
Example: {"start":2,"end":2,"code":"    return x or y"} replaces line 2.
Line ranges include both start and end. Keep unrelated code, the API and contracts.
To use a listed compiler patch: {"start":0,"end":0,"code":"diag_01:p1"}
An empty string with line range 0,0 ends the repair.
Resolve the diagnosed error first. If the code compiles, fix the behavior to match the requirement.
Do not write tests or edit unrelated lines. Keep correct return statements and braces.
"""


class BenchError(RuntimeError):
    pass


def canonical(value):
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"))


def digest(value):
    return sha256(canonical(value).encode("utf-8")).hexdigest()


def compact_rules(spec):
    # Use only the parts of the embedded spec relevant to the one-edit prompts.
    names = ("1. Golden Rules", "8. Forbidden Patterns (Anti-Hallucination Checklist)")
    sections = []
    for name in names:
        _, marker, section = spec.partition(f"## {name}\n")
        if not marker:
            raise BenchError(f"missing compact spec section: {name}")
        sections.append(section.split("\n---\n", 1)[0].strip())
    syntax_rows = ("| Interpolation |", "| `str` |", "| `[T]` |")
    sections.extend(line for line in spec.splitlines() if line.startswith(syntax_rows))
    return RULES + "\n\n" + "\n\n".join(sections)


def read_stdout(stream, lines):
    for line in stream:
        lines.put(line)
    lines.put(None)


class Mcp:
    def __init__(self, process, timeout):
        self.process = process
        self.timeout = timeout
        self.serial = 0
        self.lines = Queue()
        Thread(target=read_stdout, args=(process.stdout, self.lines), daemon=True).start()

    def send(self, method, params, notification=False):
        self.serial += 1
        payload = {"jsonrpc": "2.0", "method": method, "params": params}
        if not notification:
            payload["id"] = self.serial
        try:
            self.process.stdin.write(canonical(payload) + "\n")
            self.process.stdin.flush()
            if notification:
                return None
            line = self.lines.get(timeout=self.timeout)
        except (BrokenPipeError, Empty) as error:
            raise BenchError(f"MCP {method} stopped or timed out") from error
        if line is None:
            raise BenchError(f"MCP {method} closed stdout")
        reply = json.loads(line)
        if reply.get("id") != self.serial or "error" in reply:
            raise BenchError(f"MCP {method} failed: {reply}")
        return reply["result"]

    def tool(self, name, **arguments):
        reply = self.send("tools/call", {"name": name, "arguments": arguments})
        if reply.get("isError") is not False:
            raise BenchError(f"{name}: {reply['content'][0]['text']}")
        return json.loads(reply["content"][0]["text"])

    def check(self, source):
        return self.tool("avocet_check", files=[{"path": SOURCE_PATH, "content": source}])

    def tests(self, task, candidate):
        # Give the tests their own session so neither their source nor their patches
        # can enter the model's diagnostic history or contract baseline.
        report = self.check(test_prefix(task, candidate) + task.tests + "\n}\n")
        if report["status"] != "ok":
            return False, "The acceptance test did not type-check with this implementation.", report
        try:
            report = self.tool("avocet_run_tests", target_files=[SOURCE_PATH], filter=TEST)
        except BenchError as error:
            return False, "The acceptance test could not run.", {"error": str(error)}
        ok = report["status"] == "ok" and report["summary"] == {"passed": 1, "failed": 0}
        return ok, "The acceptance test failed at runtime or returned the wrong result.", report


@contextmanager
def sandboxed_mcp(avocet):
    # Model edits can reach native JIT and FFI. Mount only the executable,
    # platform libraries and the benchmark header, and isolate the network.
    command = [
        "bwrap", "--unshare-all", "--die-with-parent", "--new-session",
        "--clearenv", "--setenv", "PATH", "/usr/bin:/bin",
        "--setenv", "AVOCET_BACKEND", "cpu",
        "--ro-bind", "/usr", "/usr", "--ro-bind-try", "/lib", "/lib",
        "--ro-bind-try", "/lib64", "/lib64", "--ro-bind-try", "/bin", "/bin",
        "--ro-bind-try", "/etc/ld.so.cache", "/etc/ld.so.cache",
        "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp", "--dir", "/case",
        "--ro-bind", str(avocet), "/avocet",
        "--ro-bind", str(HEADER), "/case/avocet_demo_bench.h",
        "--chdir", "/case", "/avocet", "mcp",
    ]
    with subprocess.Popen(
        command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
        encoding="utf-8",
    ) as process:
        try:
            client = Mcp(process, RPC_TIMEOUT)
            client.send("initialize", {
                "protocolVersion": "2024-11-05", "capabilities": {},
                "clientInfo": {"name": "avocet-self-healing", "version": "1"},
            })
            client.send("notifications/initialized", {}, notification=True)
            yield client
        finally:
            if process.poll() is None:
                process.kill()


def test_prefix(task, source):
    return source + f'\n{task.fixture}\n\ntest "{TEST}" {{\n'


def initial_example(task, report):
    """Share one known reproduction, keeping the other assertions private."""
    if not task.example or not report:
        return task.example
    offset = len(test_prefix(task, task.source).splitlines())
    checks = task.tests.split("\n    assert ")
    checks[0] = checks[0].removeprefix("    assert ")
    for result in report.get("results", []):
        for outcome in result["outcomes"]:
            for span in outcome.get("diagnostic", {}).get("spans", []):
                index = span["line"] - offset - 1
                for check in checks:
                    if 0 <= index < len(check.splitlines()):
                        return check
                    index -= len(check.splitlines())
    return task.example


def prompt(task, source, report, feedback, public_example, diagnostic_labels):
    lines = source.splitlines()
    numbered = "\n".join(f"{number:2} | {line}" for number, line in enumerate(lines, 1))
    diagnostics = []
    for diag in report["diagnostics"]:
        locations = ", ".join(str(span["line"]) for span in diag["spans"])
        diagnostics.append(f"{diag['code']} on line(s) {locations}: {diag['message']}")
        if diagnostic_labels and not diag.get("patches"):
            diagnostics.extend(
                f"Line {span['line']}: {span['label']}" for span in diag["spans"] if span.get("label")
            )
        for patch in diag.get("patches", []):
            patch_id = f"{diag['id']}:{patch['patch_id']}"
            diagnostics.append(f"{patch_id} {patch['title']}")
            for edit in patch.get("edits", []):
                number = edit["line_start"]
                if number == edit["line_end"] and 1 <= number <= len(lines):
                    line = lines[number - 1]
                    updated = line[:edit["col_start"] - 1] + edit["replacement"] + line[edit["col_end"] - 1:]
                    diagnostics.append(f"Line {number} would become {canonical(updated)}")
                else:
                    diagnostics.append(f"Lines {number}–{edit['line_end']} edit: {canonical(edit['replacement'])}")
    example = f"\nExample (must be true): {public_example}\n" if public_example else ""
    header = HEADER.read_text(encoding="utf-8") if task.domain == "C FFI" else ""
    diagnostic = "\n".join(diagnostics) or "(Compilation succeeded. Read the required behavior.)"
    return (
        f"Required behavior: {task.requirement}\n{example}{header}\nSource:\n{numbered}\n"
        f"\nDiagnostics:\n{diagnostic}\nFeedback: {feedback}\nReturn JSON start, end, code."
    )


def complete(endpoint, request, timeout):
    query = Request(endpoint + "/api/chat", canonical(request).encode("utf-8"), {
        "Content-Type": "application/json",
    })
    with urlopen(query, timeout=timeout) as response:
        reply = json.load(response)
    return {
        "response": reply["message"]["content"],
        "prompt_tokens": reply.get("prompt_eval_count"),
        "completion_tokens": reply.get("eval_count"),
        "stop_reason": reply.get("done_reason"),
    }


def model_digest(endpoint, model):
    with urlopen(endpoint + "/api/tags", timeout=10) as response:
        models = json.load(response)["models"]
    for item in models:
        if model in (item["name"], item.get("model")):
            return item["digest"]
    raise BenchError(f"model {model!r} is not installed at {endpoint}")


def action(client, rendered, source, report):
    try:
        raw = rendered.strip()
        fenced = re.fullmatch(r"```(?:json)?\s*([\s\S]*?)\s*```", raw)
        proposal = json.loads(fenced[1] if fenced else raw)
        if not isinstance(proposal, dict) or proposal.keys() != SCHEMA["properties"].keys():
            raise ValueError
        start, end, code = (proposal[key] for key in ("start", "end", "code"))
        if type(start) is not int or type(end) is not int or not isinstance(code, str):
            raise ValueError
    except ValueError:
        return source, "Submit one JSON action with integer start/end and string code.", False
    if start == end == 0:
        if not code:
            return source, "", True
        available = {
            f"{diag['id']}:{item['patch_id']}"
            for diag in report["diagnostics"]
            for item in diag.get("patches", [])
        }
        if code not in available:
            return source, "Choose a patch ID from the latest diagnostics.", False
        applied = client.tool("avocet_apply_patch", file=SOURCE_PATH, patch_id=code)
        return applied["content"], "", False
    lines = source.splitlines(keepends=True)
    if not 1 <= start <= end <= len(lines):
        return source, "The line range must be within the displayed source.", False
    replacement = code + "\n" if code and not code.endswith("\n") else code
    return "".join(lines[:start - 1]) + replacement + "".join(lines[end:]), "", False


def evaluate(client, avocet, task, source):
    report = client.check(source)
    if report["status"] != "ok" or any(d["code"] == "W9001" for d in report["diagnostics"]):
        return False, report, "", None
    # Preserve exact test count. Candidate tests can never count as acceptance.
    if re.search(r"\btest\s*\"", source):
        return False, report, "Remove the test block you added.", None
    with sandboxed_mcp(avocet) as judge:
        ok, feedback, test_report = judge.tests(task, source)
    return ok, report, "" if ok else feedback, test_report


def audit_task(task, avocet):
    with sandboxed_mcp(avocet) as client:
        fixed_ok, _, _, detail = evaluate(client, avocet, task, task.reference)
        if not fixed_ok:
            raise BenchError(f"{task.id}: reference failed: {detail or client.check(task.reference)}")
        bad_ok, report, _, _ = evaluate(client, avocet, task, task.source)
        if bad_ok:
            raise BenchError(f"{task.id}: corrupted source passed")
    return {"id": task.id, "domain": task.domain, "initial_codes": [d["code"] for d in report["diagnostics"]]}


def run_task(task, avocet, system, model, endpoint, seconds, recorded=None, thinking="retry",
             example_mode="reproducer", reasoning_tokens=1280, first_turn=None, previous_turns=(),
             diagnostic_labels=True):
    started = time.monotonic()
    deadline = started + seconds
    turns = []
    source = task.source
    seen = {source}
    invalid = set()
    action_feedback = ""
    reason = "deadline"
    initial_codes = []
    public_example = task.example
    with sandboxed_mcp(avocet) as client:
        while True:
            ok, report, feedback, test_report = evaluate(client, avocet, task, source)
            if not turns:
                initial_codes = [d["code"] for d in report["diagnostics"]]
                if ok:
                    raise BenchError(f"{task.id}: corrupted source passed")
                if example_mode == "reproducer":
                    public_example = initial_example(task, test_report)
            if ok:
                reason = "healed"
                break
            if recorded is None and time.monotonic() >= deadline:
                break
            think = thinking == "always" or (thinking == "retry" and bool(turns))
            request = {
                "model": model, "stream": False, "think": think, "format": SCHEMA,
                "options": model_options(think, reasoning_tokens),
                "messages": [{"role": "system", "content": system},
                             {"role": "user", "content": prompt(
                                 task, source, report, action_feedback or feedback,
                                 public_example, diagnostic_labels,
                             )}],
            }
            request_hash = digest(request)
            if not turns and first_turn is not None:
                if first_turn["request_hash"] != request_hash:
                    raise BenchError(f"{task.id}: reusable first request changed")
                response = {key: value for key, value in first_turn.items() if key != "request_hash"}
            elif (len(turns) < len(previous_turns)
                  and previous_turns[len(turns)]["request_hash"] == request_hash):
                response = {
                    key: value for key, value in previous_turns[len(turns)].items() if key != "request_hash"
                }
            elif recorded is None:
                previous_turns = ()
                try:
                    response = complete(endpoint, request, max(0.01, deadline - time.monotonic()))
                except TimeoutError:
                    break
            else:
                if len(turns) == len(recorded["turns"]):
                    if recorded["reason"] != "deadline":
                        raise BenchError(f"{task.id}: replay exhausted model turns")
                    break
                event = recorded["turns"][len(turns)]
                if event["request_hash"] != request_hash:
                    raise BenchError(f"{task.id}: replay request changed at turn {len(turns) + 1}")
                response = {key: value for key, value in event.items() if key != "request_hash"}
            turns.append({"request_hash": request_hash, **response})
            next_source, mistake, declined = action(client, response["response"], source, report)
            if declined:
                reason = "model_declined"
                break
            if mistake:
                event = (source, response["response"])
                if event in invalid:
                    reason = "repeated_invalid_action"
                    break
                invalid.add(event)
                action_feedback = mistake
                continue
            if next_source == source:
                event = (source, response["response"])
                if event in invalid:
                    reason = "repeated_invalid_action"
                    break
                invalid.add(event)
                action_feedback = "The edit made no change. Correct the behavior described in the requirement."
                continue
            if next_source in seen:
                reason = "repeated_source"
                break
            source = next_source
            seen.add(source)
            action_feedback = ""
    if recorded is not None:
        if (len(turns), reason, source) != (len(recorded["turns"]), recorded["reason"], recorded["final_source"]):
            raise BenchError(f"{task.id}: recorded termination did not reproduce")
    return {
        "id": task.id, "domain": task.domain, "initial_codes": initial_codes,
        "turns": turns, "reason": reason, "elapsed_sec": round(time.monotonic() - started, 3),
        "final_codes": [d["code"] for d in report["diagnostics"]],
        "test_passed": reason == "healed", "final_source": source,
        "test_failed": test_report is not None and not ok,
    }


def summary(results):
    stats = {}
    domains = sorted({row["domain"] for row in results})
    for domain in ["total", *domains]:
        rows = [r for r in results if domain == "total" or r["domain"] == domain]
        healed = Counter(len(r["turns"]) for r in rows if r["reason"] == "healed")
        within_two = healed[1] + healed[2]
        stats[domain] = {
            "tasks": len(rows), "one_turn": healed[1], "two_turns": healed[2],
            "over_two_turns": sum(n for k, n in healed.items() if k > 2),
            "success_within_two": within_two,
            "failures": dict(Counter(r["reason"] for r in rows if r["reason"] != "healed")),
            "model_calls": sum(len(r["turns"]) for r in rows),
        }
    return stats


def read_replay(path):
    with path.open(encoding="utf-8") as stream:
        metadata = json.loads(next(stream, "null"))
        rows = [json.loads(line) for line in stream]
    if not isinstance(metadata, dict) or metadata.get("case_count") != len(rows):
        raise BenchError("recording is incomplete")
    recorded = {row["id"]: row for row in rows}
    if len(recorded) != len(rows):
        raise BenchError("recording contains duplicate tasks")
    if "first_turns_hash" in metadata:
        if any(not row["turns"] for row in rows):
            raise BenchError("recording is missing a reused first response")
        if digest({row["id"]: row["turns"][0] for row in rows}) != metadata["first_turns_hash"]:
            raise BenchError("reused first responses do not match the recording fingerprint")
    return metadata, recorded


def model_options(think, reasoning_tokens):
    if think:
        return {**MODEL_OPTIONS, "num_predict": reasoning_tokens}
    return MODEL_OPTIONS


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("audit", "live", "replay"))
    parser.add_argument("--avocet", type=Path, default=ROOT / "target/debug/avocet")
    parser.add_argument("--spec", type=Path, default=ROOT / "docs/spec/avocet-spec.md")
    parser.add_argument("--endpoint", default="http://127.0.0.1:11434")
    parser.add_argument("--model", default="qwen3.5:latest")
    parser.add_argument("--thinking", choices=("off", "retry", "always"), default="retry")
    parser.add_argument("--reasoning-tokens", type=int, default=1280)
    parser.add_argument("--example", choices=("fixed", "reproducer"), default="reproducer")
    parser.add_argument("--jobs", type=int, default=1)
    parser.add_argument("--seconds", type=float, default=180)
    parser.add_argument("--only", help="comma-separated task IDs")
    parser.add_argument("--record", type=Path, help="write live responses or read a recording for replay")
    reuse = parser.add_mutually_exclusive_group()
    reuse.add_argument("--reuse-first", type=Path, help="reuse identical first requests from a recording in live runs")
    reuse.add_argument("--reuse-matching", type=Path, help="reuse recorded responses until a model request changes")
    args = parser.parse_args()
    if args.jobs < 1 or args.seconds <= 0:
        parser.error("--jobs and --seconds must be positive")
    if args.mode in ("live", "replay") and args.record is None:
        parser.error("live and replay require --record")
    if args.reasoning_tokens < 1 or ((args.reuse_first or args.reuse_matching) and args.mode != "live"):
        parser.error("--reasoning-tokens must be positive and response reuse requires live mode")
    if len(CASES) != 100 or len({t.id for t in CASES}) != 100:
        raise BenchError("expected 100 uniquely identified tasks")
    selected = set(args.only.split(",")) if args.only else {task.id for task in CASES}
    tasks = [task for task in CASES if task.id in selected]
    if len(tasks) != len(selected):
        parser.error("unknown task ID in --only")
    avocet = args.avocet.resolve()
    with ThreadPoolExecutor(max_workers=args.jobs) as pool:
        if args.mode == "audit":
            for row in pool.map(lambda task: audit_task(task, avocet), tasks):
                print(canonical(row), flush=True)
            return
        system = compact_rules(args.spec.read_text(encoding="utf-8"))
        fingerprints = {"spec_hash": digest(system), "corpus_hash": digest([asdict(task) for task in CASES])}
        if args.mode == "replay":
            metadata, recorded = read_replay(args.record)
            if metadata.get("schema") != 2 or any(metadata.get(k) != v for k, v in fingerprints.items()):
                raise BenchError("recording schema, prompt, or task corpus changed")
            if not selected <= recorded.keys():
                raise BenchError("recording is missing selected tasks")
            rows = list(pool.map(lambda t: run_task(
                t, avocet, system, metadata["model"], None, 0, recorded[t.id],
                thinking=metadata["thinking"], example_mode=metadata.get("example", "fixed"),
                reasoning_tokens=metadata.get("reasoning_tokens", 1280),
                diagnostic_labels=metadata.get("diagnostic_labels", False),
            ), tasks))
        else:
            url = args.endpoint.rstrip("/")
            metadata = {"model": args.model, "schema": 2, "options": MODEL_OPTIONS,
                        "thinking": args.thinking, "example": args.example,
                        "reasoning_tokens": args.reasoning_tokens,
                        "diagnostic_labels": True,
                        "case_count": len(tasks), "model_digest": model_digest(url, args.model),
                        **fingerprints}
            first_turns = {}
            previous = {}
            if reuse_path := args.reuse_first or args.reuse_matching:
                earlier, previous = read_replay(reuse_path)
                required = ["schema", "model", "model_digest", *fingerprints]
                if any(earlier.get(key) != metadata[key] for key in required):
                    raise BenchError("first-turn recording uses a different schema, model, or corpus")
                if any(not previous.get(task_id, {}).get("turns") for task_id in selected):
                    raise BenchError("first-turn recording is missing a response for a selected task")
                if args.reuse_first:
                    first_turns = {task_id: previous[task_id]["turns"][0] for task_id in selected}
                    metadata["first_turns_hash"] = digest(first_turns)
                else:
                    metadata["prior_record_hash"] = digest([earlier, previous])
            with args.record.open("x", encoding="utf-8", newline="\n") as stream:
                stream.write(canonical(metadata) + "\n")
                rows = []
                for row in pool.map(lambda t: run_task(
                    t, avocet, system, args.model, url, args.seconds,
                    thinking=args.thinking, example_mode=args.example,
                    reasoning_tokens=args.reasoning_tokens, first_turn=first_turns.get(t.id),
                    previous_turns=previous[t.id]["turns"] if args.reuse_matching else (),
                ), tasks):
                    stream.write(canonical(row) + "\n")
                    stream.flush()
                    rows.append(row)
                    print(f"{row['id']} {row['reason']} ({len(row['turns'])} turns)", flush=True)
    print(json.dumps(summary(rows), ensure_ascii=False, indent=2))
    if len(tasks) == 100 and summary(rows)["total"]["success_within_two"] < 90:
        raise SystemExit(2)


if __name__ == "__main__":
    try:
        main()
    except (BenchError, OSError, ValueError) as error:
        raise SystemExit(f"self-healing benchmark: {error}")
