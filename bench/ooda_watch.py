"""soryu --mode ooda の標準出力をローカルの監視画面に配信する。"""

import argparse
import json
import re
import sys
import webbrowser
from collections import deque
from contextlib import suppress
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from subprocess import SubprocessError
from threading import Lock, Thread

COUNTS = {
    "seq",
    "elapsed_ms",
    "session",
    "turn",
    "version",
    "messages",
    "segments",
    "checks",
    "pending",
    "shared_messages",
    "shared_segments",
    "tokens",
}
CHOICES = {
    "type": ["ooda"],
    "role": ["main", "primary", "branch", "review", "plan", "worker", "arena"],
    "phase": ["observe", "orient", "decide", "act", "context", "result"],
    "action": [
        "start",
        "resume",
        "fork",
        "isolate",
        "prepare",
        "infer",
        "tools",
        "answer",
        "recheck",
        "yield",
        "verify",
        "commit",
        "publish",
        "hold",
        "finish",
    ],
    "context": [
        "initial",
        "resumed",
        "shared",
        "rebuilt",
        "isolated",
        "mismatch",
        "unknown",
    ],
    "status": [None, "complete", "partial", "blocked", "error"],
}
FIELDS = COUNTS | CHOICES.keys() | {"parent", "verified"}
LINE_LIMIT = 4096
MAX_ID = 2**53 - 1


def parse_event(line):
    if not isinstance(line, (bytes, str)) or len(line) > LINE_LIMIT:
        return None
    try:
        # Why: Keep object pairs until validation so duplicate keys cannot hide data.
        pairs = json.loads(line, object_pairs_hook=tuple)
    except (TypeError, ValueError, RecursionError):
        return None
    if not isinstance(pairs, tuple) or len(pairs) != len(FIELDS):
        return None
    row = dict(pairs)
    if row.keys() != FIELDS or type(row["verified"]) is not bool:
        return None
    if any(row[key] not in choices for key, choices in CHOICES.items()):
        return None
    if any(type(row[key]) is not int or not 0 <= row[key] <= MAX_ID for key in COUNTS):
        return None
    parent = row["parent"]
    if parent is not None and (type(parent) is not int or not 1 <= parent <= MAX_ID):
        return None
    if row["seq"] and row["session"]:
        return row
    return None


def source_lines(lines):
    try:
        yield from lines
    except (OSError, ValueError, RuntimeError, SubprocessError):
        yield b""


class Trace:
    def __init__(self, lines, demo):
        self.events = deque(maxlen=1024)
        self.cursor = self.rejected = 0
        self.done = False
        self.demo = demo
        self.lock = Lock()
        self.reader = Thread(target=self.consume, args=(lines,), daemon=True)
        if not demo:
            self.reader.start()

    def consume(self, lines):
        try:
            for event in map(parse_event, source_lines(lines)):
                with self.lock:
                    if event is None:
                        self.rejected += 1
                    else:
                        self.events.append(event)
                        self.cursor += 1
        finally:
            with self.lock:
                self.done = True

    def poll(self, after):
        with self.lock:
            if self.reader.ident is None:
                self.reader.start()
            oldest = self.cursor - len(self.events)
            return {
                "cursor": self.cursor,
                "events": list(self.events)[max(0, after - oldest) :],
                "dropped": max(0, oldest - after),
                "rejected": self.rejected,
                "done": self.done,
                "demo": self.demo,
            }


def serve(lines, *, port=0, demo=False, open_browser=False):
    page = Path(__file__).with_suffix(".html").read_bytes()
    trace = Trace(lines, demo)

    class Handler(BaseHTTPRequestHandler):
        def handle(self):
            with suppress(ConnectionError):
                super().handle()

        def log_message(self, *args):
            pass

        def send_error(self, code, *args, **kwargs):
            super().send_error(code)

        def do_GET(self):
            if (
                self.headers.get("Host") != host
                or self.headers.get("Origin", origin) != origin
                or self.headers.get("Sec-Fetch-Site", "none")
                not in ("none", "same-origin")
            ):
                self.send_error(403)
                return
            if self.path == "/":
                body = page
                mime = "text/html; charset=utf-8"
            elif match := re.fullmatch(
                r"/api/trace(?:\?after=([0-9]{1,20}))?", self.path
            ):
                body = json.dumps(trace.poll(int(match[1] or 0))).encode()
                mime = "application/json"
            else:
                self.send_error(404)
                return

            self.send_response(200)
            self.send_header("Content-Type", mime)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Cache-Control", "no-store")
            self.send_header("X-Content-Type-Options", "nosniff")
            self.send_header(
                "Content-Security-Policy",
                "default-src 'none'; connect-src 'self'; script-src 'unsafe-inline'; "
                "style-src 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'",
            )
            self.end_headers()
            self.wfile.write(body)

    with ThreadingHTTPServer(("127.0.0.1", port), Handler) as server:
        host = f"127.0.0.1:{server.server_port}"
        origin = f"http://{host}"
        print(origin + "/", file=sys.stderr, flush=True)
        if open_browser:
            webbrowser.open(origin + "/")
        try:
            server.serve_forever()
        except KeyboardInterrupt:
            pass


def stdin_lines():
    # Why: A blocked reader must not hold stdin's buffer lock during Ctrl-C.
    with open(sys.stdin.fileno(), "rb", closefd=False) as lines:
        while line := lines.readline(LINE_LIMIT + 1):
            if len(line) > LINE_LIMIT:
                while line and not line.endswith(b"\n"):
                    line = lines.readline(LINE_LIMIT + 1)
                yield b""
            else:
                yield line


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--port", type=int, default=0, help="待受ポート（既定は自動割り当て）"
    )
    parser.add_argument("--open", action="store_true", help="ブラウザーで開く")
    parser.add_argument(
        "--demo", action="store_true", help="隔離した soryu と模擬推論で2つの依頼を実行"
    )
    parser.add_argument(
        "--bin",
        type=Path,
        default=Path(__file__).resolve().parents[1] / "target/debug/soryu",
        help="デモで起動する soryu",
    )
    args = parser.parse_args()
    if not 0 <= args.port <= 65535:
        parser.error("ポート番号は 0 から 65535 までです")
    try:
        if args.demo:
            if __package__:
                from .ooda_demo import demonstration
            else:
                from ooda_demo import demonstration

            if not args.bin.is_file():
                parser.error(
                    "cargo build --locked --bin soryu を実行するか --bin を指定してください"
                )
            with demonstration(args.bin) as lines:
                serve(lines, port=args.port, demo=True, open_browser=args.open)
        else:
            serve(stdin_lines(), port=args.port, open_browser=args.open)
    except RuntimeError as exc:
        parser.error(str(exc))
    except OSError:
        parser.error("監視画面を起動できません。HTML とポートを確認してください")
