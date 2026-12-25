"""Harbor agent that runs pi-local-coding's boxed pi against the production muse-glimmer endpoint.

pi stays on the host inside pi-local-coding's sandbox and relay. Its four tools run only inside the
task container, through one extra relay route (/tool).
"""

import asyncio
import contextlib
import hashlib
import json
import os
import shlex
import signal
import subprocess
import sys
import tempfile
import time
import types
from pathlib import Path

from harbor.agents.base import BaseAgent

HERE = Path(__file__).resolve().parent
PI_LOCAL = Path(
    os.environ.get("PI_LOCAL_CODING_DIR") or Path.home() / "repos/pi-local-coding"
)
sys.path.insert(0, str(PI_LOCAL))
import engines

# Why: _drive replaces engines._Relay per trial; subclassing that name would chain to the last trial.
CHAT_RELAY = engines._Relay
PORT = int(os.environ.get("TBENCH_HUB_PORT") or 8080)
# Why: upstream request timeout of the relay. Harbor's own agent timeout (8 h) is the real limit.
SESSION_SEC = 8 * 3600
KEEP_LINES, KEEP_BYTES = 1900, 48_000


def wrap(command, timeout=None):
    """Shell for one bash tool call. Output goes to a file, so a background child holding stdout
    cannot block the call; long output keeps its tail and names the full file in the container."""
    limit = f"timeout -k 5 {float(timeout)} " if timeout else ""
    return f"""f=$(mktemp /tmp/pi-bash-XXXXXX)
{limit}bash -c {shlex.quote(command)} >"$f" 2>&1 </dev/null; rc=$?
if [ "$(wc -l <"$f")" -gt {KEEP_LINES} ] || [ "$(wc -c <"$f")" -gt {KEEP_BYTES} ]; then
tail -n {KEEP_LINES} "$f" | tail -c {KEEP_BYTES}
printf '\n[Output truncated to its tail. Full output: %s]\n' "$f"
else cat "$f"; rm -f "$f"; fi
exit $rc"""


class Bridge:
    """Shared by the relay thread (tool calls), the session thread and harbor's event loop."""

    def __init__(self, loop, environment, log):
        self.loop, self.environment, self.log = loop, environment, log
        self.stopped = False
        self.proc = self.future = self.last = None
        self.calls = []

    def exec(self, request):
        if self.stopped:
            raise OSError("stopped")
        command = request["command"]
        if request.get("bash"):
            command = wrap(command, request.get("timeout"))
        self.future = asyncio.run_coroutine_threadsafe(
            self.environment.exec(command), self.loop
        )
        if self.stopped:
            self.future.cancel()
        result = self.future.result()
        return {
            "code": result.return_code,
            "stdout": result.stdout or "",
            "stderr": result.stderr or "",
        }

    def stop(self):
        self.stopped = True
        if self.proc and self.proc.poll() is None:
            with contextlib.suppress(ProcessLookupError):
                os.killpg(self.proc.pid, signal.SIGKILL)
        if self.future:
            self.future.cancel()

    def record(self, row):
        self.calls.append(row)
        with open(self.log / "requests.jsonl", "a") as f:
            f.write(json.dumps(row) + "\n")


def relay_class(bridge):
    class Relay(CHAT_RELAY):
        def do_POST(self):
            if self.path != "/tool":
                return super().do_POST()
            if self.headers.get("Authorization") != "Bearer " + self.server.token:
                return self.send_error(403)
            try:
                size = int(self.headers["Content-Length"])
                body = json.dumps(bridge.exec(json.loads(self.rfile.read(size))))
                code = 200
            except Exception as e:  # noqa: BLE001 - reported to pi as a failed tool call
                body, code = json.dumps({"error": f"{type(e).__name__}: {e}"}), 500
            with contextlib.suppress(OSError):
                self.send_response(code)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body.encode())))
                self.end_headers()
                self.wfile.write(body.encode())

        def send_error(self, code, message=None, explain=None):
            # Why: the relay says only "400"; the refused answer is the reason a trial ended.
            with open(bridge.log / "refused.jsonl", "a") as f:
                f.write(json.dumps({"code": code, "answer": bridge.last}) + "\n")
            super().send_error(code, message, explain)

        def _complete(self, payload):
            if bridge.stopped:
                raise OSError("stopped")
            row = {"at": time.time(), "effort": payload.get("reasoning_effort")}
            before = dict(self.server.usage)
            try:
                choice = super()._complete(payload)
                row["finish"] = choice.get("finish_reason")
                bridge.last = choice
                return choice
            except Exception as e:
                row["error"] = f"{type(e).__name__}: {e}"[:500]
                raise
            finally:
                row["sec"] = round(time.time() - row["at"], 2)
                for k in ("prompt_tokens", "completion_tokens"):
                    row[k] = self.server.usage.get(k, 0) - before.get(k, 0)
                bridge.record(row)

    return Relay


