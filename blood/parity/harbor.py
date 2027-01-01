"""Runs the same Harbor trials through two binaries, with a scripted Splash and a local stand-in for the
container, and compares the printed events, the requests Splash received, the commands and the files.

usage: harbor.py REFERENCE CANDIDATE [STORY...]
"""

import http.server
import itertools
import json
import os
import re
import shutil
import socketserver
import subprocess
import sys
import tempfile
import threading

sys.dont_write_bytecode = True
import stories

import daemon

GNU = next(
    (p for p in ("/opt/homebrew/opt/coreutils/libexec/gnubin",) if os.path.isdir(p)),
    None,
)
TOKEN = "t" * 40


class Container(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True


class Tool(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        s = self.server
        if self.path != "/tool" or self.headers["authorization"] != "Bearer " + TOKEN:
            self.send_error(403)
            return
        where = s.work
        if body["isolated"]:
            where = "{}/iso-{}/work".format(s.store, body["isolated"])
        command = body["command"]
        env = dict(os.environ)
        if body["transaction"]:
            command = f"set -e\numask 077\nstore={s.store}\nresults=\n{command}"
        elif GNU:
            env["PATH"] = GNU + ":" + env["PATH"]
        with s.lock:
            s.seen.append(
                {
                    "isolated": bool(body["isolated"]),
                    "transaction": body["transaction"],
                    "timeout": body["timeout"],
                    "command": body["command"],
                }
            )
        done = subprocess.run(
            ["bash", "-c", command],
            cwd=where,
            env=env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            timeout=body["timeout"],
            check=False,
        )
        data = json.dumps(
            {
                "code": done.returncode,
                "stdout": done.stdout.decode(errors="replace"),
                "stderr": done.stderr.decode(errors="replace"),
            }
        ).encode()
        self.send_response(200)
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def trial(binary, name):
    top = os.path.realpath(tempfile.mkdtemp(prefix="soryu-harbor"))
    server = Container(("127.0.0.1", 0), Tool)
    server.work, server.store, server.seen, server.lock = (
        os.path.join(top, "app"),
        os.path.join(top, "store"),
        [],
        threading.Lock(),
    )
    os.mkdir(server.work)
    os.mkdir(server.store)
    with open(os.path.join(server.work, "numbers.txt"), "w") as f:
        f.write("1 2 3\n")
    splash = daemon.Splash(os.path.join(top, "splash"))
    splash.pause = threading.Event()
    splash.script = stories.script(name, daemon.say, daemon.call)
    for s in (server, splash):
        threading.Thread(target=s.serve_forever, args=(0.02,), daemon=True).start()
    task = {
        "port": server.server_address[1],
        "token": TOKEN,
        "cwd": "/app",
        "instruction": stories.TASKS.get(name, stories.TASK),
        "capabilities": "python3",
    }
    env = {k: v for k, v in os.environ.items() if not k.startswith("SORYU_")}
    done = subprocess.run(
        [binary, "harbor"],
        input=json.dumps(task),
        env=dict(env, SORYU_SPLASH_SOCKET=splash.server_address),
        capture_output=True,
        text=True,
        timeout=300,
        check=False,
    )
    files = {}
    for n in sorted(os.listdir(server.work)):
        with open(os.path.join(server.work, n), errors="replace") as f:
            files[n] = f.read()
    left = sorted(
        re.sub(r"[0-9a-f]{8}-[0-9a-f-]{27}|\..{8}$", "ID", n)
        for n in os.listdir(server.store)
        if n.startswith(("iso", "patch", "stage", "diff"))
    )
    out = {
        "exit": done.returncode,
        "error": done.stderr,
        "events": [json.loads(l) for l in done.stdout.splitlines()],
        "splash": [list(s) for s in splash.seen],
        "commands": server.seen,
        "files": files,
        "left": left,
    }
    splash.pause.set()
    for s in (server, splash):
        s.shutdown()
        s.server_close()
    shutil.rmtree(top, ignore_errors=True)
    text = json.dumps(out, ensure_ascii=False).replace(top, "TOP")
    text = re.sub(
        r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}|\b[0-9a-f]{64}\b",
        "ID",
        text,
    )
    # Checks run side by side, so their records are numbered in any order.
    text = re.sub(
        r'("segment"): \d+', r"\1: 0", re.sub(r"\.soryu\.\w{8}", ".soryu.TMP", text)
    )
    text = re.sub(r'(\\*"\w*(?:_ms|elapsed)\w*\\*"): ?[0-9.e+-]+', r"\1: 0", text)
    out = json.loads(daemon.reworded(text))
    # Checks run side by side, so their commands come in any order.
    counted = {}
    for c in out.pop("commands"):
        # A plan that runs ahead is cut off at any moment, and copies are removed in the background.
        if c["command"].startswith("rm -rf") or "dd if=" in c["command"]:
            continue
        if c["transaction"]:
            c["command"] = re.sub(
                r"\n+set -eo pipefail\nshopt.*", "", c["command"], flags=re.DOTALL
            )
        key = json.dumps(c, ensure_ascii=False, sort_keys=True)
        counted[key] = counted.get(key, 0) + 1
    out["commands"] = counted
    return out


if __name__ == "__main__":
    total = 0
    for name in sys.argv[3:] or [
        n for n in stories.STORIES if n not in ("frozen", "late")
    ]:
        old, new = (trial(b, name) for b in daemon.BINARIES)
        if os.environ.get("SHOW"):
            print(json.dumps(new[os.environ["SHOW"]], ensure_ascii=False, indent=1))
        a, b = old.pop("commands"), new.pop("commands")
        commands = sum(a.values())
        only = [
            sorted(k for k in x for _ in range(x[k] - y.get(k, 0)))
            for x, y in ((a, b), (b, a))
        ]
        found = [
            f
            for f in daemon.differ(old, new)
            if not (f[0].endswith(".complexity") and daemon.near(*f[1:]))
        ] + ([("commands", x, y) for x, y in itertools.zip_longest(*only)])
        total += len(found)
        phases = [
            e["data"].get("phase") for e in old["events"] if e["kind"] == "solver"
        ]
        print(
            f"{name:<15} exit {old['exit']}, {len(old['splash']):3} Splash requests, {commands:3} commands, {len(found)} differences: {' '.join(map(str, phases))}"
        )
        if old["error"]:
            print("  reference said", old["error"][:400])
        for path, a, b in found[:10]:
            daemon.explain(path, a, b)
    sys.exit(total > 0)
