"""Harbor の試行ごとに専用のコンテナ実行先を Rust 版 soryu に渡す。"""

import asyncio
import hashlib
import json
import logging
import os
import re
import secrets
import shlex
import tempfile
import time
import uuid
from collections import defaultdict
from pathlib import Path

import candidate_archive
from evaluation_plan import PLAN_SHA256
from harbor.agents.base import BaseAgent

ROOT = Path(__file__).resolve().parents[2]
BINARY = ROOT / "target/release/soryu"

PREFLIGHT = Path(__file__).with_name("preflight.sh").read_text()


def wrap(command, limit):
    return f"""f=$(mktemp /tmp/soryu-out.XXXXXXXX) || exit 1
err=$(mktemp /tmp/soryu-err.XXXXXXXX) || exit 1
timeout -k 3 {limit} bash -c {shlex.quote(command)} </dev/null >"$f" 2>"$err"
code=$?
head -c 67108864 "$f"
head -c 67108864 "$err" >&2
rm -f "$err"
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
        self.store = f"/tmp/.soryu-ws/{uuid.uuid4()}"
        self.used = False
        self.publishing = set()
        self.blocked = False
        self.gates = defaultdict(asyncio.Lock)
        self.baseline = None
        self.changes = {}

    async def preflight(self):
        # Why: Exercise the checker's mounts without making a second copy of public inputs.
        clone = str(uuid.uuid4())
        folder = f"{self.store}/iso-{clone}"
        check = self.command(
            {"isolated": clone, "command": "set -- checker\n" + PREFLIGHT}
        )
        self.used = True
        command = f"""[[ ! -L /tmp/.soryu-ws ]] || exit 1
umask 077
{PREFLIGHT}
mkdir -p {folder}/work {folder}/root/tmp && {check}
"""
        try:
            result = await asyncio.wait_for(
                self.environment.exec(wrap(command, 15)), 21
            )
        except (TimeoutError, OSError):
            return "Environment probe unavailable"
        main, mounted, checker = (result.stdout or "").partition("soryu-mounted:")
        if result.return_code or not mounted:
            checker = "unavailable"
        elif checker.strip() == main.partition("Main:")[2].strip():
            checker = "same runtimes as main"
        return f"{main[:1500]}Checker (empty workspace): {checker[:1000]}"

    def command(self, body):
        clone = body.get("isolated")
        if "probe_command" in body:
            if not clone or body.get("transaction") or "command" in body:
                raise ValueError("probe requires a disposable workspace")
            command = body["probe_command"]
        else:
            command = body["command"]
        if clone:
            clone = f"{self.store}/iso-{uuid.UUID(clone)}"
        if body.get("transaction"):
            self.used = True
            prefix = f"""set -e
umask 077
[[ "$PWD" != / && "$PWD" != /tmp && ! -L /tmp/.soryu-ws ]]
store={self.store}
mkdir -p "$store"
results=/results
"""
            if clone:
                prefix += f"cd {clone}/work\nresults={clone}/root/results\n"
            # Why: Dropping capabilities removes root's search access to public 0444 directories.
            if not clone and command.startswith(
                ("operation=spawn\n", "operation=probe\n")
            ):
                command += """
if [[ "$PWD" == /app && -d "$dest/work/data" && ! -L "$dest/work/data" &&
      $(stat -c %u:%a "$dest/work/data") == 0:444 ]]; then
    mkdir "$dest/.data-x"
    chmod u+x "$dest/work/data"
fi
"""
            elif clone and command.startswith("operation=checkpoint\n"):
                command += """
if [[ -d ../.data-x && -d "$src/work/data" && ! -L "$src/work/data" &&
      $(stat -c %u:%a "$src/work/data") == 0:544 ]]; then
    chmod 0444 "$src/work/data"
fi
"""
            return prefix + command
        if not clone:
            return command
        # Why: Mounting the container root would expose graders and other clones via /proc.
        setup = f"""set -e
root={clone}/root
# Why: uv virtual environments link to a Python runtime outside /opt.
for path in /bin /sbin /lib /lib64 /etc /usr /opt /root/.local/share/uv/python; do
    if [[ -L "$path" ]]; then
        [[ -L "$root$path" ]] || cp -P "$path" "$root/"
    elif [[ -d "$path" ]]; then
        [[ ! -L "$root$path" ]]
        mkdir -p "$root$path"
        mount --rbind "$path" "$root$path"
        mount -o remount,bind,ro "$root$path"
    fi
done
[[ ! -L "$root/dev" && ! -L "$root$PWD" ]]
mkdir -p "$root/dev/shm" "$root$PWD"
for path in /dev/null /dev/zero /dev/random /dev/urandom; do
    [[ ! -L "$root$path" ]]
    touch "$root$path"
    mount --bind "$path" "$root$path"
