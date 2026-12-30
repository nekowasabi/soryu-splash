#!/usr/bin/env python3
import csv
import json
import subprocess
import sys
import tempfile
from pathlib import Path

SKILL = Path(__file__).resolve().parent
REPORT = SKILL.parents[2] / "bench/tbench41/report.py"


def check_report(report, scratch):
    cases = [(None, "no-reward"), (0, "unsolved"), (0.99, "unsolved"), (1, "solved")]
    expected = {}
    for score, grade in cases:
        for advice in (
            "counterexample",
            "noCounterexample",
            "insufficient",
            "checkerError",
        ):
            name = f"{grade}-{score}-{advice}"
            path = scratch / name
            path.mkdir(exist_ok=True)
            trial = {
                "task_name": name,
                "agent_result": {"metadata": {"advice": advice}},
            }
            if score is not None:
                trial["verifier_result"] = {"rewards": {"reward": score}}
            (path / "result.json").write_text(json.dumps(trial))
            expected[name] = grade
    data = subprocess.check_output([sys.executable, report, scratch], text=True)
    actual = {row["task"]: row["result"] for row in csv.DictReader(data.splitlines())}
    return [name for name, grade in expected.items() if actual.get(name) != grade]


def main():
    if sys.argv[1:] not in ([], ["--mutation"]):
        sys.exit("usage: check.py [--mutation]")
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        if failures := check_report(REPORT, root):
            sys.exit(f"公式成績との不一致: {failures}")
        if sys.argv[1:]:
            source = REPORT.read_text()
            condition = "if (reward or 0) >= 1"
            if source.count(condition) != 1:
                sys.exit("壊し版の変更箇所を再確認してください")
            mutant = root / "report.py"
            mutant.write_text(
                source.replace(
                    condition, condition + ' and meta.get("advice") != "counterexample"'
                )
            )
            if "solved-1-counterexample" not in check_report(mutant, root):
                sys.exit("合格を取り消す壊し版を見逃しました")
            print("壊し版で公式合格の取り消しを検出")
    print("公式成績との一致を確認")


if __name__ == "__main__":
    main()
