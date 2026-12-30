"""反証器の観測を公式成績と照合し、校正表を標準出力に書く。"""

import argparse
import json
import math
import re
from collections import Counter
from pathlib import Path

if __package__:
    from . import report
else:
    import report


VERDICTS = ("counterexample", "noCounterexample", "insufficient", "checkerError")


def verdict(code, log):
    if type(code) is not int:
        raise ValueError("終了値は整数で指定してください")
    if code not in (0, 42):
        return "checkerError"
    marks = set(
        re.findall(r"^(TESTED|INCONCLUSIVE|SOFT|HARD|VIOLATION)\b", log, re.MULTILINE)
    )
    if marks & {"INCONCLUSIVE", "SOFT"}:
        return "insufficient"
    if code == 42 and marks & {"TESTED", "HARD", "VIOLATION"}:
        return "counterexample"
    if code == 0 and "TESTED" in marks and not marks & {"HARD", "VIOLATION"}:
        return "noCounterexample"
    return "insufficient"


def duration(value):
    if type(value) not in (float, int) or not math.isfinite(value) or value < 0:
        raise ValueError("時間には有限の非負秒数が必要です")
    return value


def under(root, relative):
    path = (root / relative).resolve()
    if not path.is_relative_to(root):
        raise ValueError("証拠のパスが指定ディレクトリの外にあります")
    return path


def calibrate(archive, jobs):
    archive, jobs = archive.resolve(), jobs.resolve()
    records = json.loads(under(archive, "results.json").read_text())
    if not isinstance(records, list):
        raise TypeError("results.json には提出物の配列が必要です")
    trials = []
    indices = Counter()
    seen_trials, seen_logs = set(), set()
    counts = {
        grade: dict.fromkeys(VERDICTS, 0)
        for grade in ("solved", "unsolved", "no-reward")
    }
    for entry in records:
        task, job, trial = (entry[key] for key in ("task", "job", "trial"))
        if not all(
            isinstance(k, str) and re.fullmatch(r"[A-Za-z0-9][\w.-]*", k, re.ASCII)
            for k in (task, job, trial)
        ):
            raise ValueError("課題・ジョブ・提出物名が不正です")
        evidence = entry.get("evidence", f"{task}/{indices[task]}/run.log")
        indices[task] += 1
        if not isinstance(evidence, str) or not re.fullmatch(
            re.escape(task) + r"/[0-9]+/run\.log", evidence
        ):
            raise ValueError("evidence には課題内の実行ログが必要です")
        log = under(archive, evidence)
        result = under(jobs, Path(job) / trial / "result.json")
        if result in seen_trials or log in seen_logs:
            raise ValueError("提出物または実行ログが重複しています")
        seen_trials.add(result)
        seen_logs.add(log)
        official = report.row(result)
        if official["task"] != task:
            raise ValueError(f"公式記録と課題名が一致しません: {trial}")
        advice = verdict(entry["code"], log.read_text(errors="replace"))
        gen_s = entry["gen_s"]
        trials.append(
            {
                "job": job,
                "trial": trial,
                "task": task,
                "official": official["result"],
                "advice": advice,
                "code": entry["code"],
                "evidence": evidence,
                "gen_s": None if gen_s is None else duration(gen_s),
                "exec_s": duration(entry["exec_s"]),
            }
        )
        counts[official["result"]][advice] += 1
    return {"trials": trials, "counts": counts}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "archive", type=Path, help="results.json のある実験ディレクトリ"
    )
    parser.add_argument(
        "jobs", type=Path, help="Harbor のジョブを格納した親ディレクトリ"
    )
    args = parser.parse_args()
    try:
        result = calibrate(args.archive, args.jobs)
    except (OSError, KeyError, ValueError, TypeError) as error:
        parser.exit(1, f"校正に失敗しました: {error}\n")
    print(json.dumps(result, ensure_ascii=False, indent=2))


if __name__ == "__main__":
    main()
