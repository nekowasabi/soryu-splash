"""Sends the same scenarios to two daemons with a scripted Splash behind each, and compares the
requests Splash received, the answers, the event streams, the saved sessions and the workspaces.

usage: daemon.py REFERENCE CANDIDATE [SCENARIO...]
"""

import base64
import http.client
import http.server
import json
import os
import re
import shutil
import signal
import socket
import socketserver
import subprocess
import sys
import tempfile
import threading
import time

import stories

BINARIES = [os.path.abspath(p) for p in sys.argv[1:3]]
TOKEN = "s" * 40


def sse(*events):
    return "".join(
        f"data: {e if isinstance(e, str) else json.dumps(e)}\n\n" for e in events
    ).encode()


def reply(delta, reason="stop"):
    return sse(
        {"choices": [{"delta": delta}]},
        {
            "choices": [{"delta": {}, "finish_reason": reason}],
            "timings": {"prompt_ms": 1, "predicted_ms": 5},
        },
        {"choices": [], "usage": {"prompt_tokens": 100, "completion_tokens": 5}},
        "[DONE]",
    )


def say(text, **more):
    return reply(dict(content=text, **more))


def call(*calls):
    return reply(
        {
            "tool_calls": [
                {
                    "index": i,
                    "id": f"t{i}",
                    "type": "function",
                    "function": {"name": n, "arguments": json.dumps(a)},
                }
                for i, (n, a) in enumerate(calls)
            ]
        },
        "tool_calls",
    )