done
# Why: Rosetta needs the real /proc/self for each executable.
if grep -q /run/rosetta/ /proc/self/maps; then
    [[ ! -L "$root/proc" ]]
    mkdir -p "$root/proc"
    mount --rbind /proc "$root/proc"
    while read -r key pid rest; do
        if [[ "$key" == NSpid: ]]; then current=$pid; break; fi
    done < /proc/self/status
    for path in /proc/[0-9]*; do
        [[ "$path" == "/proc/$current" ]] && continue
        # Why: Older setpriv reads /proc/1/status for its PID inside the namespace.
        if [[ "$path" == /proc/1 ]]; then
            mount --bind "/proc/$current" "$root$path"
        else
            mount --bind "$root/tmp" "$root$path" || [[ ! -d "$path" ]]
        fi
    done
fi
mount --bind {clone}/work "$root$PWD"
exec chroot "$root" setpriv --bounding-set=-all --no-new-privs \
    bash -c 'cd "$1" && exec bash -c "$2"' bash "$PWD" "$1"
"""
        command = "printf soryu-mounted:\n" + command
        return (
            'env -i PATH="$PATH" FREECAD_LIB="${FREECAD_LIB:-}" HOME=/tmp LANG=C.UTF-8 '
            f"unshare -Umnprf --kill-child bash -c {shlex.quote(setup)} bash {shlex.quote(command)}"
        )

    async def publish(self, command, operation):
        async def execute(script):
            return await self.environment.exec("bash -c " + shlex.quote(script))

        if operation != "operation=commit":
            return await execute(command)
        try:
            result = await execute(command)
        except (RuntimeError, OSError, TimeoutError):
            result = None
        if result is not None and result.return_code == 0:
            return result
        # Why: The shell itself can be killed before it rolls back the last exchange.
        recovered = await execute(
            command.replace("operation=commit\n", "operation=recover\n", 1)
        )
        if result is not None and recovered.return_code == 3:
            return result
        return recovered

    async def handle(self, reader, writer):
        task = asyncio.current_task()
        self.pending.add(task)
        code = 403
        failure = "request"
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
            command = self.command(body)
            transaction = body.get("transaction")
            operation = body["command"].split("\n", 1)[0] if transaction else ""
            publishing = operation in (
                "operation=commit",
                "operation=recover",
                "operation=preserve",
            )
            if publishing:
                self.publishing.add(task)
            # Why: A cancelled request can leave a shell writing to the clone being checkpointed.
            gate = self.gates[body.get("isolated")]
            failure = "execution"
            async with gate:
                if publishing:
                    result = await self.publish(command, operation)
                else:
                    result = await asyncio.wait_for(
                        self.environment.exec(wrap(command, limit)), limit + 6
                    )
                if operation == "operation=preserve" and result.return_code == 0:
                    self.blocked = True
                if (
                    self.baseline is not None
                    and operation == "operation=checkpoint"
                    and result.return_code == 0
                ):
                    # Why: candidate_end may arrive only after another candidate has been restored.
                    key = body["command"].partition("\nkey=")[2].partition("\n")[0]
                    try:
                        current = await asyncio.wait_for(
                            candidate_archive.packages(self.environment), 5
                        )
                    except (ValueError, TypeError, OSError, RuntimeError, TimeoutError):
                        self.changes[key] = None
                    else:
                        self.changes[key] = candidate_archive.dependency_diff(
                            self.baseline, current
                        )
            stdout = result.stdout or ""
            if body.get("isolated") and not transaction:
                if not stdout.startswith("soryu-mounted:"):
                    failure = "isolation"
                    for tool in ("unshare", "mount", "chroot", "setpriv"):
                        if (result.stderr or "").startswith(tool + ":"):
                            failure = tool
                            break
                    data = {"exit": result.return_code}
                    raise ValueError("workspace isolation failed")
                stdout = stdout.removeprefix("soryu-mounted:")
            code = 200
            data = {
                "code": result.return_code,
                "stdout": stdout,
                "stderr": result.stderr or "",
            }
        except (
            KeyError,
            TypeError,
            ValueError,
            OSError,
            TimeoutError,
            RuntimeError,
            asyncio.IncompleteReadError,
        ) as error:
            code = 502
            data["failure"] = "timeout" if isinstance(error, TimeoutError) else failure
            logging.getLogger(__name__).warning(
                "Harbor HTTP 502 stage=%s exit=%s", data["failure"], data.get("exit")
            )
        finally:
            self.publishing.discard(task)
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
        "candidate_id": d.get("candidate_id"),
        "prompt_tokens": u["prompt_tokens"],
        "completion_tokens": u["completion_tokens"],
        "cached_tokens": u["prompt_tokens_details"]["cached_tokens"],
        "reasoning_tokens": u["completion_tokens_details"]["reasoning_tokens"],
        "finish": d["finish_reason"],
        "effort": d["effort"],
        "temperature": d.get("temperature"),
        "top_p": d.get("top_p"),
        "top_k": d.get("top_k"),
        "max_tokens": d["max_tokens"],
        "thinking_token_budget": d["thinking_token_budget"],
        "prompt_ms": t["prompt_ms"],
        "predicted_ms": t["predicted_ms"],
        "sec": (t["prompt_ms"] + t["predicted_ms"]) / 1000,
        "context_limit": 262144,
    }


class SoryuAgent(BaseAgent):
    def __init__(self, *args, experiment=None, **kwargs):
        super().__init__(*args, **kwargs)
        self.experiment = experiment or {}
        if experiment is None and "SORYU_EFFORT" in os.environ:
            self.experiment["effort"] = os.environ["SORYU_EFFORT"]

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
        capture = self.experiment.get("capture_candidates", False)
        attempts = []
        if capture:
            if self.cwd != "/app":
                raise ValueError("候補保存には /app を作業場所とする課題が必要です")
            paths = candidate_archive.artifact_paths(environment)
            candidate_archive.validate(paths)
            image = environment.task_env_config.docker_image
            if not re.fullmatch(r"[\w./:-]+(?:@sha256:[a-f0-9]{64})?", image or ""):
                raise ValueError("実行イメージの識別子が不正です")
            bridge.baseline = await candidate_archive.packages(environment)
            metadata = {
                "trial_id": str(self.context_id or uuid.uuid4()),
                "evaluation_sha256": PLAN_SHA256,
                "binary_sha256": hashlib.sha256(BINARY.read_bytes()).hexdigest(),
                "image": image,
                "dependencies": candidate_archive.dependency_hash(bridge.baseline),
                "task_sha256": hashlib.sha256(
                    (environment.environment_dir.parent / "task.toml").read_bytes()
                ).hexdigest(),
                "instruction_sha256": hashlib.sha256(instruction.encode()).hexdigest(),
                "settings": candidate_archive.capture_settings(self.experiment),
                "started_at": time.time(),
            }
            (self.logs_dir / "capture.json").write_text(json.dumps(metadata))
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
                    stderr=asyncio.subprocess.DEVNULL if capture else err,
                    limit=4 * 1024 * 1024,
                    env={
                        "SORYU_SPLASH_SOCKET": os.environ["SORYU_SPLASH_SOCKET"],
                        "TMPDIR": work,
                    },
                )
                try:
                    capabilities = await bridge.preflight()
                    proc.stdin.write(
                        json.dumps(
                            {
                                **self.experiment,
                                "port": port,
                                "token": bridge.token,
                                "cwd": self.cwd,
                                "instruction": instruction,
                                "capabilities": capabilities,
                            }
                        ).encode()
                    )
                    await proc.stdin.drain()
                    proc.stdin.close()
                    with (
                        (self.logs_dir / "requests.jsonl").open("a") as requests,
                        (self.logs_dir / "events.jsonl").open("a") as events,
                        (self.logs_dir / "checks.jsonl").open("a") as checks,
                    ):
                        async for line in proc.stdout:
                            event = json.loads(line)
                            if capture:
                                event["recorded_at"] = time.time()
                                if event["kind"] in ("solver", "check_evidence"):
                                    event["data"] = (
                                        candidate_archive.public_solver_data(
                                            event["data"]
                                        )
                                    )
                                elif event["kind"] not in ("usage", "outcome"):
                                    continue
                            if event["kind"] == "usage":
                                row = usage(event)
                                calls.append(row)
                                print(json.dumps(row), file=requests, flush=True)
                            elif event["kind"] == "check_evidence":
                                print(
                                    json.dumps(event["data"]), file=checks, flush=True
                                )
                            elif event["kind"] == "outcome":
                                status = event["data"]["status"]
                            else:
                                if (
                                    capture
                                    and event["kind"] == "solver"
                                    and event["data"]["phase"]
                                    in ("candidate_start", "gate", "candidate_end")
                                ):
                                    attempts.append(event)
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
                    await asyncio.gather(*bridge.publishing, return_exceptions=True)
                    pending = list(bridge.pending)
                    for task in pending:
                        task.cancel()
                    await asyncio.gather(*pending, return_exceptions=True)
                    if capture:
                        metadata["generation_finished_at"] = time.time()
                        await candidate_archive.collect(
                            bridge,
                            paths,
                            self.logs_dir / "candidates",
                            attempts,
                            metadata,
                        )
                        metadata["archive_finished_at"] = time.time()
                        (self.logs_dir / "capture.json").write_text(
                            json.dumps(metadata)
                        )
                    if bridge.blocked:
                        await environment.download_file(
                            f"{bridge.store}/blocked.tar", self.logs_dir / "blocked.tar"
                        )
                    if bridge.used:
                        await environment.exec(
                            f"test ! -f {bridge.store}/.cas-*/pending && test ! -f {bridge.store}/.cas-*/scratch && rm -rf -- {bridge.store}"
                        )
                    context.n_input_tokens = sum(r["prompt_tokens"] for r in calls)
                    context.n_output_tokens = sum(r["completion_tokens"] for r in calls)
                    context.metadata = {
                        "requests": len(calls),
                        "stopped": status,
                        "soryu_exit": proc.returncode,
                        "length_cuts": sum(r["finish"] == "length" for r in calls),
                        "efforts": sorted({r["effort"] for r in calls}),
                    }
