"""課題が公開した提出ファイルをチェックポイントから回収する。"""

import base64
import hashlib
import json
import re
import shlex
import tomllib
import uuid
from collections import Counter
from pathlib import PurePosixPath

MAX_BYTES = 32 * 1024 * 1024

# Why: Open each directory relative to its held descriptor, including the store itself.
COLLECT = """
import base64, os, stat, sys
fd = os.open('/', os.O_DIRECTORY)
try:
    for part in sys.argv[1].split('/')[1:]:
        child = os.open(part, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=fd)
        os.close(fd)
        fd = child
except FileNotFoundError:
    print('missing')
else:
    info = os.fstat(fd)
    if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
        raise ValueError('unsafe artifact')
    data = os.fdopen(fd, 'rb').read(int(sys.argv[2])+1)
    if len(data) > int(sys.argv[2]):
        raise ValueError('oversize artifact')
    print('file:%03o:' % (info.st_mode & 0o777) + base64.b64encode(data).decode())
"""


async def packages(environment):
    command = """python3 -IB - <<'PYTHON'
import importlib.metadata, json
packages = sorted((item.metadata.get('Name') or '', item.version or '') for item in importlib.metadata.distributions())
print(json.dumps(packages))
PYTHON"""
    result = await environment.exec(command)
    if result.return_code:
        raise ValueError("依存パッケージを照合できません")
    rows = json.loads(result.stdout)
    if not isinstance(rows, list):
        raise TypeError("依存パッケージの一覧が不正です")
    for row in rows:
        if (
            not isinstance(row, list)
            or len(row) != 2
            or not all(isinstance(item, str) for item in row)
            or not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9_.-]{0,127}", row[0])
            or not re.fullmatch(r"[0-9][a-zA-Z0-9_.+!-]{0,127}", row[1])
        ):
            raise ValueError("依存パッケージの名前または版が不正です")
    return sorted(map(tuple, rows))


def dependency_hash(rows):
    return hashlib.sha256(json.dumps(rows).encode()).hexdigest()


def dependency_diff(before, after):
    old, new = Counter(before), Counter(after)
    return {
        "added": sorted((new - old).elements()),
        "removed": sorted((old - new).elements()),
    }


def capture_settings(experiment):
    fields = {
        "minutes",
        "temperature",
        "extend_on_improvement",
        "thinking_token_budget",
        "turn_multiplier",
        "single_track",
        "capture_candidates",
        "retry_unverified",
        "deeper_summary",
        "stagnation_wider_once",
    }
    values = {
        key: value
        for key, value in experiment.items()
        if key in fields and (value is None or type(value) in (int, bool))
    }
    if experiment.get("effort") in ("high", "xhigh"):
        values["effort"] = experiment["effort"]
    return values


def public_solver_data(data):
    fields = (
        "phase",
        "candidate_id",
        "parent_id",
        "mode",
        "checkpoint",
        "disposition",
        "stop_reason",
        "status",
        "elapsed_ms",
        "max_turns",
        "remaining_ms",
        "remaining_turns",
        "max_tokens",
        "thinking_token_budget",
        "hard_failures",
        "verified",
        "warm",
        "deterministic",
        "v0_tokens",
        "cached_tokens",
        "prompt_ms",
        "episode_turn",
        "turns_left",
        "seconds_left",
        "conclusive",
    )
    record = {key: data[key] for key in fields if key in data}
    if "verdict" in data:
        record["verdict"] = {
            "checks": [
                {"inconclusive": check.get("inconclusive"), "code": check.get("code")}
                for check in data["verdict"].get("checks", [])
            ]
        }
    return record


