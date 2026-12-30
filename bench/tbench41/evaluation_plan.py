"""評価前に公開入力・採点器・校正用の提出物を照合し、固定した試行順を出力する。"""

import argparse
import hashlib
import json
import re
from pathlib import Path

from report import EXCLUDED

PLAN_PATH = Path(__file__).with_name("evaluation.json")
PLAN_BYTES = PLAN_PATH.read_bytes()
PLAN = json.loads(PLAN_BYTES)
PLAN_SHA256 = hashlib.sha256(PLAN_BYTES).hexdigest()
CACHE = Path.home() / ".cache/harbor/tasks/packages/terminal-bench"


def schedule(plan, group):
    if group not in ("development", "final"):
        raise ValueError("回帰と校正は未使用課題の比較に含めません")
    unseen = plan["development"] + plan["final"]
    all_tasks = plan["regression"] + unseen
    order = plan["paired_order"]
    pins = plan["pins"]
    if (
        len(set(all_tasks)) != len(all_tasks)
        or set(unseen) & (set(plan["other_used"]) | EXCLUDED.keys())
        or plan[group]
        != sorted(
            plan[group],
            key=lambda name: hashlib.sha256(f"{plan['seed']}/{name}".encode()).digest(),
        )
        or set(all_tasks) != pins.keys()
        or len({p["instruction_sha256"] for p in pins.values()}) != len(all_tasks)
        or len(plan["regression"]) != 8
        or len(plan["calibration"]) != 3
        or len(plan["final"]) != plan["adoption"]["min_tasks"]
        or order != [["baseline", "candidate"], ["candidate", "baseline"]]
    ):
        raise ValueError("課題の重複、欠落または試行順の変更があります")
    return [(task, arm) for i, task in enumerate(plan[group]) for arm in order[i % 2]]


def check_calibration(trial, case, pin, package):
    task = json.loads((trial / "lock.json").read_text())["task"]
    if (
        task["name"] != "terminal-bench/" + trial.name.split("__")[0]
        or task["digest"] != "sha256:" + pin["package_sha256"]
    ):
        raise ValueError(f"校正用の課題が変化しています {trial.name}")
    for root, files in [
        (trial / "artifacts", {case["artifact"]: case["sha256"]}),
        (package / "environment", case["inputs"]),
    ]:
        for name, expected in files.items():
            path = root / name
            if (
                not path.is_relative_to(root)
                or path.resolve() != path
                or hashlib.sha256(path.read_bytes()).hexdigest() != expected
            ):
                raise ValueError(
                    f"校正用の公開入力または保存誤答が変化しています {trial.name}"
                )


def check_package(package, name, pin):
    import tomllib

    from harbor.models.task.task import strip_canary

    if not re.fullmatch(r"[a-z0-9-]+", name) or not re.fullmatch(
        r"[0-9a-f]{64}", pin["package_sha256"]
    ):
        raise ValueError("課題名またはパッケージの版が不正です")
    config = (package / "task.toml").read_bytes()
    task = tomllib.loads(config.decode())
    instruction = strip_canary((package / "instruction.md").read_text())
    verifier = task["verifier"]
    if (
        package.name != pin["package_sha256"]
        or task["task"]["name"] != "terminal-bench/" + name
        or hashlib.sha256(instruction.encode()).hexdigest() != pin["instruction_sha256"]
        or hashlib.sha256(config).hexdigest() != pin["task_sha256"]
        or not task["environment"]["docker_image"].endswith(
            "@sha256:" + pin["environment_sha256"]
        )
        or verifier["environment_mode"] != "separate"
        or not verifier["environment"]["docker_image"].endswith(
            "@sha256:" + pin["verifier_sha256"]
        )
    ):
        raise ValueError(f"固定した入力、環境または採点器と一致しません {name}")
    return task["artifacts"]


def preflight(job, cache=CACHE):
    from importlib.metadata import version

    from candidate_archive import validate

    if version("harbor") != PLAN["harbor"]:
        raise ValueError("Harbor の版が評価計画と一致しません")
    orders = {group: schedule(PLAN, group) for group in ("development", "final")}
    for name, pin in PLAN["pins"].items():
        paths = check_package(cache / name / pin["package_sha256"], name, pin)
        if name not in PLAN["regression"]:
            validate(paths)
    for trial, case in PLAN["calibration"].items():
        name = trial.split("__")[0]
        pin = PLAN["pins"][name]
        check_calibration(job / trial, case, pin, cache / name / pin["package_sha256"])
    return orders


def check_series(order, versions, trials):
    builds = {}
    for arm, version_path in zip(("baseline", "candidate"), versions, strict=True):
        snapshot = json.loads((version_path / "manifest.json").read_text())
        if (
            snapshot["evaluation_sha256"] != PLAN_SHA256
            or snapshot["settings"] != PLAN["settings"]
        ):
            raise ValueError(f"事前記録が評価計画と異なります {arm}")
        builds[arm] = snapshot["binary_sha256"]
    dependencies = {}
    last_end = 0
    for (name, arm), trial in zip(order, trials, strict=True):
        lock = json.loads((trial / "lock.json").read_text())
        capture = json.loads((trial / "agent/capture.json").read_text())
        pin = PLAN["pins"][name]
        if (
            lock["task"]["name"] != "terminal-bench/" + name
            or lock["task"]["digest"] != "sha256:" + pin["package_sha256"]
            or lock["agent"]["model_name"] != PLAN["model"]
            or lock["verifier"]["environment_mode"] != "separate"
            or lock["verifier"]["disable"]
            or capture["evaluation_sha256"] != PLAN_SHA256
            or capture["instruction_sha256"] != pin["instruction_sha256"]
            or capture["task_sha256"] != pin["task_sha256"]
            or not capture["image"].endswith("@sha256:" + pin["environment_sha256"])
            or capture["dependencies_changed"] is not False
            or dependencies.get(name, capture["dependencies"])
            != capture["dependencies"]
            or capture["settings"] != PLAN["settings"]
            or capture["archive_errors"] != []
            or not last_end <= capture["started_at"] < capture["archive_finished_at"]
            or builds[arm] != capture["binary_sha256"]
        ):
            raise ValueError(f"試行順または実行条件が計画と異なります {name} {arm}")
        dependencies[name] = capture["dependencies"]
        last_end = capture["archive_finished_at"]
    return builds


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("job", type=Path, help="保存誤答3件を含むジョブ")
    series = parser.add_mutually_exclusive_group()
    for group in ("development", "final"):
        series.add_argument(
            "--" + group,
            nargs="+",
            type=Path,
            help="現行版と変更版の事前記録、続けて実行順の試行ディレクトリ",
        )
    args = parser.parse_args()
    orders = preflight(args.job.resolve(strict=True))
    for group in ("development", "final"):
        if paths := getattr(args, group):
            orders["builds"] = check_series(orders[group], paths[:2], paths[2:])
    print(json.dumps(orders, indent=2))
