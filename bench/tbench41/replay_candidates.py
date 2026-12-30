"""最終選択後、同じ課題の新規環境で全候補を公式採点する。"""

import argparse
import hashlib
import json
import os
import re
import subprocess
import tomllib
from pathlib import Path

from candidate_archive import (
    artifact_paths,
    candidate_records,
    dependency_hash,
    packages,
    restore,
    validate,
)
from candidate_report import audit, score
from harbor.agents.base import BaseAgent


class RestoreAgent(BaseAgent):
    def __init__(self, *args, candidate_dir, **kwargs):
        super().__init__(*args, **kwargs)
        self.directory = Path(candidate_dir)

    @staticmethod
    def name():
        return "restore"

    def version(self):
        return "1"

    async def setup(self, environment):
        pass

    async def run(self, instruction, environment, context):
        capture = json.loads((self.directory.parents[1] / "capture.json").read_text())
        if (
            capture["instruction_sha256"]
            != hashlib.sha256(instruction.encode()).hexdigest()
        ):
            raise ValueError("復元した課題の指示が異なります")
        if capture["image"] != environment.task_env_config.docker_image or capture[
            "dependencies"
        ] != dependency_hash(await packages(environment)):
            raise ValueError("復元環境に差があります")
        await restore(environment, artifact_paths(environment), self.directory)


def reward(trial, trial_id=None):
    result = json.loads((trial / "result.json").read_text())
    if trial_id is not None and trial_id != result.get("id"):
        raise ValueError("候補と公式採点の試行IDが異なります")
    value = ((result.get("verifier_result") or {}).get("rewards") or {}).get("reward")
    if (
        result.get("exception_info")
        or type(value) not in (float, int)
        or not 0 <= value <= 1
    ):
        raise ValueError(f"公式採点が成立しませんでした {trial}")
    return value


def verify_artifacts(trial, directory, paths):
    validate(paths)
    entries = json.loads((directory / "manifest.json").read_text())["files"]
    if list(entries) != paths:
        raise ValueError("公式の提出先と候補の提出先が異なります")
    for name, entry in entries.items():
        root = trial / "artifacts"
        submitted = root / name[1:]
        if submitted.resolve() != root.resolve() / name[1:]:
            raise ValueError("公式提出先のリンクは禁止です")
        if entry is None and not submitted.exists():
            continue
        if not entry or not submitted.is_file():
            raise ValueError("公式提出物と候補の有無が異なります")
        with submitted.open("rb") as stream:
            if hashlib.file_digest(stream, "sha256").hexdigest() != entry["sha256"]:
                raise ValueError("公式提出物と候補の内容が異なります")


def run_candidate(package, directory, jobs, paths):
    job = directory.name
    config = jobs / f"{job}.agent.json"
    agent = {
        "import_path": "replay_candidates:RestoreAgent",
        "model_name": "local/restore",
        "kwargs": {"candidate_dir": str(directory.resolve())},
    }
    config.write_text(json.dumps({"agents": [agent]}))
    subprocess.run(
        [
            "uvx",
            "--from",
            "harbor==0.28.0",
            "harbor",
            "run",
            "-p",
            str(package),
            "-e",
            "apple-container",
            "--config",
            str(config),
            "--jobs-dir",
            str(jobs),
            "--job-name",
            job,
            "-n",
            "1",
            "-y",
        ],
        check=True,
        env=dict(
            os.environ,
            PYTHONPATH=str(Path(__file__).resolve().parent),
            LITELLM_LOCAL_MODEL_COST_MAP="True",
        ),
    )
    (result,) = (jobs / job).glob("*/result.json")
    lock = json.loads(result.with_name("lock.json").read_text())["task"]
    if lock["digest"] != "sha256:" + package.name:
        raise ValueError("復元した課題の版が異なります")
    verify_artifacts(result.parent, directory, paths)
    return reward(result.parent)


def static_verifier(task, trial):
    verifier = task.get("verifier", {})
    image = verifier.get("environment", {}).get("docker_image", "")
    paths = task.get("artifacts", [])
    validate(paths)
    if (
        verifier.get("environment_mode") != "separate"
        or not re.fullmatch(r".+@sha256:[0-9a-f]{64}", image)
        or not all(
            name.startswith("/results/")
            and Path(name).suffix in {".csv", ".tsv", ".txt"}
            for name in paths
        )
    ):
        return False
    artifacts = trial / "artifacts"
    logs = artifacts / "logs/artifacts"
    manifest = json.loads((artifacts / "manifest.json").read_text())
    return (
        {entry["source"] for entry in manifest} == {*paths, "/logs/artifacts"}
        and all(
            entry["status"] == "ok" and not entry.get("service") for entry in manifest
        )
        and logs.is_dir()
        and logs.resolve() == artifacts.resolve() / "logs/artifacts"
        and not any(logs.iterdir())
    )


