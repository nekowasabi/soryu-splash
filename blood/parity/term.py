"""Compares how the client ends when it is told to stop while the model is still thinking.

usage: term.py REFERENCE CANDIDATE
"""

import os
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time

import daemon


def run(binary, sig):
    top = os.path.realpath(tempfile.mkdtemp(prefix="sx", dir="/tmp"))
    work = os.path.join(top, "repo")
    os.mkdir(work)
    splash = daemon.Splash(os.path.join(top, "splash"))
    splash.pause, splash.script = threading.Event(), ["hang"]
    threading.Thread(target=splash.serve_forever, args=(0.02,), daemon=True).start()
    env = {k: v for k, v in os.environ.items() if not k.startswith("SORYU_")}
    env.update(
        HOME=top,
        SORYU_HOME=os.path.join(top, "state"),
        SORYU_SPLASH_SOCKET=splash.server_address,
    )
    p = subprocess.Popen(
        [binary, "-p", "one"],
        cwd=work,
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    while len(splash.seen) < 2 and p.poll() is None:
        time.sleep(0.01)
    time.sleep(0.2)
    assert p.poll() is None, p.stderr.read().decode()
    p.send_signal(sig)
    out, _ = p.communicate(timeout=20)
    splash.pause.set()
    subprocess.run(
        [binary, "stop"],
        cwd=work,
        env=env,
        capture_output=True,
        timeout=30,
        check=False,
    )
    splash.shutdown()
    shutil.rmtree(top, ignore_errors=True)
    return p.returncode, out


bad = 0
for sig in (signal.SIGINT, signal.SIGTERM):
    a, b = (run(x, sig) for x in daemon.BINARIES)
    print(sig.name, a, b)
    bad += a != b
sys.exit(bad)