def candidate_records(events):
    records = {}
    for event in events:
        if event["kind"] != "solver":
            continue
        data = event["data"]
        cid = data.get("candidate_id")
        if data["phase"] == "candidate_start":
            records[cid] = {
                "candidate_id": cid,
                "parent_id": data["parent_id"],
                "mode": data["mode"],
                "budget": {
                    key: data[key]
                    for key in (
                        "max_turns",
                        "remaining_ms",
                        "max_tokens",
                        "thinking_token_budget",
                    )
                },
                "gate_count": 0,
                "checkpoint": None,
                "disposition": "interrupted",
                "stop_reason": "missing_end",
                "elapsed_ms": None,
            }
        elif data["phase"] == "gate":
            records[cid]["gate_count"] += 1
        elif data["phase"] == "candidate_end":
            records[cid].update(
                {
                    key: data[key]
                    for key in (
                        "checkpoint",
                        "stop_reason",
                        "elapsed_ms",
                        "disposition",
                    )
                }
            )
    return records


async def collect(bridge, paths, directory, events, metadata):
    records = candidate_records(events)
    failures = metadata["archive_errors"] = []
    manifests = metadata["manifests"] = {}
    if not records:
        failures.append({"error": "missing_candidates"})
    try:
        after = await packages(bridge.environment)
        metadata["dependencies_after"] = dependency_hash(after)
    except (OSError, TypeError, ValueError, RuntimeError, TimeoutError) as error:
        after = None
        failures.append({"error": type(error).__name__})
    metadata["dependencies_changed"] = after != bridge.baseline
    for cid, record in records.items():
        try:
            if not isinstance(cid, str) or str(uuid.UUID(cid)) != cid:
                raise ValueError("候補IDが不正です")
            key = record["checkpoint"]
            delta = bridge.changes.get(key)
            if key is None:
                if len(records) != 1:
                    raise ValueError("分岐後の作業場所は復元元に使えません")
                if after is not None:
                    delta = dependency_diff(bridge.baseline, after)
            record.update(trial_id=metadata["trial_id"], dependency_diff=delta)
            dest = directory / cid
            await save(
                bridge.environment, bridge.store, key, paths, dest, record=record
            )
            manifests[cid] = hashlib.sha256(
                (dest / "manifest.json").read_bytes()
            ).hexdigest()
            if key is None or delta is None:
                failures.append({"candidate_id": cid, "error": "incomplete_checkpoint"})
            elif delta["added"] or delta["removed"]:
                metadata["dependencies_changed"] = True
        except (OSError, ValueError, RuntimeError, KeyError, TypeError) as error:
            failures.append({"candidate_id": cid, "error": type(error).__name__})


def artifact_paths(environment):
    task = environment.environment_dir.parent / "task.toml"
    with task.open("rb") as stream:
        return tomllib.load(stream)["artifacts"]


def validate(paths):
    if (
        not isinstance(paths, list)
        or not paths
        or not all(isinstance(name, str) for name in paths)
        or len(set(paths)) != len(paths)
    ):
        raise ValueError("提出ファイルの一覧が不正です")
    for name in paths:
        path = PurePosixPath(name)
        if (
            len(path.parts) < 3
            or path.parts[0] != "/"
            or path.parts[1] not in ("app", "results")
            or str(path) != name
            or any(
                part.startswith(".")
                or part.lower() == "test"
                or re.search(
                    r"(?i)(?:^|[._-])(?:private|hidden|tests|verifier|grader|credentials?|"
                    r"secrets?|tokens?|id_rsa|id_ed25519|id_ecdsa|id_dsa)(?:[._-]|$)",
                    part,
                )
                for part in path.parts
            )
            or path.suffix.lower() in (".key", ".pem", ".p12", ".pfx")
            or not name.isprintable()
        ):
            raise ValueError("保存対象は公開された提出ファイルに限ります")


