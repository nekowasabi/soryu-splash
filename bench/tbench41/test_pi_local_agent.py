"""Offline: real pi and the real relay, a fake upstream, a temp dir as the container."""

import asyncio
import json
import os
import subprocess
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from types import SimpleNamespace

# Why: the relay prefers this over the real key file, so tests never read the hub key.
os.environ["LLM_HUB_KEY"] = "test-key"

import pi_local_agent as target


def call(name, **arguments):
    return {"tool": name, "arguments": arguments}


class Upstream(ThreadingHTTPServer):
    def __init__(self, script):
        self.script, self.seen, self.dropped = list(script), [], threading.Event()
        super().__init__(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.serve_forever, daemon=True).start()


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.seen.append(body)
        step = self.server.script.pop(0) if self.server.script else "done"
        if step == "hang":
            self.connection.settimeout(30)
            if self.connection.recv(1) == b"":
                self.server.dropped.set()
            return
        message, finish = {"content": step}, "stop"
        if isinstance(step, dict):
            function = {
                "name": step["tool"],
                "arguments": json.dumps(step["arguments"]),
            }
            message = {
                "content": None,
                "tool_calls": [{"id": "c1", "function": function}],
            }
            finish = "tool_calls"
        data = json.dumps(
            {
                "choices": [{"message": message, "finish_reason": finish}],
                "usage": {"prompt_tokens": 100, "completion_tokens": 7},
            }
        ).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


class Container:
    """Runs each command with cwd in a temp dir and records it."""

    def __init__(self, root):
        self.root, self.commands = root, []

    async def exec(self, command, **_):
        self.commands.append(command)
        proc = await asyncio.create_subprocess_exec(
            "bash", "-c", command, cwd=self.root, stdout=-1, stderr=-1
        )
        out, err = await proc.communicate()
        return SimpleNamespace(
            stdout=out.decode(errors="replace"),
            stderr=err.decode(errors="replace"),
            return_code=proc.returncode,
        )


class AgentTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve() / "app"
        self.logs = Path(temp.name).resolve() / "logs"
        self.root.mkdir()
        self.logs.mkdir()

    def drive(self, script, timeout=60):
        self.upstream = Upstream(script)
        self.addCleanup(self.upstream.shutdown)
        target.PORT = self.upstream.server_port
        self.box = Container(self.root)
        self.context = SimpleNamespace()
        agent = target.PiLocalAgent(logs_dir=self.logs)

        async def go():
            await agent.setup(self.box)
            await asyncio.wait_for(
                agent.run("do the task", self.box, self.context), timeout
            )

        asyncio.run(go())

    def results(self):
        return [
            m["content"]
            for m in self.upstream.seen[-1]["messages"]
            if m["role"] == "tool"
        ]

    def test_all_four_tools_act_in_the_container(self):
        text = "a'b\n" + "x" * 150_000 + "\n"
        self.drive(
            [
                call("write", path="sub/new.txt", content=text),
                call(
                    "edit",
                    path="sub/new.txt",
                    edits=[{"oldText": "a'b", "newText": "c d"}],
                ),
                call(
                    "bash",
                    command="pwd; head -c 3 sub/new.txt; echo; sleep 30 & echo bg; exit 3",
                ),
                call("read", path=str(self.root / "missing.txt")),
                "finished",
            ]
        )
        self.assertEqual(
            (self.root / "sub/new.txt").read_text(), text.replace("a'b", "c d")
        )
        results = [str(r) for r in self.results()]
        self.assertIn(str(self.root), results[2])
        self.assertIn("c d", results[2])
        self.assertIn("bg", results[2])
        self.assertIn("3", results[2])
        self.assertIn("ENOENT", results[3])
        first = self.upstream.seen[0]
        self.assertEqual(
            sorted(t["function"]["name"] for t in first["tools"]),
            ["bash", "edit", "read", "write"],
        )
        system = str(first["messages"][0]["content"])
        self.assertIn(str(self.root), system)
        self.assertNotIn("/private/tmp/tmp", system)
        self.assertEqual(first["model"], "muse-glimmer")
        # soryu's own default level: this suite must notice if the measured effort changes
        self.assertEqual(
            (
                first["reasoning_effort"],
                first["max_tokens"],
                first["thinking_token_budget"],
            ),
            ("medium", 32768, 6000),
        )
        self.assertEqual(
            (self.context.n_input_tokens, self.context.n_output_tokens), (500, 35)
        )
        rows = (self.logs / "requests.jsonl").read_text().splitlines()
        self.assertEqual([json.loads(r)["max_tokens"] for r in rows], [32768] * 5)
        self.assertEqual(self.context.metadata["requests"], 5)
        self.assertEqual(self.context.metadata["pi_exit"], 0)

    def test_timeout_is_reported_to_the_model(self):
        start = time.monotonic()
        self.drive([call("bash", command="sleep 60", timeout=1), "ok"])
        self.assertLess(time.monotonic() - start, 40)
        self.assertIn("timed out", str(self.results()[0]))

    def test_cancel_drops_the_request_and_kills_pi(self):
        with self.assertRaises(TimeoutError):
            self.drive(["hang"], timeout=8)
        self.assertTrue(self.upstream.dropped.wait(5))
        time.sleep(1)
        self.assertEqual(len(self.upstream.seen), 1)
        self.assertEqual(self.context.metadata["request_errors"], 1)
        left = subprocess.run(
            ["pgrep", "-f", "remote_tools.ts"],
            check=False,
            capture_output=True,
            text=True,
        )
        self.assertEqual(left.stdout, "")

    def test_cancel_during_a_tool_call_returns(self):
        start = time.monotonic()
        with self.assertRaises(TimeoutError):
            self.drive([call("bash", command="sleep 25")], timeout=8)
        self.assertLess(time.monotonic() - start, 20)
        self.assertEqual(len(self.upstream.seen), 1)

    def test_without_the_extension_pi_has_no_tools(self):
        original = target.headless

        def bare(extension):
            extension.write_text("export default function () {}")
            return original(extension)

        target.headless = bare
        self.addCleanup(setattr, target, "headless", original)
        self.drive(["finished"])
        self.assertFalse(self.upstream.seen[0].get("tools"))


if __name__ == "__main__":
    unittest.main()
