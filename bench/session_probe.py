"""隔離 Splash と Rust デーモンで作業ツリーの複製・並行実行・再開を検査する。"""

import concurrent.futures
import json
import os
import pty
import statistics
import subprocess
import sys
import tempfile
import time
import uuid
from pathlib import Path

from practical import UnixConnection

ROOT = Path(__file__).resolve().parents[1]
BIN = ROOT / "target/release/soryu"


def git(work, *args):
    return subprocess.check_output(["git", "-C", work, *args], text=True).strip()


def setup(root):
    git(root, "init", "-q")
    (root / "calc.py").write_text("def score(x):\n    return 2*x + 1\n")
    git(root, "add", "calc.py")
    git(
        root,
        "-c",
        "user.email=soryu@example.invalid",
        "-c",
        "user.name=soryu",
        "commit",
        "-qm",
        "検証の初期状態",
    )


def invoke(work, prompt, extra=()):
    start = time.monotonic()
    proc = subprocess.Popen(
        [BIN, "--mode", "json", *extra, "-p", prompt],
        cwd=work,
        stdout=subprocess.PIPE,
        text=True,
    )
    events = []
    first = None
    with proc:
        for line in proc.stdout:
            event = json.loads(line)
            if event["type"] in ("text", "usage") and first is None:
                first = time.monotonic() - start
            if event["type"] != "text":
                events.append(event)
    elapsed = time.monotonic() - start
    if proc.returncode or not events or events[-1]["type"] != "result":
        raise RuntimeError(
            (proc.returncode, [e for e in events if e["type"] == "error"][-1:])
        )
    assert events[-1]["data"]["status"] == "complete"
    calls = [e["data"]["usage"] for e in events if e["type"] == "usage"]
    assert calls
    metrics = {
        "session": events[0]["data"]["id"],
        "calls": len(calls),
        "prompt": sum(c["prompt_tokens"] for c in calls),
        "cached": sum(c["prompt_tokens_details"]["cached_tokens"] for c in calls),
        "first_tokens": calls[0]["prompt_tokens"],
        "first_cached": calls[0]["prompt_tokens_details"]["cached_tokens"],
        "first_visible_s": first,
        "wall_s": elapsed,
    }
    metrics["share"] = metrics["cached"] / metrics["prompt"]
    print(json.dumps(metrics), flush=True)
    return events, metrics


def concurrent_jobs(root):
    worktrees = []
    for i in range(4):
        name = f"soryu-job-{i}"
        path = Path(
            git(root, "-c", "wt.basedir=.worktree", "wt", name, "HEAD").splitlines()[-1]
        )
        worktrees.append(path)

    def run(i):
        n = i + 3
        task = f"Write result.py containing exactly one line 'def score(x): return {n} * x + 1'. Verify using bash verify=true with a Python assertion for score(3)=={3 * n + 1}. Do not modify other files. Reply briefly."
        events, stats = invoke(worktrees[i], task)
        assert any(e["type"] == "tool_end" and e["data"]["verified"] for e in events)
        assert (
            worktrees[i] / "result.py"
        ).read_text().strip() == f"def score(x): return {n} * x + 1"
        return stats

    start = time.monotonic()
    with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
        runs = list(pool.map(run, range(4)))
    duration = time.monotonic() - start
    median = statistics.median(r["share"] for r in runs)
    print(
        json.dumps(
            {
                "wall_s": duration,
                "cache_median": median,
                "jobs": len(runs),
                "first_logical": sum(r["first_tokens"] for r in runs),
                "first_uncached": sum(
                    r["first_tokens"] - r["first_cached"] for r in runs
                ),
            }
        ),
        flush=True,
    )
    assert median >= 0.9 and len({r["session"] for r in runs}) == 4


def groups(root):
    (root / "calc.py").write_text("def score(x):\n    return 2*x - 1\n")
    (root / "spec.txt").write_text("score(x) must be 2*x+1 for every integer.\n")

    def state():
        return (
            git(root, "diff", "HEAD"),
            (root / "spec.txt").read_bytes(),
            git(root, "rev-parse", "HEAD"),
        )

    original = state()
    for name, count, prompt in [
        (
            "interrogate",
            2,
            "Check calc.py against spec.txt. Run Python to demonstrate score(0). Do not change files.",
        ),
        (
            "arena",
            1,
            "Write candidate.py containing def score(x): return 2*x+1 and verify score(0)==1 with Python. Keep all existing files intact.",
        ),
    ]:
        events, _ = invoke(root, "/" + name + " " + prompt)
        starts = [e for e in events if e["type"] == "child_start"]
        assert all(e["copy_verified"] for e in starts)
        children = [Path(e["workdir"]) for e in starts]
        finished = [e["status"] for e in events if e["type"] == "child_end"]
        assert len(set(children)) == count and finished == ["complete"] * count, (
            name,
            finished,
        )
        for child in children:
            assert (child / "calc.py").read_bytes() == (root / "calc.py").read_bytes()
            assert (child / "spec.txt").read_bytes() == original[1]
            if name == "arena":
                assert (child / "candidate.py").is_file()
                assert "単一ベンダー" in events[-1]["data"]["text"]
        assert state() == original and not (root / "candidate.py").exists()
        if name == "arena":
            fork = next(
                e["data"]
                for e in events
                if e["type"] == "solver" and e["data"]["phase"] == "falsifier_usage"
            )
            first_input = [fork["v0_tokens"]]
            first_cached = [fork["cached_tokens"]]
        else:
            firsts = [
                next(
                    e["data"]["usage"]
                    for e in events
                    if e["type"] == "usage" and e["id"] == child["id"]
                )
                for child in starts
            ]
            first_input = [c["prompt_tokens"] for c in firsts]
            first_cached = [c["prompt_tokens_details"]["cached_tokens"] for c in firsts]
        assert all(n > 0 for n in first_cached)
        print(
            json.dumps(
                {
                    "group": name,
                    "first_input": first_input,
                    "first_cached": first_cached,
                    "copied": count,
                    "complete": len(finished),
                    "parent_unchanged": True,
                    "checked_before_and_after": True,
                }
            ),
            flush=True,
        )


