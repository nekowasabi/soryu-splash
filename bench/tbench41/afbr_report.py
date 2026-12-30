"""Harbor のジョブから AFBR 評価対象8問の成績と実測値を CSV で出力する。"""

import argparse
import csv
import json
import sys
from pathlib import Path

from report import row

TASKS = (
    "biped-contact-dynamics",
    "foodstuff-beta-activity",
    "freecad-platform-drawing",
    "gsea-proteomics",
    "ks-solver-cpp",
    "roy-polymorph-cn",
    "sound-change-cascade",
    "vf2-speedup-networkx",
)
FIELDS = (
    "task",
    "result",
    "reward",
    "v0_prefix_hit_ratio",
    "first_falsifier_prompt_ms",
    "falsifier_count",
    "gate_check_records",
    "hard_failure_records",
    "rewind_count",
    "fixed_suite",
    "comparison_completed",
    "deeper_count",
    "continue_count",
    "wider_count",
)


def records(path):
    if path.is_file():
        with path.open() as lines:
            for line in lines:
                yield json.loads(line)


def metrics(trial):
    events = trial / "agent/events.jsonl"
    if not events.is_file():
        return {}
    phases = [e["data"] for e in records(events) if e["kind"] == "solver"]
    first = next(
        (p for p in phases if p["phase"] == "falsifier_usage"),
        {},
    )
    v0_tokens, cached = first.get("v0_tokens"), first.get("cached_tokens")
    gates = [p for p in phases if p["phase"] == "gate"]
    rewinds = [p for p in phases if p["phase"] == "rewind"]
    checks = [c for gate in gates for c in gate["verdict"]["checks"]]
    return {
        "v0_prefix_hit_ratio": min(cached, v0_tokens) / v0_tokens
        if cached is not None and v0_tokens
        else None,
        "first_falsifier_prompt_ms": first.get("prompt_ms"),
        "falsifier_count": sum(p["phase"] == "falsifier" for p in phases),
        "gate_check_records": sum(len(p["verdict"]["checks"]) for p in gates),
        "hard_failure_records": sum(p["hard_failures"] for p in gates),
        "rewind_count": len(rewinds),
        "fixed_suite": any(
            p.get("deterministic") for p in phases if p["phase"] == "falsifier"
        ),
        "comparison_completed": any(c.get("inconclusive") is False for c in checks),
        "deeper_count": sum(p.get("mode") == "Deeper" for p in rewinds),
        "continue_count": sum(p.get("mode") == "Continue" for p in rewinds),
        "wider_count": sum(
            p.get("mode") == "Wider" or ("mode" not in p and p.get("warm") is False)
            for p in rewinds
        ),
    }


def load(job):
    trials = {}
    for trial in sorted(Path(job).iterdir()):
        if not trial.is_dir():
            continue
        result_path = trial / "result.json"
        result = (
            row(result_path)
            if result_path.is_file()
            else {
                "task": trial.name.split("__", 1)[0],
                "result": "no-result",
                "reward": None,
            }
        )
        task = result["task"]
        if task not in TASKS:
            continue
        if task in trials:
            raise ValueError(f"ジョブ内に同じ課題が複数あります ({task})")
        trials[task] = {k: result[k] for k in FIELDS[:3]} | metrics(trial)
    return [
        dict.fromkeys(FIELDS) | trials.get(task, {"task": task, "result": "not-run"})
        for task in TASKS
    ]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("job", type=Path)
    rows = load(parser.parse_args().job)
    out = csv.DictWriter(sys.stdout, FIELDS, lineterminator="\n")
    out.writeheader()
    out.writerows(rows)


if __name__ == "__main__":
    main()
