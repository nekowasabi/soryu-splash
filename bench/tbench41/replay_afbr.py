"""保存済みの誤答3件に本番の盲検反証器を適用する。"""

import argparse
import asyncio
import hashlib
import json
import os
import re
import subprocess
from pathlib import Path

from docker_exec import isolated
from pi_local_agent import ROOT, Bridge

CASES = {
    "foodstuff-beta-activity__EWUyRZj": "app/results.txt",
    "ks-solver-cpp__V57fczs": "app/solution.cpp",
    "roy-polymorph-cn__VuBCGym": "results/TB3_Conf_Answers.csv",
}


def prepare(container, trial):
    task = trial.name.split("__")[0]
    lock = json.loads((trial / "lock.json").read_text())["task"]
    digest = lock["digest"].removeprefix("sha256:")
    if lock["name"] != "terminal-bench/" + task or not re.fullmatch(
        "[0-9a-f]{64}", digest
    ):
        raise ValueError("試行名または課題の版が不正です")
    source = Path.home() / ".cache/harbor/tasks/packages/terminal-bench" / task / digest
    public = source / "environment"
    inputs = [name for name in ("data", "oracle.hpp") if (public / name).exists()]
    if not inputs:
        raise ValueError("公開入力がありません")
    archive = subprocess.check_output(
        ["tar", "-cf", "-", *inputs],
        cwd=public,
        env=dict(os.environ, COPYFILE_DISABLE="1"),
    )
    subprocess.run(
        ["docker", "exec", "-i", container.id, "tar", "-xf", "-"],
        input=archive,
        check=True,
    )
    return source


async def replay(binary, container, trial, filename, output):
    source = prepare(container, trial)
    bridge = Bridge(container)
    async with await asyncio.start_server(bridge.handle, "127.0.0.1", 0) as server:
        proc = await asyncio.create_subprocess_exec(
            binary,
            "solver::saved::replay",
            "--ignored",
            "--exact",
            cwd=ROOT,
            env=dict(
                os.environ,
                REPLAY_TOKEN=bridge.token,
                REPLAY_CAPABILITIES=await bridge.preflight(),
                REPLAY_PORT=str(server.sockets[0].getsockname()[1]),
                REPLAY_INSTRUCTION=str(source / "instruction.md"),
                REPLAY_FILE=str(trial / "artifacts" / filename),
                REPLAY_DEST="/" + filename,
                REPLAY_OUTPUT=str(output),
            ),
        )
        code = await proc.wait()
    row = json.loads(output.read_text()) if output.exists() else {}
    result = {
        "trial": trial.name,
        "digest": source.name,
        "rejected": row.get("rejected"),
        "conclusive": row.get("conclusive", False),
    }
    if code or row.get("repair_error"):
        result["error"] = row.get("error") or row.get("repair_error") or code
    result["fixed_suite"] = any(
        e["phase"] == "falsifier" and e.get("deterministic")
        for e in row.get("events", [])
    )
    for event in row.get("events", []):
        if event["phase"] != "falsifier_usage":
            continue
        n = row["v0_tokens"]
        if n != event["v0_tokens"]:
            raise ValueError("V0 のトークン数が一致しません")
        result.update(event, share=min(n, event["cached_tokens"]) / n)
        break
    print(json.dumps(result), flush=True)
    return (
        "error" not in result
        and result["rejected"]
        and result["conclusive"]
        and (
            result["fixed_suite"]
            or (result.get("share", 0) >= 0.98 and result["prompt_ms"] < 150)
        )
    )


def build_binary():
    build = subprocess.check_output(
        [
            "cargo",
            "test",
            "--release",
            "--lib",
            "--no-run",
            "--message-format=json-render-diagnostics",
        ],
        cwd=ROOT,
    )
    (binary,) = [
        Path(x["executable"])
        for x in map(json.loads, build.splitlines())
        if x.get("executable")
    ]
    return binary


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("job", type=Path, help="保存済みの tb41-soryu-pr5-20261226b")
    parser.add_argument("output", type=Path, help="新規の証拠ディレクトリ")
    parser.add_argument(
        "--binary", type=Path, help="固定した Rust のライブラリテスト実行ファイル"
    )
    args = parser.parse_args()
    if not Path(os.environ.get("SORYU_SPLASH_SOCKET", "")).is_socket():
        parser.error("隔離 Splash のソケットが必要です")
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
    output = args.output.resolve()
    output.mkdir(mode=0o700)
    binary = args.binary.resolve(strict=True) if args.binary else build_binary()
    print(
        json.dumps(
            {
                "binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
                "image": image,
            }
        ),
        flush=True,
    )
    passed = []
    for name, filename in CASES.items():
        trial = args.job.resolve() / name
        dest = output / (name + ".json")
        with isolated(image) as container:
            passed.append(asyncio.run(replay(binary, container, trial, filename, dest)))
    return 0 if all(passed) else 1


if __name__ == "__main__":
    raise SystemExit(main())