def headless(extension):
    """engines.subprocess with a Popen that gives pi the container tools instead of its own."""

    def popen(command, **kw):
        if "--tools" in command:
            # Why: naming the tools turns pi's own ones back on, and those act on the host.
            i = command.index("--tools")
            command = [
                *command[:i],
                *command[i + 2 :],
                "--no-builtin-tools",
                "--extension",
                str(extension),
                "--mode",
                "json",
            ]
        return subprocess.Popen(command, **kw)

    return types.SimpleNamespace(
        **{k: getattr(subprocess, k) for k in dir(subprocess) if k != "Popen"},
        Popen=popen,
    )


def source_version():
    head = subprocess.run(
        ["git", "-C", str(PI_LOCAL), "rev-parse", "--short", "HEAD"],
        check=False,
        capture_output=True,
        text=True,
    ).stdout.strip()
    digest = hashlib.sha256((PI_LOCAL / "engines.py").read_bytes()).hexdigest()[:12]
    return f"{head}+engines.{digest}"


class PiLocalAgent(BaseAgent):
    @staticmethod
    def name():
        return "pi-local-coding"

    def version(self):
        return source_version()

    async def setup(self, environment):
        result = await environment.exec("pwd")
        if result.return_code:
            raise RuntimeError("no shell in the task container")
        self._cwd = (result.stdout or "").strip() or "/"

    async def run(self, instruction, environment, context):
        loop = asyncio.get_running_loop()
        bridge = Bridge(loop, environment, self.logs_dir)
        session = loop.run_in_executor(None, self._drive, instruction, bridge)
        try:
            outcome = await asyncio.shield(session)
        except asyncio.CancelledError:
            # Why: an orphan pi would keep using the endpoint during the next task.
            bridge.stop()
            await asyncio.wait([session])
            outcome = {"stopped": "harbor timeout or cancel"}
            raise
        finally:
            bridge.stop()
            context.n_input_tokens = sum(c["prompt_tokens"] for c in bridge.calls)
            context.n_output_tokens = sum(c["completion_tokens"] for c in bridge.calls)
            context.metadata = {
                "requests": len(bridge.calls),
                "request_errors": sum("error" in c for c in bridge.calls),
                "length_cuts": sum(c.get("finish") == "length" for c in bridge.calls),
                "efforts": sorted({str(c["effort"]) for c in bridge.calls}),
                **(outcome if "outcome" in locals() else {"stopped": "error"}),
            }

    def _drive(self, instruction, bridge):
        with tempfile.TemporaryDirectory(dir="/private/tmp") as work:
            work = Path(work).resolve()
            extension = work / "remote_tools.ts"
            extension.write_text(
                (HERE / "remote_tools.ts")
                .read_text()
                .replace('"__REMOTE_CWD__"', json.dumps(self._cwd))
            )
            # Why: trials run one at a time in this process, so these module hooks have one user.
            engines._Relay = relay_class(bridge)
            engines.subprocess = headless(extension)
            last = {}
            with engines._session(
                "pi", PORT, SESSION_SEC, engines.MUSE, False, work
            ) as (proc, server, _):
                bridge.proc = proc
                # Why: tools, resumed answers and 5xx retries belong to pi-local-coding's chat relay.
                # pi sends nothing before its prompt arrives, so setting this now is in time.
                server.interactive = True
                if bridge.stopped:
                    bridge.stop()
                with contextlib.suppress(BrokenPipeError):
                    proc.stdin.write(instruction.encode())
                    proc.stdin.close()
                with open(self.logs_dir / "pi.jsonl", "wb") as f:
                    for line in proc.stdout:
                        if line.startswith(
                            (
                                b'{"type":"message_update"',
                                b'{"type":"tool_execution_update"',
                            )
                        ):
                            continue
                        f.write(line)
                        f.flush()
                        with contextlib.suppress(ValueError):
                            event = json.loads(line)
                            if event.get("type") == "message_end":
                                message = event["message"]
                                if message.get("role") == "assistant":
                                    last = message
                code = proc.wait()
            return {
                "pi_exit": code,
                "pi_stop": last.get("stopReason"),
                "pi_error": last.get("errorMessage"),
            }
