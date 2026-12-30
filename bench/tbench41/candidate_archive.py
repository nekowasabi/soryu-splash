"""課題が公開した提出ファイルをチェックポイントから回収する。"""

import base64
import hashlib
import json
import re
import shlex
import tomllib
import uuid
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


async def dependencies(environment):
    command = """python3 -IB - <<'PYTHON'
import hashlib, importlib.metadata, json
packages = sorted((item.metadata.get('Name') or '', item.version or '') for item in importlib.metadata.distributions())
print(hashlib.sha256(json.dumps(packages).encode()).hexdigest())
PYTHON"""
    result = await environment.exec(command)
    if result.return_code or not re.fullmatch("[a-f0-9]{64}", result.stdout.strip()):
        raise ValueError("依存パッケージを照合できません")
    return result.stdout.strip()


def artifact_paths(environment):
    task = environment.environment_dir.parent / "task.toml"
    with task.open("rb") as stream:
        return tomllib.load(stream)["artifacts"]


def validate(paths):
    if not isinstance(paths, list) or not paths or len(set(paths)) != len(paths):
        raise ValueError("提出ファイルの一覧が不正です")
    for name in paths:
        path = PurePosixPath(name)
        if (
            len(path.parts) < 3
            or path.parts[0] != "/"
            or path.parts[1] not in ("app", "results")
            or str(path) != name
            or any(part.startswith(".") for part in path.parts)
            or path.suffix in (".key", ".pem")
            or path.name in ("id_rsa", "id_ed25519", "credentials")
        ):
            raise ValueError("保存対象は公開された提出ファイルに限ります")


async def save(environment, store, checkpoint, paths, directory):
    validate(paths)
    root = PurePosixPath("/tmp/.soryu-ws") / str(uuid.UUID(PurePosixPath(store).name))
    if str(root) != store:
        raise ValueError("保存領域が不正です")
    root /= str(uuid.UUID(checkpoint))
    ready = await environment.exec(f"test -f {root}/ready && test -d {root}/work")
    if ready.return_code:
        raise ValueError("チェックポイントが完成していません")
    directory.mkdir(mode=0o700, parents=True)
    entries = {}
    remaining = MAX_BYTES
    for i, name in enumerate(paths):
        _, prefix, *parts = PurePosixPath(name).parts
        source = root.joinpath("work" if prefix == "app" else "results", *parts)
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
        remaining -= len(data)
        if remaining < 0:
            raise ValueError("提出物の容量上限を超えました")
        with (directory / str(i)).open("xb") as stream:
            stream.write(data)
        entries[name] = {
            "mode": mode,
            "size": len(data),
            "sha256": hashlib.sha256(data).hexdigest(),
        }
    manifest = {"checkpoint": checkpoint, "files": entries}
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