class Splash(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True

    def __init__(self, path):
        super().__init__(path, Handler)
        self.seen, self.script, self.count, self.lock, self.pause = (
            [],
            [],
            100,
            threading.Lock(),
            None,
        )

    def handle_error(self, request, client_address):
        pass


class Handler(http.server.BaseHTTPRequestHandler):
    def address_string(self):
        return "client"

    def log_message(self, *a):
        pass

    def send(self, data, kind="application/json"):
        self.send_response(200)
        self.send_header("content-type", kind)
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        self.send(
            json.dumps({"state": {"active_lanes": 0}, "active_requests": []}).encode()
        )

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        s = self.server
        with s.lock:
            s.seen.append((self.path, body))
            if self.path.endswith("count_tokens"):
                n = s.count(body) if callable(s.count) else s.count
                return self.send(json.dumps({"input_tokens": n}).encode())
            step = (
                s.script(body)
                if callable(s.script)
                else s.script.pop(0)
                if s.script
                else say("out of script")
            )
        if step == "hang":
            s.pause.wait(20)
            return
        self.send(step, "text/event-stream")


class Client(http.client.HTTPConnection):
    def __init__(self, path):
        super().__init__("localhost", timeout=60)
        self.path = path

    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.settimeout(60)
        self.sock.connect(self.path)


class World:
    """One daemon in its own home, with its own workspace and Splash."""

    def __init__(self, binary, hook=None, git=False, roots=1, racing=False):
        self.top = os.path.realpath(tempfile.mkdtemp(prefix="soryu-daemon"))
        self.work = os.path.join(self.top, "repo")
        os.mkdir(self.work)
        self.second = os.path.join(self.top, "second")
        os.mkdir(self.second)
        self.put("a.txt", "one\ntwo\nthree\n")
        self.put(
            ".agents/skills/greet/SKILL.md",
            "---\nname: greet\ndescription: Says hello\n---\nSay hello to $ARGUMENTS\n",
        )
        self.put(
            ".agents/skills/interrogate/SKILL.md",
            "---\nname: interrogate\ndescription: Reviews\n---\nReview\n",
        )
        if git:
            quiet = {
                "cwd": self.work,
                "check": True,
                "stdout": subprocess.DEVNULL,
                "stderr": subprocess.DEVNULL,
            }
            for args in (
                ["init", "-q"],
                ["add", "."],
                [
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@example.com",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-qm",
                    "seed",
                ],
            ):
                subprocess.run(["git"] + args, **quiet)  # noqa: PLW1510 (quiet holds check)
        self.splash = Splash(os.path.join(self.top, "splash"))
        self.splash.pause = threading.Event()
        threading.Thread(
            target=self.splash.serve_forever, args=(0.02,), daemon=True
        ).start()
        self.socket = os.path.join(self.top, "state", "api.sock")
        env = {k: v for k, v in os.environ.items() if not k.startswith("SORYU_")}
        os.mkdir(os.path.join(self.top, "tmp"))
        env.update(
            TMPDIR=os.path.join(self.top, "tmp"),
            HOME=self.top,
            SORYU_HOME=os.path.join(self.top, "state"),
            SORYU_TOKEN=TOKEN,
        )
        if hook:
            path = os.path.join(self.top, "hook.sh")
            with open(path, "w") as f:
                f.write(hook)
            os.chmod(path, 0o700)
            env["SORYU_PRE_TOOL_USE"] = path
        args = [binary, "serve", "--splash-socket", self.splash.server_address]
        for root in [self.work, self.second][:roots]:
            args += ["--root", root]
        self.log = open(os.path.join(self.top, "log"), "w+")  # noqa: SIM115 (closed with the world)
        self.proc = subprocess.Popen(
            args, cwd=self.work, env=env, stderr=self.log, stdout=self.log
        )
        for _ in range(500):
            if os.path.exists(self.socket):
                break
            if self.proc.poll() is not None:
                break
            time.sleep(0.01)
        self.names, self.racing = {}, racing

    def put(self, path, text):
        full = os.path.join(self.work, path)
        os.makedirs(os.path.dirname(full), exist_ok=True)
        with open(full, "w") as f:
            f.write(text)

    def request(self, method, path, body=None, token=TOKEN, headers=None, raw=None):
        c = Client(self.socket)
        h = {"authorization": "Bearer " + token}
        data = raw
        if body is not None:
            data = json.dumps(body)
        if data is not None:
            h["content-type"] = "application/json"
        h.update(headers or {})
        c.request(method, path, data, h)
        r = c.getresponse()
        text = r.read().decode()
        c.close()
        if r.getheader("content-type", "").startswith("text/event-stream"):
            events = [
                line[6:] for line in text.split("\n") if line.startswith("data: ")
            ]
            return r.status, [json.loads(e) if e != "[DONE]" else e for e in events]
        try:
            return r.status, json.loads(text)
        except ValueError:
            return r.status, text.split(":")[0]

    def session(self, **options):
        status, info = self.request(
            "POST", "/v1/sessions", dict(workdir=self.work, **options)
        )
        assert status == 201, (status, info)
        return info["id"]

    def message(self, id, content, **more):
        return self.request(
            "POST", f"/v1/sessions/{id}/messages", dict(content=content, **more)
        )

    def close(self):
        self.splash.pause.set()
        if self.proc.poll() is None:
            self.proc.send_signal(signal.SIGTERM)
        try:
            code = self.proc.wait(20)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            code = "killed"
        self.splash.shutdown()
        self.splash.server_close()
        return code

    def settle(self, value):
        """Replaces what differs between any two runs: paths, ids, keys and times."""
        text = json.dumps(value, sort_keys=True, ensure_ascii=False)
        text = text.replace(self.top, "TOP").replace(
            self.top.replace("/private", "", 1), "TOP"
        )

        text = re.sub(r"TOP/tmp/[^/\s\"\\]+", "TOP/tmp/NEW", text)

        def name(m):
            return (
                "ID"
                if self.racing
                else self.names.setdefault(m.group(0), f"ID{len(self.names)}")
            )

        text = re.sub(
            r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}|\b[0-9a-f]{64}\b",
            name,
            text,
        )
        text = re.sub(
            r'"(\w*(?:_ms|seconds|elapsed)\w*)": [0-9.e+-]+', r'"\1": 0', text
        )
        if self.racing:
            text = re.sub(r"\(\d+ bytes\)", "(N bytes)", reworded(text))
            text = re.sub(r'(\\*"segment\\*"): ?\d+', r"\1: 0", text)
        value = json.loads(text)
        return in_order(value) if self.racing else value

    def files(self):
        out = {}
        for base, dirs, names in os.walk(self.top):
            dirs[:] = sorted(d for d in dirs if d not in (".git", "tmp"))
            for n in sorted(names):
                full = os.path.join(base, n)
                rel = os.path.relpath(full, self.top)
                if (
                    rel in ("log", "hook.sh")
                    or os.path.islink(full)
                    or not os.path.isfile(full)
                ):
                    continue
                with open(full, errors="replace") as f:
                    text = f.read()
                try:
                    text = json.loads(text)
                except ValueError:
                    pass
                out[rel] = [oct(os.stat(full).st_mode & 0o777), text]
        return out


