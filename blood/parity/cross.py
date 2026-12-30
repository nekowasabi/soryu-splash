"""Starts a session with one binary and resumes it with the other, on the same home. Both start their
own server, so this also shows what a command inherits from the whole chain of processes.

usage: cross.py REFERENCE CANDIDATE
"""

import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading

import daemon

ID = "0d3b1f8e-1111-4222-8333-444455556666"
SIGNALS = "for s in HUP INT TERM PIPE; do bash -c 'kill -'$s' $$; echo survived '$s; echo \"$s $?\"; done; sleep 5 & kill -TERM $!; wait $!; echo wait $?; seq 1 3000"


def run(first, second):
    top = os.path.realpath(tempfile.mkdtemp(prefix="sx", dir="/tmp"))
    work = os.path.join(top, "repo")
    os.mkdir(work)
    os.mkdir(os.path.join(top, "tmp"))
    splash = daemon.Splash(os.path.join(top, "splash"))
    threading.Thread(target=splash.serve_forever, args=(0.02,), daemon=True).start()
    env = {k: v for k, v in os.environ.items() if not k.startswith("SORYU_")}
    env.update(
        HOME=top,
        TMPDIR=os.path.join(top, "tmp"),
        SORYU_HOME=os.path.join(top, "state"),
        SORYU_SPLASH_SOCKET=splash.server_address,
    )
    out = []

    def cli(binary, *args):
        r = subprocess.run(
            [binary] + list(args),
            cwd=work,
            env=env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            timeout=60,
            check=False,
        )
        out.append((args, r.returncode, r.stdout.decode()))

    splash.script = [
        daemon.call(("bash", {"command": SIGNALS})),
        daemon.say("first done"),
        daemon.call(
            ("mem_read", {"id": 1, "offset": 0}), ("bash", {"command": "echo again"})
        ),
        daemon.say("second done"),
        daemon.say("third done"),
    ]
    try:
        cli(first, "--session-id", ID, "-p", "one")
        cli(first, "stop")
        cli(second, "--resume", ID, "-p", "two")
        cli(second, "stop")
        cli(first, "--resume", ID, "--mode", "json", "-p", "three")
        cli(first, "stop")
    finally:
        splash.shutdown()
    text = json.dumps([out, splash.seen], ensure_ascii=False, sort_keys=True).replace(
        top, "TOP"
    )
    shutil.rmtree(top)
    text = re.sub(
        r'\\"(elapsed|wall|duration|total|wait|queue)[a-z_]*\\": ?[0-9.e-]+',
        "TIME",
        text,
    )
    text = re.sub(r"line 1: \d+ ", "line 1: PID ", text)
    # The salt comes from a random secret of the home, but one session keeps one salt.
    salts = []

    def number(m):
        if m.group() not in salts:
            salts.append(m.group())
        return f"SALT{salts.index(m.group())}"

    return json.loads(re.sub(r"\b[0-9a-f]{64}\b", number, text))


if __name__ == "__main__":
    rust, blood = daemon.BINARIES
    want = run(rust, rust)
    first = json.dumps(want[1])
    print(
        "signals:",
        re.findall(r"(?:HUP|INT|TERM|PIPE|wait) \d+", first)[:5],
        "survived" in re.sub("echo survived", "", first),
    )
    print("salts:", sorted(set(re.findall(r"SALT\d+", first))))
    bad = 0
    for name, pair in (
        ("reference then candidate", (rust, blood)),
        ("candidate then reference", (blood, rust)),
        ("candidate alone", (blood, blood)),
    ):
        got = run(*pair)
        diffs = [
            (i, a, b)
            for part in (0, 1)
            for i, (a, b) in enumerate(zip(want[part], got[part]))
            if a != b
        ]
        diffs += (
            []
            if len(want[1]) == len(got[1])
            else [("requests", len(want[1]), len(got[1]))]
        )
        print(f"{name:<26} {len(diffs)} differences, exits {[o[1] for o in got[0]]}")
        for i, a, b in diffs[:4]:
            a, b = json.dumps(a, ensure_ascii=False), json.dumps(b, ensure_ascii=False)
            at = next((k for k, (x, y) in enumerate(zip(a, b)) if x != y), 0)
            print(
                "  ",
                i,
                "-",
                a[max(0, at - 80) : at + 160],
                "\n      +",
                b[max(0, at - 80) : at + 160],
            )
        bad += len(diffs)
    sys.exit(bad > 0)
