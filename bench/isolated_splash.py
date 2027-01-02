"""GPU 排他を保持して隔離 Splash と検証コマンドを順に起動する。"""

import argparse
import json
import os
import signal
import stat
import subprocess
import sys
import tempfile
import time
from datetime import UTC, datetime
from pathlib import Path

if __package__:
    from .practical import DEFAULT_EFFORT, HUB, call
else:
    from practical import DEFAULT_EFFORT, HUB, call


def command(context, memory, sock, models, cache_dir=None):
    binary = Path.home() / "opt/splash-1.9.3-muse-affine/splash"
    argv = [
        str(binary),
        "serve",
        "--host",
        "unix:" + sock,
        "--model",
        "local/Muse-Glimmer-1.5-30B-Mixed",
        "--model-dir",
        str(models / "muse-glimmer-1.5-mixed"),
        "--draft-model",
        str(models / "muse-glimmer-1.5-assistant"),
        "--served-model-name",
        "glimmer_1_5",
        "--announce-served-name",
        "--no-webui",
        "--offline",
        "--language-only",
        "--max-context",
        str(context),
        "--max-memory",
        memory,
        "--max-concurrent-requests",
        "1",
        "--max-cache-disk",
        "auto" if cache_dir is not None else "0",
        "--kv-format",
        "bf16",
        "--disable-ane",
        "--activations",
        "bf16",
        "--lora",
        str(models / "muse-glimmer-1.5-thinkingless"),
        "--verify-rows",
        "all",
        "--default-reasoning-effort",
        DEFAULT_EFFORT,
        "--sampling-default",
        "temperature=0",
        "--sampling-default",
        "top_k=0",
        "--sampling-default",
        "top_p=1",
    ]
    if cache_dir is not None:
        argv.extend(["--persistent-cache", "--cache-dir", str(cache_dir)])
    return argv


def check_cache_dir(parser, cache_dir):
    # Splash creates it with 0700 and excludes it from Time Machine; creating it early would break that exclusion.
    if cache_dir is None:
        return
    try:
        info = os.lstat(cache_dir)
    except FileNotFoundError:
        return
    if (
        not stat.S_ISDIR(info.st_mode)
        or info.st_uid != os.getuid()
        or info.st_mode & 0o077 != 0
    ):
        parser.error(
            f"キャッシュディレクトリ {cache_dir} は 0700 の本物のディレクトリでなければ起動できません"
        )


