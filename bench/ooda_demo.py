"""CPU-only demo. The daemon, sessions, tools and publication run normally."""

import http.server
import json
import os
import socketserver
import subprocess
import tempfile
import threading
import time
import uuid
from contextlib import contextmanager
from pathlib import Path

STALL_TURNS = 8
GENERATED = r"""{"outputs":["api.py"],"checks":[{
  "id":"extra","tier":"GeneralizationProbe","kind":"property","artifact":"api.py",
  "line":1,"reference":"expected = sum([3, 4])",
  "python":"from api import score\ncompare([3,4], 'score', expected, score(), unit='1')"
}]}"""


def replies(resume):
    if resume:
        yield [("read", {"path": "brief.md"})]
        yield "Ready."
    for i in range(STALL_TURNS):
        yield [("ls", {"path": f"input{i}"})]
    yield '[{"family_id":"second","directive":"Implement and verify score."}]'
    command = "python3 -B -c 'from api import score; assert score() == 7'"
    yield [
        ("write", {"path": "api.py", "content": "def score(): return 7\n"}),
        ("bash", {"command": command, "verify": True}),
    ]
    yield "done"


def events(step):
    if isinstance(step, str):
        delta = {"content": step}
        reason = "stop"
    else:
        calls = []
        for index, (name, args) in enumerate(step):
            function = {"name": name, "arguments": json.dumps(args)}
            calls.append(
                {
                    "index": index,
                    "id": f"op-{index}",
                    "type": "function",
                    "function": function,
                }
            )
        delta = {"tool_calls": calls}
        reason = "tool_calls"
    chunks = [
        {"choices": [{"delta": delta}]},
        {
            "choices": [{"delta": {}, "finish_reason": reason}],
            "timings": {"prompt_ms": 1, "predicted_ms": 5},
        },
        {"choices": [], "usage": {"prompt_tokens": 600, "completion_tokens": 10}},
    ]
    return (
        "".join(f"data: {json.dumps(c)}\n\n" for c in chunks) + "data: [DONE]\n\n"
    ).encode()


class Replies(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.path.endswith("/count_tokens"):
            body, mime = b'{"input_tokens":600}', "application/json"
        else:
            time.sleep(self.server.delay)
            last = request["messages"][-1]["content"]
            step = (
                GENERATED
                if last.startswith("TEST DESIGNER")
                else next(self.server.steps)
            )
            body, mime = events(step), "text/event-stream"
        self.send_response(200)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


@contextmanager
def fixture(exe, files, *, delay=0, resume=False):
    with tempfile.TemporaryDirectory(prefix="s47-", dir="/tmp") as d:
        site = Path(d).resolve()
        work, sock = site / "repo", site / "api"
        for folder in (work, site / "home", site / "temp"):
            folder.mkdir()
        for i in range(STALL_TURNS):
            (work / f"input{i}").mkdir()
        for name, source in files.items():
            if source is not None:
                (work / name).write_text(source)
        env = {
            "HOME": str(site / "home"),
            "TMPDIR": str(site / "temp"),
            "PATH": os.defpath,
            "SORYU_HOME": str(site / "state"),
            "SORYU_SOCKET": str(sock),
            "SORYU_TOKEN": "fixture-" * 5,
            "SORYU_SPLASH_SOCKET": str(site / "splash"),
            "SORYU_SEARCH_ON_STALL": "1",
        }
        with socketserver.UnixStreamServer(str(site / "splash"), Replies) as srv:
            srv.delay = delay
            srv.steps = replies(resume)
            worker = threading.Thread(
                target=srv.serve_forever, args=(0.02,), daemon=True
            )
            worker.start()
            cmd = [exe, "serve", "--root", work]
            daemon = subprocess.Popen(
                cmd,
                env=env,
                cwd=work,
                stdin=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            try:
                limit = time.monotonic() + 10
                while not sock.is_socket():
                    if daemon.poll() is not None or time.monotonic() >= limit:
                        raise RuntimeError("soryu serve を起動できません")
                    time.sleep(0.01)
                yield work, env
            finally:
                daemon.terminate()
                try:
                    daemon.wait(5)
                except subprocess.TimeoutExpired:
                    daemon.kill()
                    daemon.wait()
                srv.shutdown()
                worker.join()


def turns(exe, work, env):
    session = str(uuid.uuid4())
    requests = [
        ("--session-id", "Read brief.md. Only confirm that it is available."),
        ("--resume", "Implement api.py. Its score() returns 3 + 4. Use brief.md."),
    ]
    for option, prompt in requests:
        with subprocess.Popen(
            [exe, "--mode", "ooda", option, session, "-p", prompt],
            cwd=work,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        ) as process:
            try:
                yield from process.stdout
                if process.wait(timeout=10) != 0:
                    raise RuntimeError("デモの依頼を完了できませんでした")
            finally:
                if process.poll() is None:
                    process.terminate()
    if (work / "api.py").read_text() != "def score(): return 7\n":
        raise RuntimeError("デモの成果物を確認できませんでした")


@contextmanager
def demonstration(exe, delay=0.45):
    exe = Path(exe).resolve(strict=True)
    with fixture(
        exe,
        {"brief.md": "Add the two numbers supplied by the user."},
        delay=delay,
        resume=True,
    ) as (work, env):
        yield turns(exe, work, env)