def in_order(events):
    """Workers that run side by side may take turns in any order."""
    if isinstance(events, list) and len(events) == 2 and isinstance(events[1], list):
        return [events[0], sorted(events[1], key=json.dumps)]
    return events


SCENARIOS = {}


def scenario(**options):
    def add(f):
        SCENARIOS[f.__name__] = (f, options)
        return f

    return add


@scenario()
def routes(w):
    bad = "0" * 8 + "-0000-4000-8000-" + "0" * 12
    id = w.session(
        effort="low",
        priority="background",
        temperature=1.0,
        top_p=0.95,
        top_k=64,
        require_verification=True,
        reasoning="lean",
    )
    head = lambda p: {
        "x-soryu-workdir": base64.urlsafe_b64encode(p.encode()).decode().rstrip("=")
    }
    s = "/v1/sessions"
    yield w.request("GET", s, token="x" * 40)
    yield w.request("GET", "/nowhere", token="x")
    yield w.request("GET", "/nowhere")
    yield w.request("PUT", s)
    yield w.request("GET", s)
    yield w.request("GET", s + "/" + id)
    yield w.request("GET", s + "/" + bad)
    yield w.request("GET", s + "/nonsense")
    yield w.request("GET", s + "/" + id + "/input")
    yield w.request("GET", s + "/" + id + "/other")
    yield w.request("POST", s + "/" + id + "/cancel")
    yield w.request("POST", s + "/" + bad + "/cancel")
    yield w.request("GET", s, headers=head(w.work))
    yield w.request("GET", s, headers=head("/usr"))
    yield w.request("GET", s, headers=head("relative"))
    yield w.request("GET", s, headers={"x-soryu-workdir": "***"})
    yield w.request("POST", s, {"workdir": "/usr"})
    yield w.request("POST", s, {"workdir": w.work + "/missing"})
    yield w.request("POST", s, {"workdir": w.work, "session_id": id})
    # Only the wording of this refusal differs.
    yield w.request("POST", s, {"workdir": w.work, "session_id": "nonsense"})[0]
    yield w.request(
        "POST",
        s,
        {
            "workdir": w.work,
            "session_id": id.upper().replace(id[:8].upper(), "ABCDEF01"),
        },
    )
    yield w.request("POST", s, {"workdir": w.work, "temperature": -1})
    yield w.request("POST", s, {"workdir": w.work, "effort": "extreme"})
    yield w.request("POST", s, {"workdir": w.work, "effort": None})
    yield w.request("POST", s, {"workdir": w.work, "top_k": "64"})
    yield w.request("POST", s, {})
    yield w.request("POST", s, [])
    yield w.request("POST", s, raw="{")
    yield w.request("POST", s, raw="{}", headers={"content-type": "text/plain"})
    yield w.request(
        "POST", s + "/" + id + "/fork", {"history_version": 0, "temperature": 2.0}
    )
    yield w.request("POST", s + "/" + id + "/fork", {"history_version": 9})
    yield w.request(
        "POST", s + "/" + id + "/fork", {"history_version": 9, "top_p": 1.5}
    )
    yield w.request("POST", s + "/" + id + "/fork", {})
    yield w.request(
        "POST", s + "/" + id + "/fork", {"history_version": 0, "top_k": "1"}
    )
    yield w.request("POST", s + "/" + bad + "/fork", {"history_version": 0})
    yield w.message(bad, "hello")
    yield w.message(id, 5)
    yield w.message(id, " \n")
    yield w.message(id, "hello", base_version=7)
    yield w.request(
        "POST", s + "/" + id + "/messages", {"content": "x", "contract": "yes"}
    )


@scenario()
def turns(w):
    id = w.session()
    w.splash.script = [say("hello", reasoning_content="think"), say("again")]
    yield w.message(id, "say hello")
    yield w.message(
        id,
        "and again",
        base_version=w.request("GET", "/v1/sessions/" + id)[1]["history_version"],
    )
    yield w.request("GET", "/v1/sessions/" + id)