def verify_records(candidates, capture, events, ids):
    if {p.name for p in candidates.iterdir()} != set(ids):
        raise ValueError("保存された候補と生成記録が一致しません")
    changed = capture["dependencies"] != capture["dependencies_after"]
    records = candidate_records(events) if "trial_id" in capture else None
    for event in events:
        data = event["data"]
        if event["kind"] != "solver" or data["phase"] != "candidate_end":
            continue
        cid = data["candidate_id"]
        directory = candidates / cid
        path = directory / "manifest.json"
        if directory.is_symlink() or path.is_symlink():
            raise ValueError("復元元のリンクは禁止です")
        content = path.read_bytes()
        manifest = json.loads(content)
        if manifest["checkpoint"] != data["checkpoint"]:
            raise ValueError("保存状態と候補IDの対応が不正です")
        if records is None:
            if set(manifest) != {"checkpoint", "files"} or "manifests" in capture:
                raise ValueError("候補の試行IDが欠けています")
            continue
        if (
            manifest.get("trial_id") != capture["trial_id"]
            or hashlib.sha256(content).hexdigest() != capture["manifests"][cid]
            or any(manifest[key] != value for key, value in records[cid].items())
        ):
            raise ValueError("保存した候補と試行記録が一致しません")
        diff = manifest["dependency_diff"]
        changed |= bool(diff["added"] or diff["removed"])
    return changed


def replay(trial, jobs):
    lock = json.loads((trial / "lock.json").read_text())
    task = trial.name.split("__")[0]
    digest = lock["task"]["digest"].removeprefix("sha256:")
    if (
        not re.fullmatch(r"[a-z0-9][a-z0-9-]*", task)
        or lock["task"]["name"] != f"terminal-bench/{task}"
        or not re.fullmatch("[0-9a-f]{64}", digest)
        or lock["environment"]["type"] != "apple-container"
    ):
        raise ValueError("試行名、課題の版、または実行環境が不正です")
    package = (
        Path.home() / ".cache/harbor/tasks/packages/terminal-bench" / task / digest
    )
    if not (package / "task.toml").is_file():
        raise FileNotFoundError(package)
    agent = trial / "agent"
    capture = json.loads((agent / "capture.json").read_text())
    official = reward(trial, capture.get("trial_id"))
    config = (package / "task.toml").read_bytes()
    if (
        "trial_id" in capture
        and hashlib.sha256(config).hexdigest() != capture["task_sha256"]
    ):
        raise ValueError("課題の設定または採点器が変化しています")
    task_config = tomllib.loads(config.decode())
    paths = task_config["artifacts"]
    if capture.get("archive_errors") != [] or not capture.get("archive_finished_at"):
        raise ValueError("提出物の保存が完了していません")
    events = [
        json.loads(line) for line in (agent / "events.jsonl").read_text().splitlines()
    ]
    ids, selected = audit(events)
    candidates = agent / "candidates"
    changed = verify_records(candidates, capture, events, ids)
    if changed and not static_verifier(task_config, trial):
        raise ValueError(
            "依存関係が変化し、独立した静的採点と空の /logs/artifacts を確認できません"
        )
    verify_artifacts(trial, candidates / selected, paths)
    jobs.mkdir(mode=0o700, parents=True)
    rewards = {}
    for cid in [selected, *(k for k in ids if k != selected)]:
        rewards[cid] = run_candidate(package, candidates / cid, jobs, paths)
        if cid == selected and rewards[cid] != official:
            raise ValueError("選択候補の再評価が公式点と一致しません")
    result = score(ids, selected, official, rewards)
    result.update(
        dependencies_changed=changed, comparison="held" if changed else "comparable"
    )
    (jobs / "comparison.json").write_text(
        json.dumps(
            dict(result, ids=ids, rewards=rewards, selected=selected, official=official)
        )
    )
    return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("trial", type=Path)
    parser.add_argument("jobs", type=Path)
    args = parser.parse_args()
    print(json.dumps(replay(args.trial, args.jobs)))
