"""既存の実務6問を、隔離 Splash と Harbor のエージェントで測る。"""

import argparse
import asyncio
import base64
import hashlib
import json
import math
import os
import signal
import subprocess
import sys
import tempfile
import time
from contextlib import nullcontext
from pathlib import Path
from types import SimpleNamespace

import pi_local_agent
from docker_exec import isolated

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from practical import HUB

sys.path.insert(0, str(HUB / "bench/enpitsu-noprose"))
from bench_noprose import PROBLEMS, grade_python_isolated

CASES = (
    "p01_cron_next",
    "p02_token_bucket",
    "p03_dag_scheduler",
    "p04_json_patch_rfc6902",
    "p05_incident_windows",
    "p06_bugfix_lru_ttl",
)
DELIVERY = """
提出方法は次の指示で置き換えてください。コードを作業ディレクトリの solution.py に保存してください。
公開仕様から選んだテストを bash の verify=true で実行し、結果を確認してから完了してください。
"""


def comparison_stage(command):
    if "def compare(" not in command or "Missing comparison" not in command:
        return None
    if "print(json.dumps(expected,allow_nan=False)" in command:
        return "public_reference"
    if "expected=json.loads(" in command:
        return "compare_with_reference"
    return "compare"


async def solve(container, work, task):
    agent = pi_local_agent.SoryuAgent(logs_dir=work)
    context = SimpleNamespace()

    async def observed_exec(command):
        stage = comparison_stage(command)
        result = await container.exec(command)
        if stage:
            with (work / "comparison.jsonl").open("a") as evidence:
                evidence.write(
                    json.dumps({"stage": stage, "exit": result.return_code}) + "\n"
                )
        return result

    observed_container = SimpleNamespace(exec=observed_exec)
    await agent.setup(observed_container)
    start = time.monotonic()
    try:
        await agent.run(task.prompt + DELIVERY, observed_container, context)
    except RuntimeError:
        if getattr(context, "metadata", {}).get("stopped") != "error":
            raise
    wall_s = time.monotonic() - start
    solution = await container.exec(
        "set -o pipefail; test -f solution.py && test ! -L solution.py && "
        "head -c 131073 solution.py | base64 -w0"
    )
    contents = (
        base64.b64decode(solution.stdout, validate=True)
        if solution.return_code == 0
        else None
    )
    return contents, context.metadata, wall_s


def run_task(image, work, task):
    work.mkdir(mode=0o700)
    with isolated(image) as container:
        solution, metadata, wall_s = asyncio.run(solve(container, work, task))
    if solution is None:
        passed, reason = False, "solution_missing_or_unreadable"
    elif len(solution) > 131072:
        passed, reason = False, "solution_exceeds_131072_bytes"
    else:
        fd = os.open(work / "solution.py", os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, "wb") as saved:
            saved.write(solution)
        passed, reason = grade_python_isolated(
            solution.decode(errors="replace"), task.test_code
        )
    status = metadata["stopped"]
    events = [
        json.loads(line) for line in (work / "events.jsonl").read_text().splitlines()
    ]
    solver = [event["data"] for event in events if event["kind"] == "solver"]
    verified = any(
        event["kind"] == "tool_end" and event["data"].get("verified")
        for event in events
    )
    return {
        "task": task.id,
        "passed": passed and status == "complete" and verified,
        "grader": reason,
        "status": status,
        "verified": verified,
        "wall_s": wall_s,
        "metadata": metadata,
        "solver": solver,
    }


def gate_finished(events):
    phases = {event["phase"] for event in events}
    if (
        not events
        or events[-1]["phase"] != "restore"
        or not {"falsifier", "falsifier_usage"} <= phases
        or phases & {"search_error", "freeze"}
    ):
        return False
    restored = events[-1]["family"]
    winner = next(
        (
            event
            for event in reversed(events[:-1])
            if event["phase"] == "gate" and event["family"] == restored
        ),
        None,
    )
    checks = winner["verdict"]["checks"] if winner else []
    return bool(checks) and all(check.get("inconclusive") is False for check in checks)


def falsifier_metrics(events):
    usage = next(
        (event for event in events if event["phase"] == "falsifier_usage"), None
    )
    if usage is None:
        return None
    v0 = usage["v0_tokens"]
    cached = usage["cached_tokens"]
    prompt_ms = usage["prompt_ms"]
    reuse = min(cached, v0) / v0 if v0 else 0
    return {
        "v0_tokens": v0,
        "cached_tokens": cached,
        "v0_reuse_pct": 100 * reuse,
        "prompt_ms": prompt_ms,
        "target_met": reuse >= 0.98 and prompt_ms < 150,
    }


