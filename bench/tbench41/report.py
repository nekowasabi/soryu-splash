"""Per-task CSV and progress for a harbor job, always over the official 66 tasks."""

import csv
import json
import sys
from datetime import datetime
from pathlib import Path

TOTAL = 66
LEGACY_CONTEXT = 65536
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
        return f"中継が応答を拒否 (最後の応答は {last.get('finish')}、出力 {last.get('completion_tokens')})"
    return " ".join(error.split())[:160]


def row(path):
    trial = json.loads(path.read_text())
    log = path.parent / "agent/requests.jsonl"
    lines = log.read_text().splitlines() if log.exists() else []
    last = json.loads(lines[-1]) if lines else {}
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


def thinking_capped(call):
    """Splash shrinks the budget with the room the window leaves (its _thinking_budget in backend.py)."""
    budget, limit = call.get("thinking_token_budget"), call.get("max_tokens")
    if not budget or call.get("reasoning_tokens") is None:
        return False
    room = call.get("context_limit", LEGACY_CONTEXT) - call["prompt_tokens"]
    if room < limit:
        budget = budget * room // min(limit, budget + room)
    return call["reasoning_tokens"] >= budget


def candidate_stops(events):
    by_id = {}
    legacy = {}
    for event in events:
        if event["kind"] != "solver":
            continue
        data = event["data"]
        phase = data["phase"]
        cid = data.get("candidate_id")
        if phase in ("candidate_start", "candidate_end") and not cid:
            raise ValueError(f"{phase} には candidate_id が必要です")
        if phase == "candidate_start":
            if cid in by_id:
                raise ValueError(f"candidate_start が重複しています {cid}")
            by_id[cid] = None
        elif phase == "candidate_end":
            if by_id.get(cid) is not None:
                raise ValueError(
                    f"candidate_end が重複しています。再検査は gate に記録してください {cid}"
                )
            by_id[cid] = data
        elif phase == "gate" and not cid and data.get("stop_reason"):
            legacy[data["family"]] = data["stop_reason"]

    ends = [data for data in by_id.values() if data is not None]
    reasons = (
        [data["stop_reason"] for data in ends if data.get("stop_reason")]
        if by_id
        else legacy.values()
    )
    return {
        "candidate_stops_recorded": len(reasons),
        "candidate_interrupted": sum(
            data.get("disposition") == "interrupted" for data in ends
        ),
        "candidate_without_checkpoint": len(by_id)
        - sum(bool(data.get("checkpoint")) for data in ends),
        "candidate_turn_limits": sum(reason == "turn_limit" for reason in reasons),
    }


def cuts(job):
    """How answers were cut, per trial; a trial without a result still counts."""
    rows = []
    for log in sorted(Path(job).glob("*/agent/requests.jsonl")):
        calls = [json.loads(line) for line in log.read_text().splitlines()]
        trial = log.parents[1]
        done = trial / "result.json"
        end = row(done) if done.exists() else {"task": trial.name.split("__")[0]}
        cut = [c for c in calls if c.get("finish") == "length"]
        # Why: rows from the relay before stage 1 carry no limit; it always asked for 6000.
        full = [c for c in cut if c["completion_tokens"] >= c.get("max_tokens", 6000)]
        capped = [c for c in calls if thinking_capped(c)]
        candidates = [
            c
            for c in calls
            if c.get("reasoning_tokens") is not None
            and (
                bool(c["candidate_id"])
                if "candidate_id" in c
                else c.get("thinking_token_budget") in (12288, 24576)
            )
        ]
        events = log.with_name("events.jsonl")
        lines = events.read_text().splitlines() if events.exists() else ()
        rows.append(
            {
                "task": end["task"],
                "result": end.get("result", "no-result"),
                "requests": len(calls),
                "cuts": len(cut),
                "cuts_at_limit": len(full),
                "cuts_at_window": len(cut) - len(full),
                "ended_on_cut": int(
                    end.get("stop") == "error"
                    and bool(calls)
                    and calls[-1].get("finish") == "length"
                ),
                "window_refusals": sum(
                    "context window" in c.get("error", "") for c in calls
                ),
                "thinking_capped": len(capped),
                "candidate_requests": len(candidates),
                "candidate_thinking_capped": sum(map(thinking_capped, candidates)),
                **candidate_stops(map(json.loads, lines)),
                "capped_then_answered": sum(
                    c["finish"] in ("stop", "tool_calls") for c in capped
                ),
                "timeout": int(end.get("exception") == "AgentTimeoutError"),
                "model_sec": round(sum(c["sec"] for c in calls)),
                "cut_sec": round(sum(c["sec"] for c in cut)),
            }
        )
    total = {k: sum(r[k] for r in rows) for k in rows[0] if k not in ("task", "result")}
    return [*rows, {"task": "total", "result": "", **total}]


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
    if args[1:] == ["--cuts"]:
        rows = cuts(args[0])
        out = csv.DictWriter(sys.stdout, list(rows[0]), lineterminator="\n")
        out.writeheader()
        out.writerows(rows)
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
