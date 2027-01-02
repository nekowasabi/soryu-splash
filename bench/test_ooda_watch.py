import json
import select
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from http.client import HTTPConnection
from pathlib import Path
from urllib.parse import urlsplit

START = {
    "type": "ooda",
    "seq": 1,
    "elapsed_ms": 0,
    "session": 1,
    "parent": None,
    "role": "main",
    "turn": 0,
    "version": 1,
    "phase": "context",
    "action": "start",
    "messages": 2,
    "segments": 0,
    "checks": 0,
    "pending": 0,
    "verified": False,
    "context": "initial",
    "shared_messages": 0,
    "shared_segments": 0,
    "tokens": 0,
    "status": None,
}


def encode(row):
    return json.dumps(row).encode() + b"\n"


class WatchTest(unittest.TestCase):
    def launch(self, *command):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        server = Path(folder.name) / "ooda_watch.py"
        shutil.copyfile(Path(__file__).with_name(server.name), server)
        server.with_suffix(".html").write_bytes(b"<html>test</html>")
        self.child = subprocess.Popen(
            [sys.executable, "-B", *(command or (server.name, "--port", "0"))],
            cwd=folder.name,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        self.addCleanup(self.stop)
        self.assertTrue(select.select([self.child.stderr], [], [], 5)[0])
        url = self.child.stderr.readline().decode().strip()
        self.assertRegex(url, r"^http://127\.0\.0\.1:[0-9]+/$")
        self.port = urlsplit(url).port
        return Path(folder.name)

    def stop(self):
        with self.child as proc:
            if proc.poll() is None:
                proc.send_signal(signal.SIGINT)
            try:
                self.assertEqual(proc.wait(timeout=5), 0)
            except subprocess.TimeoutExpired:
                proc.kill()
                raise
            self.assertEqual(proc.stdout.read(), b"")
            self.assertEqual(proc.stderr.read(), b"")

    def get(self, path, status=200, **headers):
        client = HTTPConnection("127.0.0.1", self.port, timeout=3)
        try:
            client.request("GET", path, headers=headers)
            with client.getresponse() as response:
                self.assertEqual(response.status, status)
                if status == 200:
                    self.assertEqual(response.getheader("Cache-Control"), "no-store")
                return response.read()
        finally:
            client.close()

    def poll(self, after=0, **expected):
        deadline = time.monotonic() + 5
        while True:
            result = json.loads(self.get(f"/api/trace?after={after}"))
            if expected.items() <= result.items():
                return result
            if time.monotonic() >= deadline:
                self.fail(f"expected {expected}, received cursor {result['cursor']}")
            time.sleep(0.01)

    def test_live_updates_and_request_reset(self):
        self.launch()
        self.assertEqual(self.get("/"), b"<html>test</html>")
        self.assertEqual(
            self.poll(),
            {
                "cursor": 0,
                "events": [],
                "rejected": 0,
                "dropped": 0,
                "done": False,
                "demo": False,
            },
        )
        self.child.stdin.write(encode(START))
        self.child.stdin.flush()
        self.assertEqual(self.poll(cursor=1, done=False)["events"], [START])

        fork = dict(
            START,
            seq=2,
            parent=1,
            session=2,
            role="branch",
            context="shared",
            action="fork",
            shared_messages=2,
        )
        self.child.stdin.write(encode(fork) + encode(START))
        self.child.stdin.close()
        result = self.poll(after=1, done=True)
        self.assertEqual(result["cursor"], 3)
        self.assertEqual(result["events"], [fork, START])
        self.assertEqual(self.poll(after=3)["events"], [])
        self.assertEqual(self.poll()["events"], [START, fork, START])

    def test_private_or_malformed_rows_are_counted_only(self):
        self.launch()
        self.poll()
        invalid = [
            b"secret\n",
            b" " * 16000 + encode(START),
            b"\xff\n",
            b"[]\n",
            b'{"type":"answer","text":"secret"}\n',
            b'{"role":"secret",' + encode(START)[1:],
            encode(dict(START, prompt="secret")),
            encode({key: value for key, value in START.items() if key != "tokens"}),
        ]
        for key in ("type", "role", "phase", "action", "context", "status", "tokens"):
            invalid.append(encode(dict(START, **{key: "secret"})))
        for change in (
            {"role": ["secret"]},
            {"verified": 1},
            {"checks": False},
            {"session": 0},
            {"seq": 0},
            {"parent": True},
            {"parent": 0},
            {"messages": -1},
            {"turn": 1.0},
            {"turn": 2**55},
        ):
            invalid.append(encode(START | change))
        self.child.stdin.write(b"".join(invalid) + encode(START))
        self.child.stdin.close()
        data = self.poll(done=True)
        self.assertEqual(data["rejected"], len(invalid))
        self.assertEqual(data["cursor"], 1)
        self.assertEqual(data["events"], [START])
        self.assertNotIn("secret", json.dumps(data))

    def test_rolling_window_and_reconnect(self):
        self.launch()
        payload = b"".join(encode(dict(START, seq=seq)) for seq in range(1, 1028))

        def write_without_viewer():
            self.child.stdin.write(payload)
            self.child.stdin.close()

        sender = threading.Thread(target=write_without_viewer, daemon=True)
        sender.start()
        sender.join(3)
        self.assertFalse(sender.is_alive(), "a late viewer must not block soryu")
        data = self.poll(done=True)
        self.assertEqual((data["cursor"], data["dropped"]), (1027, 3))
        self.assertEqual([e["seq"] for e in data["events"]], list(range(4, 1028)))
        self.assertEqual(self.poll(after=2)["dropped"], 1)
        tail = self.poll(after=1026)
        self.assertEqual(tail["dropped"], 0)
        self.assertEqual(tail["events"], [dict(START, seq=1027)])

    def test_only_local_page_and_trace_are_served(self):
        self.launch()
        for headers in (
            {"Origin": "https://example.invalid"},
            {"Host": "example.invalid"},
            {"Sec-Fetch-Site": "cross-site"},
        ):
            self.get("/api/trace?after=0", 403, **headers)
        self.assertNotIn(b"secret", self.get("/api/trace?after=secret", 404))
        self.get("/ooda_watch.py", 404)
        self.get("/api/trace?after=-1", 404)
        self.poll()
        self.child.stdin.write(encode(START))
        self.child.stdin.flush()
        self.poll(cursor=1)

    def test_first_trace_starts_demo_and_hides_source_errors(self):
        folder = self.launch(
            "-c",
            """
import webbrowser
from pathlib import Path
from ooda_watch import serve

class Source:
    def __iter__(self):
        Path("started").touch()
        raise RuntimeError("secret")

webbrowser.open = lambda url: Path("opened").write_text(url)
serve(Source(), demo=True, open_browser=True)
""",
        )
        self.get("/")
        self.get("/api/trace", 403, Origin="https://example.invalid")
        self.assertFalse((folder / "started").exists())
        self.assertEqual(
            (folder / "opened").read_text(), f"http://127.0.0.1:{self.port}/"
        )
        data = self.poll(done=True)
        self.assertTrue((folder / "started").exists())
        self.assertTrue(data["demo"])
        self.assertEqual(data["rejected"], 1)
        self.assertEqual(data["events"], [])