def stop(child, deadline):
    if child is None:
        return
    try:
        remaining = deadline - time.monotonic()
        if remaining > 0:
            os.killpg(child.pid, signal.SIGTERM)
            try:
                child.wait(min(20, remaining))
            except subprocess.TimeoutExpired:
                pass
        os.killpg(child.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    child.wait()


def rss_kib(group):
    rows = subprocess.check_output(["ps", "-axo", "pgid=,rss="], text=True)
    return sum(
        int(rss) for pg, rss in map(str.split, rows.splitlines()) if int(pg) == group
    )


def run(args, fd, hold_deadline):
    models = Path.home() / "models"
    env = dict(
        os.environ,
        HOME=str(models / "muse-glimmer-home"),
        SPLASH_MUSE_DRAFT_MAP=str(models / "muse-glimmer-1.5-mixed/draft.ids"),
    )
    env.pop("LLM_HUB_KEY", None)
    env.pop("SORYU_TOKEN", None)
    server = subprocess.Popen(
        command(args.context, args.max_memory, args.socket, models, args.cache_dir),
        env=env,
        stdout=sys.stderr,
        start_new_session=True,
        pass_fds=(fd,),
    )
    check = None
    peak = 0
    try:
        deadline = min(time.monotonic() + 240, hold_deadline)
        while server.poll() is None and time.monotonic() < deadline:
            peak = max(peak, rss_kib(server.pid))
            try:
                timeout = max(0.001, min(5, deadline - time.monotonic()))
                status = call(args, "/status", timeout=timeout)
                if status.get("ready") and status.get("capabilities", {}).get(
                    "max_context_tokens"
                ):
                    break
            except (OSError, ValueError):
                pass
            time.sleep(max(0, min(0.5, deadline - time.monotonic())))
        else:
            raise RuntimeError("Splash の起動失敗または時間切れ")
        if status["capabilities"]["max_context_tokens"] != args.context:
            raise RuntimeError("指定した文脈長を確保できません")
        if hold_deadline != float("inf"):
            log_gpu("ready", "job", remaining_sec=hold_deadline - time.monotonic())
        budget = status["memory_plan"]["budget"]
        print(
            json.dumps(
                {
                    "hard_budget_bytes": budget["hard_budget_bytes"],
                    "kv_capacity_bytes": budget["kv_capacity_bytes"],
                    "verify_rows": status["verify_rows"],
                    "streamed_experts": status["streamed_experts"],
                }
            ),
            file=sys.stderr,
        )
        check = subprocess.Popen(
            args.check,
            start_new_session=True,
            env=dict(os.environ, SORYU_SPLASH_SOCKET=args.socket),
        )
        while check.poll() is None:
            if server.poll() is not None:
                raise RuntimeError("Splash が停止しました")
            remaining = hold_deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError("ジョブの GPU 占有上限に達しました")
            peak = max(peak, rss_kib(server.pid))
            time.sleep(min(0.5, remaining))
        return check.returncode
    finally:
        try:
            stop(check, hold_deadline)
        finally:
            stop(server, hold_deadline)
        print(
            json.dumps(
                {
                    "context": args.context,
                    "max_memory": args.max_memory,
                    "peak_rss_kib": peak,
                    "splash_exit": server.returncode,
                }
            ),
            file=sys.stderr,
        )


def log_gpu(event, owner, **fields):
    if owner == "soryu" and (attempt := os.environ.get("SORYU_STARTUP_ATTEMPT")):
        fields["attempt"] = attempt
    print(
        json.dumps(
            {
                "timestamp": datetime.now(UTC).isoformat(),
                "gpu": event,
                "owner": owner,
                "pid": os.getpid(),
                **fields,
            }
        ),
        file=sys.stderr,
        flush=True,
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--context", type=int, choices=[65536, 262144, 524288], default=262144
    )
    parser.add_argument("--max-memory", default="auto")
    parser.add_argument(
        "--resident", action="store_true", help="常駐 soryu 用に GPU を確保する"
    )
    parser.add_argument("--wait-gpu-sec", type=int)
    parser.add_argument("--cache-dir", type=Path, default=None)
    parser.add_argument("check", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    minutes = os.environ.get("SORYU_TRIAL_MINUTES")
    if minutes is not None and minutes not in ("15", "30", "60", "120"):
        parser.error("SORYU_TRIAL_MINUTES は 15, 30, 60, 120 から指定してください")
    setup_seconds = 300
    hold_seconds = 1800 if minutes is None else int(minutes) * 60 + setup_seconds
    if args.wait_gpu_sec is None:
        args.wait_gpu_sec = 2400 if args.resident else 3600
    if args.wait_gpu_sec < 0:
        parser.error("--wait-gpu-sec は 0 以上でなければなりません")
    if args.check[:1] == ["--"]:
        args.check.pop(0)
    if not args.check:
        parser.error("-- の後に検証コマンドが必要です")
    check_cache_dir(parser, args.cache_dir)
    sys.path.insert(0, str(HUB / "bench"))
    from gpu_guard import reserve_gpu

    def interrupt(signum, frame):
        raise SystemExit(128 + signum)

    for sig in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, interrupt)
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="soryu-") as directory:
        args.socket = directory + "/s.sock"
        waiting = time.monotonic()
        owner = "soryu" if args.resident else "job"
        acquired = None
        if args.resident:
            print("soryu: gpu-wait", file=sys.stderr, flush=True)
        try:
            with reserve_gpu(args.wait_gpu_sec) as fd:
                acquired = time.monotonic()
                if args.resident:
                    print("soryu: gpu-acquired", file=sys.stderr, flush=True)
                log_gpu(
                    "acquired",
                    owner,
                    wait_sec=acquired - waiting,
                    limit_sec=None if args.resident else hold_seconds,
                )
                deadline = float("inf") if args.resident else acquired + hold_seconds
                return run(args, fd, deadline)
        finally:
            if acquired is None:
                error = sys.exception()
                if isinstance(error, KeyboardInterrupt) or (
                    isinstance(error, SystemExit)
                    and error.code in (128 + signal.SIGTERM, 128 + signal.SIGHUP)
                ):
                    reason = "cancelled"
                elif isinstance(error, RuntimeError) and str(error).startswith(
                    "GPU mutual exclusion violated: "
                ):
                    # Why: Existing gpu_guard releases report lock deadlines as RuntimeError.
                    reason = "contention_timeout"
                else:
                    reason = "guard_error"
                log_gpu(
                    "acquire_failed",
                    owner,
                    reason=reason,
                    wait_sec=time.monotonic() - waiting,
                )
            else:
                log_gpu("released", owner, hold_sec=time.monotonic() - acquired)


if __name__ == "__main__":
    sys.exit(main())
