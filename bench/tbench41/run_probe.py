"""保存した反証器を同一課題の提出物に適用し、校正用の証拠を残す。"""

import argparse
import json
import re
import shutil
import subprocess
import time
from pathlib import Path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("probe", type=Path, help="固定する Python 検査")
    parser.add_argument("output", type=Path, help="新規の証拠ディレクトリ")
    parser.add_argument(
        "trials", nargs="+", type=Path, help="Harbor の試行ディレクトリ"
    )
    parser.add_argument("--data", type=Path, help="/app/data に置く公開入力")
    parser.add_argument("--requirement", required=True, help="検査対象の仕様")
    parser.add_argument(
        "--expected", required=True, help="検査が比較する期待値と許容差"
    )
    parser.add_argument("--image", default="soryu-falsifier-probe:local")
    args = parser.parse_args()
    trials = [trial.resolve(strict=True) for trial in args.trials]
    if len(set(trials)) != len(trials):
        parser.error("同じ提出物が重複しています")
    outputs = args.output.resolve()
    data = args.data.resolve(strict=True) if args.data else None
    if data and (not data.is_dir() or outputs.is_relative_to(data)):
        parser.error("公開入力には出力先と独立したディレクトリを指定してください")
    tasks = []
    for trial in trials:
        task = json.loads((trial / "lock.json").read_text())["task"]
        name = task["name"].removeprefix("terminal-bench/")
        if not re.fullmatch(r"[A-Za-z0-9_-]+", name) or not trial.name.startswith(
            name + "__"
        ):
            parser.error("課題名と試行名が一致しません")
        tasks.append((name, task["digest"]))
        if outputs.is_relative_to(trial.parent) or not (trial / "artifacts").is_dir():
            parser.error(
                "提出物と独立した出力先、および保存済みの artifacts が必要です"
            )
    if len(set(tasks)) != 1:
        parser.error("同じ課題と版の提出物を指定してください")
    task, digest = tasks[0]
    image = subprocess.check_output(
        ["docker", "image", "inspect", "--format", "{{.Id}}", "--", args.image],
        text=True,
    ).strip()
    probe = args.probe.resolve(strict=True)
    outputs.mkdir(mode=0o700)
    folder = outputs / task
    folder.mkdir()
    saved = folder / "probe.py"
    shutil.copyfile(probe, saved)
    recipe = {
        "requirement": args.requirement,
        "expected": args.expected,
        "digest": digest,
        "image": image,
        "data": str(data) if data else None,
    }
    (folder / "check.json").write_text(json.dumps(recipe, ensure_ascii=False, indent=2))
    rows = []
    empty = outputs / "empty"
    empty.mkdir()
    for index, trial in enumerate(trials):
        dest = folder / str(index)
        dest.mkdir()
        mounts = [(saved, "/check.py")]
        for name in ("app", "results"):
            source = trial / "artifacts" / name
            if source.resolve() != source or (source.exists() and not source.is_dir()):
                parser.error(f"通常の提出物ディレクトリが必要です: {source}")
            if name == "app" and data:
                # Docker cannot add /app/data beneath a read-only bind mount.
                for child in sorted(source.iterdir()) if source.exists() else ():
                    if child.name == "data":
                        parser.error("提出物の /app/data と --data が重複しています")
                    if child.is_symlink():
                        parser.error(f"マウント元にリンクは使えません: {child}")
                    mounts.append((child, "/app/" + child.name))
            elif source.exists():
                mounts.append((source, "/" + name))
            else:
                mounts.append((empty, "/" + name))
        if data:
            mounts.append((data, "/app/data"))
        command = [
            "docker",
            "run",
            "--rm",
            "--log-driver=none",
            "--pull=never",
            "--network=none",
            "--read-only",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges",
            "--pids-limit=96",
            "--memory=2g",
            "--cpus=2",
            "--tmpfs=/tmp:exec,size=512m",
            "-w",
            "/app",
        ]
        for source, target in mounts:
            if ":" in str(source):
                parser.error("マウント元のパスにコロンは使えません")
            command.extend(["-v", f"{source}:{target}:ro"])
        command.extend(
            [image, "timeout", "-k", "3", "180", "python", "-B", "/check.py"]
        )
        (dest / "command.json").write_text(json.dumps(command))
        log = dest / "run.log"
        start = time.monotonic()
        # Bound generated output on the host, including when a check keeps printing.
        limit = 1024 * 1024
        written = 0
        with (
            subprocess.Popen(
                command, stdout=subprocess.PIPE, stderr=subprocess.STDOUT
            ) as run,
            log.open("wb") as stream,
        ):
            for chunk in iter(lambda: run.stdout.read(65536), b""):
                stream.write(chunk[: max(0, limit - written)])
                written += len(chunk)
            code = run.wait()
            if written > limit:
                stream.write(b"\nINCONCLUSIVE output truncated\n")
        rows.append(
            {
                "task": task,
                "trial": trial.name,
                "job": trial.parent.name,
                "code": code,
                "exec_s": time.monotonic() - start,
                "gen_s": None,
                "evidence": str(log.relative_to(outputs)),
            }
        )
    (outputs / "results.json").write_text(json.dumps(rows, indent=2) + "\n")


if __name__ == "__main__":
    main()