@scenario()
def tools(w):
    id = w.session(require_verification=True)
    w.splash.script = [
        call(("read", {"path": "a.txt"}), ("grep", {"pattern": "t", "path": "."})),
        call(
            ("edit", {"path": "a.txt", "edits": [{"oldText": "two", "newText": "2"}]})
        ),
        say("done without a check"),
        call(("bash", {"command": "cat a.txt", "verify": True})),
        say("verified"),
        call(("write", {"path": "deep/new.txt", "content": "new\n"}), ("nothing", {})),
        call(("bash", {"command": "false", "verify": True})),
        say("claims success"),
        call(("todo", {"items": [{"text": "x", "status": "pending"}]})),
        say("final"),
        say("final again"),
        say("final once more"),
    ]
    yield w.message(id, "edit a.txt")
    yield w.message(id, "more")
    yield w.request("GET", "/v1/sessions/" + id)


@scenario()
def skills(w):
    id = w.session()
    w.splash.script = lambda body: say("ok")
    yield w.message(id, "/greet the world")
    yield w.message(id, "/skill:greet twice")
    yield w.message(id, "/unknown thing")


@scenario()
def contract(w):
    id = w.session()
    w.splash.script = [
        say("not json"),
        say(json.dumps({"answer.py": "def score(x): return x*x+2*x-3"})),
        say(json.dumps({"README.md": "score(0) = -3"})),
    ]
    yield w.message(id, "code-1", contract=True)
    yield w.message(id, "code-1", contract=True)
    yield w.message(id, "code-16", contract=True)
    w.splash.script = lambda body: say("{}")
    yield w.message(id, "code-2", contract=True)
    yield w.message(id, "code-2", contract=True)


@scenario()
def failures(w):
    id = w.session()
    w.splash.script = [sse({"error": {"message": "failed"}}, "[DONE]")]
    yield w.message(id, "fail")
    w.splash.script = [reply({"content": "cut"}, "length"), say("rest"), say("more")]
    yield w.message(id, "long")
    w.splash.script = lambda body: say("line\n" * 120)
    yield w.message(id, "repeat")
    w.splash.script = lambda body: say("")
    yield w.message(id, "empty")


@scenario(hook='#!/bin/sh\ncat >"$HOME/asked"\nexit 2\n')
def refused(w):
    id = w.session()
    w.splash.script = [call(("bash", {"command": "touch unexpected"})), say("x")]
    yield w.message(id, "need approval")
    yield w.request("GET", "/v1/sessions/" + id)


@scenario(
    hook='#!/bin/sh\ncat >/dev/null\necho \'{"hookSpecificOutput":{"permissionDecision":"allow"}}\'\n'
)
def approved(w):
    id = w.session()
    w.splash.script = [
        call(("bash", {"command": "echo hi", "verify": True})),
        call(("bash", {"command": "rm a.txt"})),
        say("x"),
        say("y"),
    ]
    yield w.message(id, "go")


@scenario(hook="#!/bin/sh\nexit 1\n")
def broken_hook(w):
    id = w.session()
    w.splash.script = [call(("bash", {"command": "echo hi"})), say("x")]
    yield w.message(id, "go")


@scenario(git=True)
def workers(w):
    w.put("a.txt", "one\nchanged\n")
    w.put("fresh.txt", "untracked\n")

    def script(body):
        last = json.dumps(body["messages"][-1])
        everything = json.dumps(body["messages"])
        if "independent worker" in everything:
            if '"tool"' in last:
                return say("worker report")
            return call(("bash", {"command": "cat a.txt; ls", "verify": True}))
        if "delegate" in last:
            return call(("task", {"prompt": "look", "count": 1, "copy_changes": True}))
        if "misuse" in last:
            return call(
                ("task", {"wait": True}),
                ("task", {"prompt": " "}),
                ("task", {"prompt": "x", "count": 9}),
            )
        if "background" in last:
            return call(("task", {"prompt": "look", "run_in_background": True}))
        return say("finished")

    w.splash.script = script
    id = w.session()
    yield w.message(id, "delegate this")
    yield w.message(id, "misuse this")
    yield w.message(id, "background this")