async def save(environment, store, checkpoint, paths, directory, *, record=None):
    validate(paths)
    root = PurePosixPath("/tmp/.soryu-ws") / str(uuid.UUID(PurePosixPath(store).name))
    if str(root) != store:
        raise ValueError("保存領域が不正です")
    if checkpoint is None:
        if (
            not record
            or record["mode"] != "Primary"
            or record["gate_count"]
            or record["disposition"] not in ("unverified", "interrupted")
        ):
            raise ValueError("保存状態がありません")
    else:
        root /= str(uuid.UUID(checkpoint))
        ready = await environment.exec(f"test -f {root}/ready && test -d {root}/work")
        if ready.return_code:
            raise ValueError("チェックポイントが完成していません")
    entries = {}
    blobs = {}
    remaining = MAX_BYTES
    for i, name in enumerate(paths):
        _, prefix, *parts = PurePosixPath(name).parts
        source = (
            name
            if checkpoint is None
            else root.joinpath("work" if prefix == "app" else "results", *parts)
        )
        command = shlex.join(
            ["python3", "-ISB", "-c", COLLECT, str(source), str(remaining)]
        )
        result = await environment.exec(command)
        if result.return_code:
            raise ValueError(f"提出物を回収できません {name}")
        content = result.stdout.strip()
        if content == "missing":
            entries[name] = None
            continue
        if not content.startswith("file:"):
            raise ValueError("提出物の転送が不完全です")
        _, mode, payload = content.split(":", 2)
        if not re.fullmatch("[0-7]{3}", mode):
            raise ValueError("提出物の権限が不正です")
        data = base64.b64decode(payload, validate=True)
        if re.search(
            rb"(?i)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----|"
            rb"\bBearer[ \t]+[a-z0-9._~+/=-]+|"
            rb"""(?:access_token|api[_-]?key|password|client_secret|auth_token)["']?\s*[:=]\s*["']?[^\s"']+""",
            data,
        ):
            raise ValueError("提出物に認証情報が含まれる可能性があります")
        remaining -= len(data)
        if remaining < 0:
            raise ValueError("提出物の容量上限を超えました")
        blobs[i] = data
        entries[name] = {
            "mode": mode,
            "size": len(data),
            "sha256": hashlib.sha256(data).hexdigest(),
        }
    directory.mkdir(mode=0o700, parents=True)
    for index, blob in blobs.items():
        with (directory / str(index)).open("xb") as stream:
            stream.write(blob)
    manifest = {**(record or {}), "checkpoint": checkpoint, "files": entries}
    (directory / "manifest.json").write_text(json.dumps(manifest))
    return manifest


async def restore(environment, paths, directory):
    validate(paths)
    manifest = directory / "manifest.json"
    if directory.is_symlink() or manifest.is_symlink():
        raise ValueError("復元元のリンクは禁止です")
    entries = json.loads(manifest.read_text())["files"]
    if list(entries) != paths:
        raise ValueError("課題の提出ファイル一覧が一致しません")
    remaining = MAX_BYTES
    for i, name in enumerate(paths):
        entry = entries[name]
        path = shlex.quote(name)
        if entry is None:
            if (
                await environment.exec(f"test ! -e {path} && test ! -L {path}")
            ).return_code:
                raise ValueError("欠損を再現できません")
            continue
        blob = directory / str(i)
        if blob.is_symlink() or not blob.is_file() or blob.stat().st_size > remaining:
            raise ValueError("復元元のファイルが不正です")
        data = blob.read_bytes()
        remaining -= len(data)
        digest = hashlib.sha256(data).hexdigest()
        mode = entry["mode"]
        if not re.fullmatch("[0-7]{3}", mode):
            raise ValueError("復元する権限が不正です")
        if entry != {"mode": mode, "size": len(data), "sha256": digest}:
            raise ValueError("保存した提出物が変化しています")
        parent = shlex.quote(str(PurePosixPath(name).parent))
        result = await environment.exec(
            f'mkdir -p -- {parent} && test "$(realpath -m -- {path})" = {path}'
        )
        if result.return_code:
            raise ValueError("復元先が不正です")
        await environment.upload_file(blob, name)
        result = await environment.exec(
            f"cl=$(sha256sum -- {path}) && chmod {mode} -- {path} && "
            f'test "$(stat -c %a -- {path})" = {int(mode)} && echo "$cl"'
        )
        if result.return_code or result.stdout.split()[:1] != [digest]:
            raise ValueError("復元後のハッシュが一致しません")