def api(path, data, token=None):
    c = UnixConnection(os.environ["SORYU_SOCKET"], 60)
    try:
        c.request(
            "POST" if data is not None else "GET",
            path,
            json.dumps(data) if data is not None else None,
            {
                "Authorization": "Bearer " + (token or os.environ["SORYU_TOKEN"]),
                "Content-Type": "application/json",
            },
        )
        with c.getresponse() as resp:
            return resp.status, json.load(resp)
    finally:
        c.close()


def session(root):
    events, metrics = invoke(
        root, "Remember the identifier ORCHID-72. Reply with OK and do not call tools."
    )
    sid = metrics["session"]
    path = f"/v1/sessions/{sid}"
    assert api(path, None, "not-authorized")[0] == 401
    assert api("/v1/sessions", {"workdir": "/"})[0] == 400
    version = events[-1]["data"]["version"]
    assert api(path + "/fork", {"history_version": version + 1})[0] == 409
    code, fork = api(path + "/fork", {"history_version": version})
    assert code == 201 and fork["history_version"] == version
    for p in [fork["id"], sid]:
        follow, _ = invoke(
            root,
            "Return just the remembered identifier without tools.",
            ["--resume", p],
        )
        assert "ORCHID-72" in follow[-1]["data"]["text"]
    code = subprocess.run(
        [BIN, "code-1", "--engine", "pi", "--port", "53100"],
        cwd=root,
        capture_output=True,
        text=True,
        check=True,
    )
    assert json.loads(code.stdout)["status"] == "verified"
    print(
        json.dumps(
            {
                "auth": 401,
                "stale": 409,
                "fork": 201,
                "resume": True,
                "code_1": "verified",
            }
        ),
        flush=True,
    )


def poteto(root):
    events, _ = invoke(
        root,
        "/poteto-mode Use the native task tool to start one worker with run_in_background=true and effort=low. Its only task is to read calc.py and verify score(2) by running Python with bash verify=true. Wait for the task result using task wait=true. Report the result briefly, do not modify files.",
    )
    children = [e for e in events if e["type"] == "child_end"]
    assert len(children) == 1 and children[0]["status"] == "complete"
    assert any(
        e["type"] == "usage"
        and e["id"] == children[0]["id"]
        and e["data"]["effort"] == "low"
        for e in events
    )
    calls = [
        e for e in events if e["type"] == "tool_start" and e["data"]["name"] == "task"
    ]
    assert len(calls) >= 2
    print(
        json.dumps(
            {
                "skill": "poteto-mode",
                "child": "complete",
                "effort": "low",
                "task_calls": len(calls),
            }
        ),
        flush=True,
    )


def interactive(root):
    master, slave = pty.openpty()
    try:
        with subprocess.Popen(
            [BIN],
            cwd=root,
            stdin=slave,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        ) as cli:
            os.write(master, b"Reply only with HELLO without using tools.\n/exit\n")
            try:
                output, err = cli.communicate(timeout=120)
            except subprocess.TimeoutExpired:
                cli.kill()
                raise
            assert cli.returncode == 0 and "HELLO" in output and "--resume" in err
        print(json.dumps({"interactive": True, "exit": cli.returncode}), flush=True)
    finally:
        os.close(master)
        os.close(slave)


def main():
    if not os.environ.get("SORYU_SPLASH_SOCKET"):
        raise SystemExit("隔離 Splash が必要です")
    with tempfile.TemporaryDirectory(dir="/tmp") as d:
        root = Path(d).resolve() / "work"
        root.mkdir()
        setup(root)
        os.environ.update(
            SORYU_HOME=str(root.parent / "state"),
            SORYU_SOCKET=str(root.parent / "api.sock"),
            SORYU_TOKEN=uuid.uuid4().hex,
        )
        server = subprocess.Popen([BIN, "serve", "--root", root])
        try:
            for _ in range(300):
                if server.poll() is not None:
                    raise RuntimeError("soryu の起動失敗")
                if Path(os.environ["SORYU_SOCKET"]).is_socket():
                    break
                time.sleep(0.05)
            for mode in sys.argv[1:] or ["concurrent", "groups", "session"]:
                if mode == "practical":
                    subprocess.run(
                        [
                            sys.executable,
                            "-B",
                            ROOT / "bench/practical.py",
                            "--socket",
                            os.environ["SORYU_SOCKET"],
                            "--effort",
                            "low",
                            "--stream",
                        ],
                        check=True,
                    )
                else:
                    {
                        "poteto": poteto,
                        "interactive": interactive,
                        "groups": groups,
                        "concurrent": concurrent_jobs,
                        "session": session,
                    }[mode](root)
        finally:
            server.terminate()
            try:
                server.wait(10)
            except subprocess.TimeoutExpired:
                server.kill()
                server.wait()


if __name__ == "__main__":
    main()
