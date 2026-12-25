import contextlib
import http.client
import io
import itertools
import json
import os
import socket
import subprocess
import sys
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from unittest import mock
from unittest.mock import patch

from engines import (
    _BOX_PORT,
    CONTEXT,
    CONTINUE,
    MODEL,
    MODELS,
    _bwrap,
    _exposable,
    _git_dirs,
    _record,
    _Relay,
    _skill_dirs,
    ask,
    box_error,
    chat,
)
from supervisor import main, run

# Why: tests must not add rows to the user's own request log.
os.environ["SORYU_REQUEST_LOG"] = os.devnull


class Fake(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append((self.path, body))
        self.server.auth.append(self.headers.get("Authorization"))
        if error := getattr(self.server, "error", None):
            self.server.error = None
            self.send_response(getattr(self.server, "error_status", 400))
            self.end_headers()
            self.wfile.write(json.dumps({"error": {"message": error}}).encode())
            return
        self.send_response(200)
        self.end_headers()
        self.wfile.write(
            json.dumps(
                {
                    "choices": [
                        {
                            "finish_reason": reasons.pop(0)
                            if (reasons := getattr(self.server, "reasons", None))
                            else self.server.reason,
                            "message": {
                                "content": getattr(self.server, "content", "answer"),
                                "reasoning_content": "hidden",
                            }
                            | (
                                {"content": None, "tool_calls": [calls.pop(0)]}
                                if (calls := getattr(self.server, "calls", None))
                                else {}
                            ),
                        }
                    ],
                    "usage": {
                        "prompt_tokens": getattr(self.server, "prompt_tokens", 45),
                        "completion_tokens": 3,
                        "ignored": 0,
                    }
                    | getattr(self.server, "details", {}),
                    "timings": {"prompt_ms": 12.5, "predicted_ms": 34.5},
                }
            ).encode()
        )


class TestEngines(unittest.TestCase):
    def test_relay_effort(self):
        # Why: only pi's thinking levels reach the hub; anything else is refused before upstream.
        with (
            HTTPServer(("127.0.0.1", 0), Fake) as up,
            HTTPServer(("127.0.0.1", 0), _Relay) as relay,
        ):
            up.reason, up.auth = "stop", []
            relay.upstream_url = ("http", "127.0.0.1", up.server_port, "")
            relay.key, relay.timeout, relay.model, relay.token = "", 8, MODEL, "t"
            relay.interactive, relay.closing, relay.upstream = True, False, None
            relay.used = relay.success = False
            relay.record = _record
            for srv in (up, relay):
                threading.Thread(
                    target=srv.serve_forever, args=(0.01,), daemon=True
                ).start()
            valid = ("none", "minimal", "low", "medium", "high", "max", None)
            for model, effort in itertools.product(
                (MODELS[0], "muse-glimmer"), (*valid, "xhigh", "off", "", 1, ["low"])
            ):
                with self.subTest(model=model, effort=effort):
                    up.requests = []
                    body = {"model": model, "messages": [], "stream": True}
                    if effort is not None:
                        body["reasoning_effort"] = effort
                    conn = http.client.HTTPConnection(
                        "127.0.0.1", relay.server_port, timeout=8
                    )
                    conn.request(
                        "POST",
                        "/v1/chat/completions",
                        json.dumps(body),
                        {"Authorization": "Bearer t"},
                    )
                    status = conn.getresponse().status
                    conn.close()
                    allowed = (
                        valid
                        if model == MODELS[0]
                        else ("low", "medium", "high", "xhigh", None)
                    )
                    if effort in allowed:
                        self.assertEqual(status, 200)
                        sent = up.requests[0][1]
                        limits = {"max_tokens": 6000}
                        if model == "muse-glimmer":
                            effort = effort or "xhigh"
                            limits = {
                                "max_tokens": 32768,
                                "thinking_token_budget": 24576,
                            }
                        self.assertEqual(sent.get("reasoning_effort"), effort)
                        self.assertEqual(
                            {k: sent[k] for k in set(sent) - {"reasoning_effort"}},
                            {"model": model, "messages": [], "stream": False} | limits,
                        )
                    else:
                        self.assertEqual((status, up.requests), (403, []))
            up.shutdown()
            relay.shutdown()

    def test_relay_tools(self):
        # Why: chat pi's read/bash/edit calls must reach upstream as tools and come back as calls.
        with (
            HTTPServer(("127.0.0.1", 0), Fake) as up,
            HTTPServer(("127.0.0.1", 0), _Relay) as relay,
        ):
            up.reason, up.auth = "tool_calls", []
            relay.upstream_url = ("http", "127.0.0.1", up.server_port, "")
            relay.key, relay.timeout, relay.model, relay.token = "", 8, MODEL, "t"
            relay.closing, relay.upstream = False, None
            relay.used = relay.success = False
            relay.record = _record
            for srv in (up, relay):
                threading.Thread(
                    target=srv.serve_forever, args=(0.01,), daemon=True
                ).start()
            tools = [{"type": "function", "function": {"name": "bash"}}]
            call = {"id": "c1", "function": {"name": "bash", "arguments": "{}"}}
            for interactive, name, status in (
                (True, "bash", 200),
                (True, "rm", 400),
                (False, "bash", 400),
            ):
                with self.subTest(interactive=interactive, name=name):
                    relay.interactive, relay.used, up.requests = interactive, False, []
                    up.calls = [call | {"function": {"name": name, "arguments": "{}"}}]
                    conn = http.client.HTTPConnection(
                        "127.0.0.1", relay.server_port, timeout=8
                    )
                    body = {"model": MODEL, "messages": [], "stream": True}
                    conn.request(
                        "POST",
                        "/v1/chat/completions",
                        json.dumps(body | {"tools": tools}),
                        {"Authorization": "Bearer t"},
                    )
                    response = conn.getresponse()
                    seen = response.read().decode()
                    conn.close()
                    self.assertEqual(response.status, status)
                    self.assertEqual("tools" in up.requests[0][1], interactive)
                    if status == 200:
                        self.assertIn('"tool_calls": [{"index": 0, "id": "c1"', seen)
                        self.assertIn('"finish_reason": "tool_calls"', seen)
                        self.assertNotIn("hidden", seen)
            # Why: pi compacts on an overflow only if it sees upstream's reason.
            relay.interactive = True
            up.error = overflow = (
                "prompt exceeds the context window: 1100022 tokens > 1048575"
            )
            conn = http.client.HTTPConnection("127.0.0.1", relay.server_port, timeout=8)
            conn.request(
                "POST",
                "/v1/chat/completions",
                json.dumps({"model": MODEL, "messages": [], "stream": True}),
                {"Authorization": "Bearer t"},
            )
            response = conn.getresponse()
            self.assertEqual(
                (response.status, json.loads(response.read())["error"]["message"]),
                (400, overflow),
            )
            conn.close()
            # Why: pi retries a 5xx but not a 400, so an upstream crash keeps its status.
            # A task relay is single-use, so it keeps answering 400.
            for interactive, status in ((True, 500), (False, 400)):
                relay.interactive, relay.used = interactive, False
                up.error, up.error_status = "upstream command exited prematurely", 500
                conn = http.client.HTTPConnection(
                    "127.0.0.1", relay.server_port, timeout=8
                )
                conn.request(
                    "POST",
                    "/v1/chat/completions",
                    json.dumps({"model": MODEL, "messages": [], "stream": True}),
                    {"Authorization": "Bearer t"},
                )
                response = conn.getresponse()
                self.assertEqual(response.status, status)
                response.read()
                conn.close()
            relay.interactive = True
            del up.error_status
            # Why: a window filled to the brim comes back as length with no output.
            up.reasons, up.calls, up.content = ["length"], [], ""
            up.prompt_tokens = CONTEXT[MODEL]
            conn = http.client.HTTPConnection("127.0.0.1", relay.server_port, timeout=8)
            conn.request(
                "POST",
                "/v1/chat/completions",
                json.dumps({"model": MODEL, "messages": [], "stream": True}),
                {"Authorization": "Bearer t"},
            )
            response = conn.getresponse()
            self.assertIn("exceeds the context window", response.read().decode())
            conn.close()
            del up.prompt_tokens, up.content
            # Why: an answer cut at max_tokens is resumed; a cut call or one whose arguments
            # are not JSON never reaches pi.
            relay.interactive = True
            for reasons, calls, last, status, sent in (
                (["length", "stop"], [], CONTINUE, 200, '"answeranswer"'),
                (["length"], [call], None, 400, ""),
                (
                    ["tool_calls"],
                    [call | {"function": {"name": "bash", "arguments": "{"}}],
                    None,
                    400,
                    "",
                ),
            ):
                with self.subTest(reasons=reasons, last=last):
                    up.requests, up.reasons, up.calls = [], list(reasons), list(calls)
                    conn = http.client.HTTPConnection(
                        "127.0.0.1", relay.server_port, timeout=8
                    )
                    body = {"model": MODEL, "messages": [], "stream": True}
                    conn.request(
                        "POST",
                        "/v1/chat/completions",
                        json.dumps(body | {"tools": tools}),
                        {"Authorization": "Bearer t"},
                    )
                    response = conn.getresponse()
                    seen = response.read().decode()
                    conn.close()
                    self.assertEqual(response.status, status)
                    self.assertIn(sent, seen)
                    self.assertEqual(len(up.requests), len(reasons))
                    if last:
                        self.assertEqual(
                            up.requests[-1][1]["messages"][-1]["content"], last
                        )
            up.shutdown()
            relay.shutdown()

    def test_relay_measures(self):
        # Why: the log tells a cut at max_tokens from one at the window's end and keeps no text.
        with (
            HTTPServer(("127.0.0.1", 0), Fake) as up,
            HTTPServer(("127.0.0.1", 0), _Relay) as relay,
            tempfile.TemporaryDirectory() as d,
        ):
            up.auth, up.requests = [], []
            relay.upstream_url = ("http", "127.0.0.1", up.server_port, "")
            relay.key, relay.timeout, relay.model, relay.token = "", 8, MODEL, "t"
            relay.interactive, relay.closing, relay.upstream = True, False, None
            relay.used = relay.success = False
            relay.record = _record
            for srv in (up, relay):
                threading.Thread(
                    target=srv.serve_forever, args=(0.01,), daemon=True
                ).start()
            up.details = {
                "prompt_tokens_details": {
                    "cached_tokens": 40,
                    "state_source": "ram",
                    "reuse_end": "diverged",
                },
                "completion_tokens_details": {"reasoning_tokens": 2},
            }
            log = Path(d, "new", "requests.jsonl")
            with patch.dict(os.environ, {"SORYU_REQUEST_LOG": str(log)}):
                for reasons, content, prompt, refused in (
                    (["stop"], "SECRET", 45, [None]),
                    (["length", "stop"], "SECRET", 45, [None, None]),
                    (["length"], "", 32768, ["length"]),
                    (["length"], "", 32769, ["context"]),
                    (["stop"], "", 45, ["empty"]),
                    (["stop"], "SECRET<think>", 45, ["think tag"]),
                    (["content_filter"], "SECRET", 45, ["finish"]),
                ):
                    with self.subTest(reasons=reasons, prompt=prompt, refused=refused):
                        log.unlink(missing_ok=True)
                        up.reasons, up.content = list(reasons), content
                        up.prompt_tokens = prompt
                        conn = http.client.HTTPConnection(
                            "127.0.0.1", relay.server_port, timeout=8
                        )
                        message = {"role": "user", "content": "SECRET"}
                        conn.request(
                            "POST",
                            "/v1/chat/completions",
                            json.dumps(
                                {"model": MODEL, "messages": [message], "stream": True}
                            ),
                            {"Authorization": "Bearer t"},
                        )
                        conn.getresponse().read()
                        conn.close()
                        # Why: rows are written after the answer; one more request waits for that.
                        conn = http.client.HTTPConnection(
                            "127.0.0.1", relay.server_port, timeout=8
                        )
                        conn.request("POST", "/other")
                        conn.getresponse().read()
                        conn.close()
                        text = log.read_text()
                        self.assertNotIn("SECRET", text)
                        rows = [json.loads(line) for line in text.splitlines()]
                        self.assertEqual([r.get("refused") for r in rows], refused)
                        self.assertEqual([r["finish"] for r in rows], reasons)
                        self.assertEqual(
                            [r["part"] for r in rows], list(range(len(rows)))
                        )
            row = rows[0]
            self.assertEqual(
                {k: row[k] for k in row if k not in ("at", "sec")},
                {
                    "model": MODEL,
                    "effort": "xhigh",
                    "max_tokens": 32768,
                    "thinking_token_budget": 24576,
                    "part": 0,
                    "finish": "content_filter",
                    "prompt_tokens": 45,
                    "completion_tokens": 3,
                    "reasoning_tokens": 2,
                    "cached_tokens": 40,
                    "state_source": "ram",
                    "reuse_end": "diverged",
                    "prompt_ms": 12.5,
                    "predicted_ms": 34.5,
                    "text": True,
                    "calls": 0,
                    "refused": "finish",
                },
            )
            up.shutdown()
            relay.shutdown()

    def test_exposable(self):
        # Why: the chat box binds the start dir rw; home, its dot dirs and the key never get in.
        with tempfile.TemporaryDirectory() as d:
            home = Path(d).resolve() / "home"
            key = Path(d).resolve() / "keys" / "key"
            for p in (
                home / ".ssh",
                home / "Library",
                home / "repo" / "sub",
                key.parent,
            ):
                p.mkdir(parents=True)
            with patch.dict(
                os.environ, {"HOME": str(home), "LLM_HUB_KEY_FILE": str(key)}
            ):
                for path, ok in (
                    (Path("/"), False),
                    (home, False),
                    (home.parent, False),
                    (home / ".ssh", False),
                    (home / "Library", False),
                    (key.parent, False),
                    (home / "repo", True),
                    (home / "repo" / "sub", True),
                    (Path(d).resolve() / "elsewhere", True),
                ):
                    with self.subTest(path=path):
                        self.assertEqual(_exposable(path), ok)
                repo = home / "repo"
                (repo / ".git").mkdir()
                self.assertEqual(_git_dirs(repo / "sub"), [repo / ".git"])
                (repo / ".git").rmdir()
                # Why: a worktree's .git file is writable by the agent; it must not point at a secret.
                (repo / ".git").write_text(f"gitdir: {home / '.ssh'}\n")
                self.assertEqual(_git_dirs(repo), [repo / ".git"])

    def test_invalid_worker(self):
        for engine, port in (("remote", 7000), ("pi", "other"), ("opencode", -1)):
            with self.assertRaises(RuntimeError):
                ask(engine, port, "greeting", 1)
        for url in ("ftp://host", "https://user@host", "http://", "http://h:99999"):
            with self.assertRaises(RuntimeError):
                ask("pi", url, "greeting", 1)
        with self.assertRaises(TimeoutError):
            ask("pi", 7000, "greeting", 0)
        with self.assertRaises(TimeoutError):
            ask("pi", "https://hub.example:8443", "greeting", 0)
        with self.assertRaises(RuntimeError):
            ask("pi", 7000, "greeting", 1, model="other")

    def test_no_box(self):
        with (
            patch("engines.sys.platform", "linux"),
            patch("engines.shutil.which", return_value=None),
        ):
            self.assertIn("bubblewrap", box_error("pi"))
            self.assertIn("--engine pi", box_error("opencode"))
            with self.assertRaisesRegex(RuntimeError, "bubblewrap"):
                ask("pi", 7000, "greeting", 1)
        with patch("engines.sys.platform", "win32"):
            self.assertIn("win32", box_error("pi"))
        with (
            patch("engines.sys.platform", "linux"),
            patch("engines.shutil.which", return_value="/usr/bin/x"),
            patch("engines._tools", return_value=(None, None, (Path.home().parent,))),
        ):
            self.assertIn("refusing", box_error("pi"))

    def test_skill_dirs_follow_hub_links(self):
        with tempfile.TemporaryDirectory() as d:
            home = Path(d).resolve()
            real = home / "repo" / "skills" / "pstack" / "x"
            real.mkdir(parents=True)
            hub = home / ".agents" / "skills"
            hub.mkdir(parents=True)
            (hub / "x").symlink_to(real)
            (hub / "group").mkdir()
            (hub / "group" / "y").symlink_to(real.parent)
            with patch.dict(os.environ, {"HOME": str(home)}):
                self.assertEqual(_skill_dirs(), [hub, real.parent, real])
            with patch.dict(os.environ, {"HOME": str(home / "none")}):
                self.assertEqual(_skill_dirs(), [])
            with patch("engines._tools", return_value=(Path("/n"), None, ())):
                argv = _bwrap(["true"], home, _BOX_PORT, [hub, real])
            i = argv.index(str(real))
            self.assertEqual(
                argv[i - 1 : i + 2], ["--ro-bind-try", str(real), str(real)]
            )

    def test_cli_stops_without_box(self):
        err = io.StringIO()
        with (
            tempfile.TemporaryDirectory() as d,
            contextlib.chdir(d),
            patch("engines.prepare", return_value=None),
            patch("engines.box_error", return_value="no box here"),
            patch.object(sys, "argv", ["supervisor.py", "code-1", "--port", "1"]),
            contextlib.redirect_stderr(err),
            self.assertRaises(SystemExit) as stop,
        ):
            main()
        self.assertEqual(stop.exception.code, 2)
        self.assertIn("no box here", err.getvalue())
        self.assertFalse(Path(d, ".audit").exists())

    @unittest.skipUnless(
        sys.platform.startswith("linux") and box_error("pi") is None,
        "requires Linux bwrap, node and pi",
    )
    def test_box_confines(self):
        # Why: the worker must reach only the relay socket, never a host port or an unbound host file.
        probe = """
        const fs = require("fs"), [port, secret] = process.argv.slice(1);
        fs.writeFileSync("inside", "ok");
        if (fs.existsSync(secret)) process.exit(4);
        require("net").connect(+port, "127.0.0.1")
          .on("connect", () => process.exit(3)).on("error", () => process.exit(0));
        """
        with (
            socket.create_server(("127.0.0.1", 0)) as host,
            tempfile.TemporaryDirectory() as d,
        ):
            node = os.path.realpath(__import__("shutil").which("node"))
            argv = _bwrap(
                [
                    node,
                    "-e",
                    probe,
                    str(host.getsockname()[1]),
                    str(Path(__file__).resolve()),
                ],
                Path(d),
                _BOX_PORT,
            )
            self.assertEqual(
                subprocess.run(argv, timeout=20, check=False).returncode, 0
            )
            self.assertEqual(Path(d, "inside").read_text(), "ok")

    @unittest.skipUnless(
        box_error("pi") is None
        and (
            sys.platform != "darwin"
            or all(
                Path("/opt/homebrew/bin", exe).exists() for exe in ("pi", "opencode")
            )
        ),
        "requires a worker box with Pi (and OpenCode on macOS)",
    )
    def test_verified_run(self):
        with (
            HTTPServer(("127.0.0.1", 0), Fake) as server,
            tempfile.TemporaryDirectory() as d,
        ):
            server.reason, server.auth, server.requests = "stop", [], []
            server.content = json.dumps(
                {
                    "answer.py": "def score(x):\n    return x * x + 2 * x - 3\n",
                    "README.md": "score(0) = -3\n",
                }
            )
            threading.Thread(
                target=server.serve_forever, args=(0.01,), daemon=True
            ).start()
            state = run(Path(d), "code-1", "pi", server.server_port, ask)
            server.shutdown()
        self.assertEqual((state["status"], state["tries"]), ("verified", 1))

    @unittest.skipUnless(
        box_error("pi") is None
        and (
            sys.platform != "darwin"
            or all(
                Path("/opt/homebrew/bin", exe).exists() for exe in ("pi", "opencode")
            )
        ),
        "requires a worker box with Pi (and OpenCode on macOS)",
    )
    def test_workers(self):
        engines = ("pi", "opencode") if sys.platform == "darwin" else ("pi",)
        with HTTPServer(("127.0.0.1", 0), Fake) as server:
            server.reason = "stop"
            server.auth = []
            threading.Thread(
                target=server.serve_forever, args=(0.01,), daemon=True
            ).start()
            for engine in engines:
                with self.subTest(engine=engine):
                    server.requests = []
                    self.assertEqual(
                        ask(engine, server.server_port, "greeting", 8), "answer"
                    )
                    self.assertEqual(
                        ask.last_usage, {"prompt_tokens": 45, "completion_tokens": 3}
                    )
                    ((path, request),) = server.requests
                    self.assertEqual(path, "/v1/chat/completions")
                    self.assertEqual(request["model"], MODEL)
                    self.assertEqual(request["max_tokens"], 32768)
                    self.assertNotIn("tools", request)
                    # Why: pi must pick xhigh itself; OpenCode sends none and the relay fills it in.
                    self.assertEqual(request.get("reasoning_effort"), "xhigh")
                    self.assertIn("greeting", str(request["messages"]))
            with patch.dict(os.environ, {"LLM_HUB_KEY": "k1"}):
                server.requests = []
                url = f"http://127.0.0.1:{server.server_port}"
                self.assertEqual(ask("pi", url, "greeting", 8), "answer")
                self.assertEqual(server.requests[0][0], "/v1/chat/completions")
                self.assertEqual(server.auth[-1], "Bearer k1")
            for engine in engines:
                with self.subTest(engine=engine, model=MODELS[1]):
                    server.requests, server.auth = [], []
                    with mock.patch.dict(os.environ, {"LLM_HUB_KEY": "k"}):
                        ask(engine, server.server_port, "greeting", 8, MODELS[1])
                    self.assertEqual(server.requests[0][1]["model"], MODELS[1])
                    # Why: NemoChonk's template rejects medium; high is its own default.
                    self.assertEqual(
                        server.requests[0][1].get("reasoning_effort"),
                        "high" if engine == "pi" else None,
                    )
                    self.assertEqual(server.auth, ["Bearer k"])
            server.reason = "length"
            for engine in engines:
                with self.subTest(engine=engine, reason="length"):
                    server.requests = []
                    with self.assertRaises(RuntimeError):
                        ask(engine, server.server_port, "greeting", 8)
                    self.assertEqual(len(server.requests), 1)
                    with self.assertRaises(TimeoutError):
                        ask(engine, server.server_port, "greeting", 0.001)
                    self.assertEqual(ask.last_usage, {})
            server.shutdown()

    @unittest.skipUnless(
        box_error("pi") is None
        and (sys.platform != "darwin" or Path("/opt/homebrew/bin/pi").exists()),
        "requires a worker box with Pi",
    )
    def test_long_prompt(self):
        # Why: soryu advertises 1M tokens, so a prompt past 128K tokens and 4 MB must reach upstream.
        prompt = "長" * 1_500_000
        with HTTPServer(("127.0.0.1", 0), Fake) as server:
            server.reason, server.auth, server.requests = "stop", [], []
            threading.Thread(
                target=server.serve_forever, args=(0.01,), daemon=True
            ).start()
            self.assertEqual(ask("pi", server.server_port, prompt, 60), "answer")
            server.shutdown()
        self.assertIn(prompt, json.dumps(server.requests[0][1], ensure_ascii=False))

    @unittest.skipUnless(
        box_error("pi") is None
        and (sys.platform != "darwin" or Path("/opt/homebrew/bin/pi").exists()),
        "requires a worker box with Pi",
    )
    def test_chat(self):
        # Why: plain soryu must give a working chat whose model Ctrl+P switches.
        import pty
        import select
        import time

        with HTTPServer(("127.0.0.1", 0), Fake) as server:
            server.reason, server.auth, server.requests = "stop", [], []
            threading.Thread(
                target=server.serve_forever, args=(0.01,), daemon=True
            ).start()
            pid, fd = pty.fork()
            if pid == 0:
                os.environ.update(TERM="xterm-256color", LLM_HUB_KEY="k")
                os._exit(chat(server.server_port))
            seen = b""

            def pump(done, limit=30):
                nonlocal seen
                end = time.monotonic() + limit
                while not done() and time.monotonic() < end:
                    if select.select([fd], [], [], 0.2)[0]:
                        with contextlib.suppress(OSError):
                            seen += os.read(fd, 65536)

            pump(lambda: MODEL.encode() in seen)
            for n, keys in enumerate((b"hello\r", b"\x10again\r", b"\x10muse\r"), 1):
                for k in keys:
                    os.write(fd, bytes([k]))
                    pump(lambda: False, 0.2)
                pump(lambda n=n: len(server.requests) >= n)
            pump(lambda: False, 2)
            os.write(fd, b"\x04")
            pump(lambda: False, 3)
            _, status = os.waitpid(pid, 0)
            server.shutdown()
        self.assertEqual(os.waitstatus_to_exitcode(status), 0)
        self.assertEqual(
            [(r["model"], r.get("reasoning_effort")) for _, r in server.requests],
            # Why: muse's xhigh must not follow the user to the other models.
            [(MODEL, "xhigh"), (MODELS[0], "medium"), (MODELS[1], "high")],
        )
        self.assertEqual(server.auth, ["Bearer k"] * 3)
        self.assertIn(b"answer", seen)
        # Why: the footer shows the context window pi was told; without it pi shows 128K.
        self.assertIn(b"/1.0M", seen)
        self.assertIn(b"/786k", seen)

    @unittest.skipUnless(
        box_error("pi") is None
        and (sys.platform != "darwin" or Path("/opt/homebrew/bin/pi").exists()),
        "requires a worker box with Pi",
    )
    def test_chat_work_tree(self):
        # Why: chat edits the tree it started in through bash, and still cannot read outside it
        # or write the repo's hooks, which the host runs later.
        import pty
        import select
        import time

        with (
            HTTPServer(("127.0.0.1", 0), Fake) as server,
            tempfile.TemporaryDirectory() as work,
            tempfile.TemporaryDirectory() as outside,
        ):
            subprocess.run(["git", "init", "-q", work], check=True)
            Path(work, ".git", "hooks").mkdir(exist_ok=True)
            config = Path(work, ".git", "config").read_text()
            canary = Path(outside, "canary")
            canary.write_text("CANARY-not-for-the-box")
            command = (
                f"cat {canary}; echo ok > inside; git add inside;"
                " git -c user.name=t -c user.email=t@t commit -qm boxed;"
                " echo x > .git/hooks/x; echo y >> .git/config; echo end"
            )
            server.reason, server.auth, server.requests = "stop", [], []
            server.calls = [
                {
                    "id": "c1",
                    "function": {
                        "name": "bash",
                        "arguments": json.dumps({"command": command}),
                    },
                }
            ]
            threading.Thread(
                target=server.serve_forever, args=(0.01,), daemon=True
            ).start()
            pid, fd = pty.fork()
            if pid == 0:
                os.chdir(work)
                os.environ.update(TERM="xterm-256color", LLM_HUB_KEY="k")
                os._exit(chat(server.server_port))
            seen = b""

            def pump(done, limit=40):
                nonlocal seen
                end = time.monotonic() + limit
                while not done() and time.monotonic() < end:
                    if select.select([fd], [], [], 0.2)[0]:
                        with contextlib.suppress(OSError):
                            seen += os.read(fd, 65536)

            pump(lambda: MODEL.encode() in seen)
            for k in b"go\r":
                os.write(fd, bytes([k]))
                pump(lambda: False, 0.2)
            pump(lambda: len(server.requests) >= 2)
            pump(lambda: False, 2)
            os.write(fd, b"\x04")
            pump(lambda: False, 3)
            os.waitpid(pid, 0)
            server.shutdown()
            self.assertEqual(Path(work, "inside").read_text(), "ok\n")
            self.assertFalse(Path(work, ".git", "hooks", "x").exists())
            self.assertEqual(Path(work, ".git", "config").read_text(), config)
            log = subprocess.run(
                ["git", "-C", work, "log", "--format=%s"],
                check=False,
                capture_output=True,
                text=True,
            ).stdout
            # Why: only the macOS box lets commits through; bwrap keeps .git frozen.
            self.assertEqual(log, "boxed\n" if sys.platform == "darwin" else "")
        result = json.dumps(server.requests[1][1]["messages"][-1])
        self.assertIn("end", result)
        self.assertNotIn("CANARY", result)