@scenario(git=True, racing=True)
def interrogate(w):
    w.put("a.txt", "one\nchanged\n")

    def script(body):
        text = json.dumps(body["messages"])
        if "Consolidate verified" in text:
            return say("merged")
        if "independent worker" in text:
            return (
                say("finding")
                if '"role": "tool"' in text
                else call(("bash", {"command": "cat a.txt", "verify": True}))
            )
        return say("the objective")

    w.splash.script = script
    id = w.session()
    yield w.message(id, "/interrogate check the change")
    yield w.request("GET", "/v1/sessions/" + id)


@scenario()
def chat(w):
    c = "/v1/chat/completions"
    hello = [{"role": "user", "content": "hi"}]
    w.splash.script = lambda body: (
        call(("read", {"path": "x"}))
        if "tool" in json.dumps(body["messages"])
        else say("hey", reasoning_content="hm")
    )
    yield w.request("POST", c, {"messages": hello})
    yield w.request(
        "POST",
        c,
        {
            "messages": hello,
            "stream": True,
            "stream_options": {"include_usage": True},
            "cache_salt": "mine",
            "priority": "foreground",
        },
    )
    yield w.request(
        "POST",
        c,
        {
            "messages": [{"role": "user", "content": "tool"}],
            "stream": True,
            "reasoning_effort": "low",
            "max_tokens": 5,
        },
    )
    yield w.request("POST", c, {"messages": [{"role": "user", "content": "tool"}]})
    yield w.request("POST", c, {"messages": 5})
    yield w.request("POST", c, {"messages": hello, "max_tokens": 0})
    yield w.request("POST", c, {"messages": hello, "max_tokens": "x"})
    yield w.request("POST", c, {"messages": hello, "max_tokens": 16385, "stream": True})
    w.splash.count = 10**6
    yield w.request("POST", c, {"messages": hello})
    w.splash.count = 100
    w.splash.script = lambda body: say("")
    yield w.request("POST", c, {"messages": hello})


@scenario()
def cancelled(w):
    id = w.session()
    w.splash.script = ["hang", say("after")]
    got = []
    t = threading.Thread(target=lambda: got.append(w.message(id, "wait")))
    t.start()
    while not any(p.endswith("completions") for p, _ in list(w.splash.seen)):
        time.sleep(0.01)
    began = time.time()
    yield w.request("POST", f"/v1/sessions/{id}/cancel")
    t.join(20)
    yield time.time() - began < 3
    yield got
    yield w.message(id, "go on")


@scenario()
def arena_cancelled(w):
    w.put("numbers.txt", "1 2 3\n")
    w.put(
        ".agents/skills/arena/SKILL.md",
        "---\nname: arena\ndescription: Searches\n---\nSearch\n",
    )
    w.splash.script = stories.script("frozen", say, call)
    id = w.session()
    got = []
    t = threading.Thread(
        target=lambda: got.append(w.message(id, "/arena " + stories.TASK))
    )
    t.start()
    while not any(
        "TEST DESIGNER. Design" in json.dumps(b["messages"][-1])
        for p, b in list(w.splash.seen)
        if p.endswith("completions")
    ):
        time.sleep(0.01)
    yield w.request("POST", f"/v1/sessions/{id}/cancel")
    t.join(20)
    yield got
    yield w.request("GET", "/v1/sessions/" + id)


@scenario()
def resumed(w):
    id = w.session()
    w.splash.count = lambda body: (
        250000 if "big" in json.dumps(body["messages"][-1]) else 100
    )
    w.splash.script = lambda body: say(
        "note" if "handoff" in json.dumps(body["messages"][-1]) else "ok"
    )
    w.splash.script, inner = (lambda body: inner(body)), w.splash.script
    yield w.message(id, "first")
    yield w.message(id, "a big one")
    yield w.message(id, "last")


@scenario(roots=2)
def projects(w):
    head = lambda p: {
        "x-soryu-workdir": base64.urlsafe_b64encode(p.encode()).decode().rstrip("=")
    }
    id = w.session()
    yield w.request("GET", "/v1/sessions")
    yield w.request("GET", "/v1/sessions", headers=head(w.work))
    yield w.request("GET", "/v1/sessions", headers=head(w.second))
    yield w.request("GET", "/v1/sessions/" + id, headers=head(w.second))
    yield w.request("POST", "/v1/sessions", {"workdir": w.work}, headers=head(w.second))