def compare(before, after):
    before_s = sum(row["wall_s"] for row in before)
    after_s = sum(row["wall_s"] for row in after)
    by_task = [
        {
            "task": old["task"],
            "passed": new["passed"],
            "gate_finished": gate_finished(new["solver"]),
            "gate_conclusive": bool(new["solver"])
            and new["solver"][-1]["phase"] == "restore"
            and new["solver"][-1].get("conclusive") is True,
            "falsifier": falsifier_metrics(new["solver"]),
            "before_s": old["wall_s"],
            "after_s": new["wall_s"],
        }
        for old, new in zip(before, after, strict=True)
    ]
    time_target_met = after_s <= before_s * 1.25
    cache_target_met = all(
        row["falsifier"] and row["falsifier"]["target_met"] for row in by_task
    )
    return {
        "before_s": before_s,
        "after_s": after_s,
        "increase_pct": (after_s / before_s - 1) * 100,
        "time_target_met": time_target_met,
        "cache_target_met": cache_target_met,
        "accepted": time_target_met
        and cache_target_met
        and all(
            row["passed"] and row["gate_finished"] and row["gate_conclusive"]
            for row in by_task
        ),
        "comparison": by_task,
    }


def load_baseline(path, metadata):
    previous, *rows = [json.loads(line) for line in path.read_text().splitlines()]
    if any(previous.get(key) != metadata[key] for key in ("suite_sha256", "image")):
        raise ValueError("変更前後の課題ハッシュとコンテナイメージが一致しません")
    if tuple(row["task"] for row in rows) != CASES or not all(
        row["passed"] and math.isfinite(row["wall_s"]) and row["wall_s"] > 0
        for row in rows
    ):
        raise ValueError("変更前の全6件の合格と実測時間が必要です")
    return rows


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", nargs="?", type=Path)
    parser.add_argument("--self-check", action="store_true")
    parser.add_argument(
        "--output", type=Path, help="試行ログを保存する新規ディレクトリ"
    )
    parser.add_argument("--baseline-jsonl", type=Path)
    args = parser.parse_args()
    if sys.platform != "darwin" or not Path("/usr/bin/sandbox-exec").is_file():
        parser.error("macOS の隔離採点が必要です")
    problems = {task.id: task for task in PROBLEMS}
    tasks = [problems[name] for name in CASES]
    if args.self_check:
        for task in tasks:
            passed, reason = grade_python_isolated(task.reference_code, task.test_code)
            assert passed, (task.id, reason)
        assert not grade_python_isolated("pass", tasks[0].test_code)[0]
        events = [
            {"phase": "falsifier"},
            {"phase": "falsifier_usage"},
        ]
        restore = {"phase": "restore", "family": "primary"}
        assert not gate_finished(events + [restore])
        gate = {
            "phase": "gate",
            "family": "primary",
            "verdict": {"checks": [{"inconclusive": False}]},
        }
        assert gate_finished(events + [gate, restore])
        assert not gate_finished(events + [gate, {"phase": "search_error"}, restore])
        assert not gate_finished(events + [{**gate, "family": "other"}, restore])
        sample = {
            "phase": "falsifier_usage",
            "v0_tokens": 100,
            "cached_tokens": 98,
            "prompt_ms": 149.9,
        }
        assert falsifier_metrics([sample])["target_met"]
        assert not falsifier_metrics([{**sample, "prompt_ms": 150}])["target_met"]
        assert not falsifier_metrics([{**sample, "cached_tokens": 97}])["target_met"]
        assert falsifier_metrics([]) is None
        assert comparison_stage("python3 -c 'print(1)'") is None
        helper = "def compare(...): ... Missing comparison"
        assert comparison_stage(helper + "\ncompare(1, 'case', 2, 2)") == "compare"
        assert (
            comparison_stage(helper + "\nexpected=json.loads(data)")
            == "compare_with_reference"
        )
        assert (
            comparison_stage(helper + "\nprint(json.dumps(expected,allow_nan=False))")
            == "public_reference"
        )
        return
    splash = os.environ.get("SORYU_SPLASH_SOCKET")
    if not splash or not Path(splash).is_socket() or not args.binary:
        parser.error("隔離 Splash のソケットと soryu バイナリが必要です")
    binary = args.binary.resolve(strict=True)
    pi_local_agent.BINARY = binary
    image = subprocess.check_output(
        [
            "docker",
            "image",
            "inspect",
            "--format",
            "{{.Id}}",
            "soryu-falsifier-probe:local",
        ],
        text=True,
    ).strip()
    metadata = {
        "binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
        "suite_sha256": hashlib.sha256(
            "".join(task.prompt + task.test_code + DELIVERY for task in tasks).encode()
        ).hexdigest(),
        "tasks": CASES,
        "image": image,
    }
    before = (
        load_baseline(args.baseline_jsonl, metadata) if args.baseline_jsonl else None
    )
    print(json.dumps(metadata), flush=True)

    def interrupt(signum, _frame):
        raise SystemExit(128 + signum)

    signal.signal(signal.SIGTERM, interrupt)
    if args.output:
        args.output.mkdir(mode=0o700)
        archive = nullcontext(args.output)
    else:
        archive = tempfile.TemporaryDirectory(prefix="soryu-afbr-", dir="/tmp")
    rows = []
    with archive as directory:
        for task in tasks:
            row = run_task(image, Path(directory) / task.id, task)
            print(json.dumps(row, ensure_ascii=False), flush=True)
            rows.append(row)
    if before:
        result = compare(before, rows)
        print(json.dumps(result, ensure_ascii=False), flush=True)
        return int(not result["accepted"])
    return 0


if __name__ == "__main__":
    sys.exit(main())
