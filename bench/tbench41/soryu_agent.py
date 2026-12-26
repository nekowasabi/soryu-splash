"""Harbor の試行ごとに専用のコンテナ実行先を Rust 版 soryu に渡す。"""

import asyncio
import hashlib
import json
import os
import secrets
import shlex
import tempfile
from pathlib import Path

from harbor.agents.base import BaseAgent

ROOT = Path(__file__).resolve().parents[2]
BINARY = ROOT / "target/release/soryu"


def wrap(command, limit):
    return f"""f=$(mktemp /tmp/soryu-out.XXXXXXXX) || exit 1
timeout -k 3 {limit} bash -c {shlex.quote(command)} </dev/null >"$f" 2>&1
code=$?
head -c 67108864 "$f"
if [ "$(wc -c < "$f")" -gt 67108864 ]; then
  printf '\\n[Output truncated: %s]\\n' "$f"
else
  rm -f "$f"
fi
exit "$code" """


class Bridge:
    def __init__(self, environment):
        self.environment = environment
        self.token = secrets.token_urlsafe(32)
        self.pending = set()

    async def handle(self, reader, writer):
        task = asyncio.current_task()
        self.pending.add(task)
        code = 403
        data = {}
        try:
            async with asyncio.timeout(12):
                head = await reader.readuntil(b"\r\n\r\n")
                request, *lines = head.decode("ascii").split("\r\n")
                headers = {
                    k.lower(): v.strip()
                    for k, v in (line.split(":", 1) for line in lines if line)
                }
                if request != "POST /tool HTTP/1.1" or not secrets.compare_digest(
                    headers.get("authorization", ""), "Bearer " + self.token
                ):
                    return
                size = int(headers["content-length"])
                if not 0 < size <= 1048576:
                    raise ValueError("invalid size")
                body = json.loads(await reader.readexactly(size))
            limit = max(1, min(int(body["timeout"]), 600))
            result = await asyncio.wait_for(
                self.environment.exec(wrap(body["command"], limit)), limit + 6
            )
            code = 200
            data = {
                "code": result.return_code,
                "stdout": result.stdout or "",
                "stderr": result.stderr or "",
            }
        except (
            KeyError,
            TypeError,
            ValueError,
            OSError,
            TimeoutError,
            asyncio.IncompleteReadError,
        ):
            code = 502
        finally:
            self.pending.discard(task)
            payload = json.dumps(data, ensure_ascii=False).encode()
            headers = f"HTTP/1.1 {code} Tool\r\nContent-Type: application/json\r\nContent-Length: {len(payload)}\r\nConnection: close\r\n\r\n"
            writer.write(headers.encode() + payload)
            writer.close()
            await writer.wait_closed()


def usage(event):
    d = event["data"]
    u = d["usage"]
    t = d["timings"]
    return {
        "prompt_tokens": u["prompt_tokens"],
        "completion_tokens": u["completion_tokens"],
        "cached_tokens": u["prompt_tokens_details"]["cached_tokens"],
        "reasoning_tokens": u["completion_tokens_details"]["reasoning_tokens"],
        "finish": d["finish_reason"],
        "effort": d["effort"],
        "max_tokens": d["max_tokens"],
        "thinking_token_budget": d["thinking_token_budget"],
        "prompt_ms": t["prompt_ms"],
        "predicted_ms": t["predicted_ms"],
        "sec": (t["prompt_ms"] + t["predicted_ms"]) / 1000,
        "context_limit": 262144,
    }


class SoryuAgent(BaseAgent):
    @staticmethod
    def name():
        return "soryu"

    def version(self):
        return hashlib.sha256(BINARY.read_bytes()).hexdigest()[:16]

    async def setup(self, environment):
        result = await environment.exec("pwd")
        if result.return_code or not result.stdout.strip():
            raise RuntimeError("コンテナの作業場所を取得できません")
        self.cwd = result.stdout.strip()

    async def run(self, instruction, environment, context):
        self.logs_dir.mkdir(parents=True, exist_ok=True)
        bridge = Bridge(environment)
        calls = []
        status = "error"
        server = await asyncio.start_server(bridge.handle, "127.0.0.1", 0)
        async with server:
            port = server.sockets[0].getsockname()[1]
            if port in (5800, 8080):
                raise RuntimeError("本番ポートは使用できません")
            with (
                tempfile.TemporaryDirectory() as work,
                (self.logs_dir / "soryu.err").open("wb") as err,
            ):
                proc = await asyncio.create_subprocess_exec(
                    str(BINARY),
                    "harbor",
                    cwd=work,
                    stdin=asyncio.subprocess.PIPE,
                    stdout=asyncio.subprocess.PIPE,
                    stderr=err,
                    limit=4 * 1024 * 1024,
                    env={
                        "SORYU_SPLASH_SOCKET": os.environ["SORYU_SPLASH_SOCKET"],
                        "TMPDIR": work,
                    },
                )
                try:
                    proc.stdin.write(
                        json.dumps(
                            {
                                "port": port,
                                "token": bridge.token,
                                "cwd": self.cwd,
                                "instruction": instruction,
                            }
                        ).encode()
                    )
                    await proc.stdin.drain()
                    proc.stdin.close()
                    with (
                        (self.logs_dir / "requests.jsonl").open("a") as requests,
                        (self.logs_dir / "events.jsonl").open("a") as events,
                    ):
                        async for line in proc.stdout:
                            event = json.loads(line)
                            if event["kind"] == "usage":
                                row = usage(event)
                                calls.append(row)
                                print(json.dumps(row), file=requests, flush=True)
                            elif event["kind"] == "outcome":
                                status = event["data"]["status"]
                            else:
                                print(json.dumps(event), file=events, flush=True)
                    code = await proc.wait()
                    if (code, status) not in (
                        (0, "complete"),
                        (2, "partial"),
                        (2, "blocked"),
                    ):
                        status = "error"
                        raise RuntimeError(f"soryu exit {code}")
                finally:
                    server.close()
                    if proc.returncode is None:
                        proc.kill()
                        await proc.wait()
                    pending = list(bridge.pending)
                    for task in pending:
                        task.cancel()
                    await asyncio.gather(*pending, return_exceptions=True)
                    context.n_input_tokens = sum(r["prompt_tokens"] for r in calls)
                    context.n_output_tokens = sum(r["completion_tokens"] for r in calls)
                    context.metadata = {
                        "requests": len(calls),
                        "stopped": status,
                        "soryu_exit": proc.returncode,
                        "length_cuts": sum(r["finish"] == "length" for r in calls),
                        "efforts": sorted({r["effort"] for r in calls}),
                    }