def arena(name, **options):
    def play(w):
        w.put("numbers.txt", "1 2 3\n")
        w.put(
            ".agents/skills/arena/SKILL.md",
            "---\nname: arena\ndescription: Searches\n---\nSearch\n",
        )
        w.splash.script = stories.script(name, say, call)
        id = w.session()
        yield w.message(id, "/arena " + stories.TASKS.get(name, stories.TASK))
        yield w.request("GET", "/v1/sessions/" + id)

    SCENARIOS["arena_" + name + ("_git" if options.get("git") else "")] = (
        play,
        dict(racing=True, **options),
    )


for name in stories.STORIES:
    if name not in ("frozen", "late"):
        arena(name)
for name in ("perfect", "second_plan", "edited"):
    arena(name, git=True)


def run(binary, name):
    f, options = SCENARIOS[name]
    w = World(binary, **options)
    out = {}
    try:
        out["answers"] = [w.settle(a) for a in f(w)]
    except Exception as e:  # noqa: BLE001 (a crash is an answer to compare)
        w.log.seek(0)
        out["crash"] = f"{e!r}\n{w.log.read()}"
    began = time.time()
    out["exit"] = w.close()
    out["slow stop"] = time.time() - began > 5
    out["splash"] = [w.settle(list(s)) for s in w.splash.seen]
    if w.racing:
        out["splash"].sort(key=json.dumps)
    files = w.files()
    if w.racing:
        # Records are numbered in the order they finish, so only their contents can be compared.
        files = [[re.sub(r"/\d+$", "/N", path), one] for path, one in files.items()]
    out["files"] = w.settle(files)
    if w.racing:
        out["files"].sort(key=json.dumps)
    shutil.rmtree(w.top, ignore_errors=True)
    return out


def differ(a, b, path=""):
    if type(a) != type(b):
        yield path, a, b
    elif isinstance(a, dict):
        for k in sorted(set(a) | set(b)):
            if k not in a or k not in b:
                yield path + "." + k, a.get(k, "(absent)"), b.get(k, "(absent)")
            else:
                yield from differ(a[k], b[k], path + "." + k)
    elif isinstance(a, list):
        if len(a) != len(b):
            yield path + ".length", len(a), len(b)
        for i, (x, y) in enumerate(zip(a, b)):
            yield from differ(x, y, f"{path}[{i}]")
    elif a != b:
        yield path, a, b


def reworded(text):
    """Wording that comes from a JSON library, and numbers given in the order parallel checks finish."""
    text = text.replace(
        "EOF while parsing a list at line 1 column 1",
        "expected a JSON value, found Token.End at byte 1",
    )
    return re.sub(r"#\d+: exit", "#N: exit", text)


def near(a, b):
    """The two zstd encoders may differ by a few bytes on the same patch."""
    return isinstance(a, int) and isinstance(b, int) and abs(a - b) <= max(3, a // 20)


def explain(path, a, b):
    """Prints both values from shortly before the first place where they part."""
    a, b = (json.dumps(x, ensure_ascii=False) for x in (a, b))
    at = max(0, len(os.path.commonprefix([a, b])) - 60)
    print(f"  {path}\n    - {a[at : at + 300]}\n    + {b[at : at + 300]}")


if __name__ == "__main__":
    show = os.environ.get("SHOW")
    total = 0
    for name in sys.argv[3:] or SCENARIOS:
        old, new = (run(b, name) for b in BINARIES)
        if show:
            print(json.dumps(new[show], ensure_ascii=False, indent=1))
        found = [
            f
            for f in differ(old, new)
            if not (f[0].endswith(".complexity") and near(*f[1:]))
        ]
        total += len(found)
        print(
            f"{name:<12} {len(old.get('answers', [])):3} answers, {len(old['splash']):3} Splash requests, {len(found)} differences"
        )
        if "crash" in old:
            print("  reference failed", old["crash"][:600])
        for path, a, b in found[:12]:
            explain(path, a, b)
    sys.exit(total > 0)
