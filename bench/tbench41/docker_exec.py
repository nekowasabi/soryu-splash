"""Docker コンテナに Harbor のツールコマンドを転送する。"""

import asyncio
import subprocess
from contextlib import contextmanager
from types import SimpleNamespace


class Container:
    def __init__(self, id):
        self.id = id

    async def download_file(self, source_path, target_path):
        proc = await asyncio.create_subprocess_exec(
            "docker", "cp", f"{self.id}:{source_path}", str(target_path)
        )
        if await proc.wait():
            raise RuntimeError("候補の差分を保存できませんでした")

    async def exec(self, command):
        proc = await asyncio.create_subprocess_exec(
            "docker",
            "exec",
            self.id,
            "bash",
            "-c",
            command,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
        try:
            stdout, stderr = await proc.communicate()
        finally:
            if proc.returncode is None:
                proc.kill()
                await proc.wait()
        return SimpleNamespace(
            return_code=proc.returncode,
            stdout=stdout.decode(errors="replace"),
            stderr=stderr.decode(errors="replace"),
        )


@contextmanager
def isolated(image):
    container = Container(
        subprocess.check_output(
            [
                "docker",
                "run",
                "--detach",
                "--rm",
                "--pull=never",
                "--network=none",
                "--cap-drop=ALL",
                "--user=65534:65534",
                "--security-opt=seccomp=unconfined",
                "--tmpfs=/app:exec,uid=65534,gid=65534",
                "--tmpfs=/results:exec,uid=65534,gid=65534",
                "--security-opt=no-new-privileges",
                "--pids-limit=128",
                "--memory=2g",
                "--cpus=2",
                "--workdir=/app",
                image,
                "sleep",
                "3600",
            ],
            text=True,
        ).strip()
    )
    try:
        yield container
    finally:
        subprocess.run(
            ["docker", "rm", "-f", container.id],
            stdout=subprocess.DEVNULL,
            check=True,
            timeout=30,
        )
