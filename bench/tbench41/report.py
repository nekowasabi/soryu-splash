"""Per-task CSV and progress for a harbor job, always over the official 66 tasks."""

import csv
import json
import sys
from datetime import datetime
from pathlib import Path

TOTAL = 66
GPU = "H100 が必要"
COMPOSE = "docker compose の別サービスが必要"
# Apple container (the only container runtime here) has neither.
EXCLUDED = dict.fromkeys(
    ["fp8-rmsnorm-gemm", "jax-speedrun-gpu", "math-eval-grader"], GPU
) | dict.fromkeys(
    [
        "ctr-optimization",
        "cumulative-layout-shift",
        "freight-dispatch-shift",
        "heat-pump-warranty",
        "intrastat-meldung",
        "kv-live-surgery",
        "legacy-utility-triage",
        "live-database-cutover",
        "medical-claims-processing",
        "nextjs-performance",
        "payments-pipeline-fix",
    ],
    COMPOSE,
)
FIELDS = [
    "task",
    "result",
    "reward",
    "input_tokens",
    "output_tokens",
    "requests",
    "agent_sec",
    "total_sec",
    "exception",
    "stop",
    "length_cuts",
    "note",
]


def seconds(span):
    if not span or not span.get("started_at") or not span.get("finished_at"):
        return None
    start, end = (
        # Why: run.sh uses the system python3, and before 3.11 it cannot read a trailing Z.
        datetime.fromisoformat(span[k].replace("Z", "+00:00")).replace(tzinfo=None)  # noqa: FURB162
        for k in ("started_at", "finished_at")
    )
    return round((end - start).total_seconds())


def note(meta, last):
    error = meta.get("pi_error") or ""
    if "Error code: 400" in error:
        return f"pilocal の中継が応答を拒否 (最後の応答は {last.get('finish')}、出力 {last.get('completion_tokens')})"
    return " ".join(error.split())[:160]


def row(path):
    trial = json.loads(path.read_text())
    log = path.parent / "agent/requests.jsonl"
    last = json.loads(log.read_text().splitlines()[-1]) if log.exists() else {}
    reward = ((trial.get("verifier_result") or {}).get("rewards") or {}).get("reward")
    agent = trial.get("agent_result") or {}
    meta = agent.get("metadata") or {}
    return {
        "task": trial["task_name"].removeprefix("terminal-bench/"),
        "result": "solved"
        if (reward or 0) >= 1
        else "unsolved"
        if reward is not None
        else "no-reward",
        "reward": reward,
        "input_tokens": agent.get("n_input_tokens"),
        "output_tokens": agent.get("n_output_tokens"),
        "requests": meta.get("requests"),
        "agent_sec": seconds(trial.get("agent_execution")),
        "total_sec": seconds(trial),
        "exception": (trial.get("exception_info") or {}).get("exception_type"),
        "stop": meta.get("stopped") or meta.get("pi_stop"),
        "length_cuts": meta.get("length_cuts"),
        "note": note(meta, last),
    }


def load(job):
    rows = [row(p) for p in sorted(Path(job).glob("*/result.json"))]
    names = [r["task"] for r in rows]
    if len(names) != len(set(names)):
        raise SystemExit("task appears twice in the job")
    return rows + [
        {"task": t, "result": "not-run", "note": why}
        for t, why in EXCLUDED.items()
        if t not in names
    ]


def progress(rows):
    ran = [r for r in rows if r["result"] != "not-run"]
    solved = sum(r["result"] == "solved" for r in ran)
    skipped = len(rows) - len(ran)
    return (
        f"実行済み {len(ran)} / 残り {TOTAL - len(rows)} / 環境非対応 {skipped}"
        f" / 解題 {solved} (66件中 {solved / TOTAL:.1%})"
    )


def main(args):
    if args == ["--exclude-args"]:
        print(" ".join(f"-x terminal-bench/{t}" for t in EXCLUDED))
        return
    rows = load(args[0])
    if args[1:] == ["--progress"]:
        print(progress(rows))
        return
    out = csv.DictWriter(sys.stdout, FIELDS, lineterminator="\n")
    out.writeheader()
    out.writerows(sorted(rows, key=lambda r: r["task"]))


if __name__ == "__main__":
    main(sys.argv[1:])
