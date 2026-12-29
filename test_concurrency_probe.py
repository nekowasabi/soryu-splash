import argparse
import io
import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from bench import concurrency_probe as probe
from bench import isolated_splash, practical


class ProbeTest(unittest.TestCase):
    def test_launch(self):
        argv = isolated_splash.command(
            262144, "auto", "/tmp/isolated.sock", Path("/models")
        )
        self.assertEqual(
            Path(argv[0]), Path.home() / "opt/splash-1.9.3-muse-affine/splash"
        )
        for flag, value in {
            "--host": "unix:/tmp/isolated.sock",
            "--max-context": "262144",
            "--max-memory": "auto",
            "--max-concurrent-requests": "1",
            "--max-cache-disk": "0",
            "--kv-format": "bf16",
            "--verify-rows": "all",
            "--served-model-name": "glimmer_1_5",
        }.items():
            self.assertEqual(argv[argv.index(flag) + 1], value)
        self.assertIn("--disable-ane", argv)
        self.assertNotIn("--port", argv)

    def test_destination(self):
        with patch("sys.stderr", io.StringIO()):
            for flags in (
                [],
                ["--port", "5800"],
                ["--port", "8080"],
                ["--port", "0"],
                ["--port", "65536"],
                ["--socket", ""],
                ["--socket", "/tmp/test", "--cache-salt", ""],
                ["--port", "5543", "--budget", "17000"],
                ["--socket", "/tmp/x", "--port", "12345"],
            ):
                with self.subTest(flags=flags), self.assertRaises(SystemExit):
                    practical.options(flags)
        self.assertEqual(practical.options(["--port", "52347"]).port, 52347)

    def test_options(self):
        args = practical.options(
            [
                "--socket",
                "/tmp/x",
                "--effort",
                "high",
                "--stream",
                "--cache-salt",
                "group",
            ]
        )
        req = practical.request(args, "example")
        self.assertEqual(req["model"], "glimmer_1_5")
        self.assertEqual(req["reasoning_effort"], "high")
        self.assertEqual(req["max_tokens"], 16384)
        self.assertEqual(req["thinking_token_budget"], 12288)
        short = practical.options(["--port", "52347", "--max-tokens", "32"])
        self.assertNotIn("thinking_token_budget", practical.request(short, "hi"))
        self.assertEqual(req["cache_salt"], "group")
        self.assertTrue(req["stream_options"]["include_usage"])
        args = practical.options(["--port", "55555"])
        self.assertNotEqual(
            practical.request(args, "a")["cache_salt"],
            practical.request(args, "a")["cache_salt"],
        )

    def test_drain(self):
        events = [
            {"choices": [{"delta": {"content": "a"}}]},
            {
                "choices": [{"delta": {"content": "b"}, "finish_reason": "stop"}],
                "timings": {"prompt_ms": 12},
            },
            {"choices": [], "usage": {"prompt_tokens": 7}},
        ]
        lines = [
            b": keepalive\n",
            *(b"data: " + json.dumps(e).encode() + b"\n" for e in events),
        ]
        result = practical.collect([*lines, b"data: [DONE]\n"])
        self.assertEqual(result["choices"][0]["message"]["content"], "ab")
        self.assertEqual(result["usage"]["prompt_tokens"], 7)
        self.assertEqual(result["timings"]["prompt_ms"], 12)
        for bad in (lines, [b'data: {"error":{}}', b"data: [DONE]"], [b"data: [DONE]"]):
            with self.assertRaises(ValueError):
                practical.collect(bad)

    def test_cache_dir_command(self):
        argv = isolated_splash.command(
            262144,
            "auto",
            "/tmp/isolated.sock",
            Path("/models"),
            Path("/tmp/splash-cache"),
        )
        self.assertEqual(argv[argv.index("--max-cache-disk") + 1], "auto")
        self.assertIn("--persistent-cache", argv)
        self.assertEqual(argv[argv.index("--cache-dir") + 1], "/tmp/splash-cache")
        plain = isolated_splash.command(
            262144, "auto", "/tmp/isolated.sock", Path("/models")
        )
        self.assertNotIn("--persistent-cache", plain)
        self.assertNotIn("--cache-dir", plain)
        self.assertEqual(plain[plain.index("--max-cache-disk") + 1], "0")

    def test_cache_dir_check(self):
        parser = argparse.ArgumentParser()
        isolated_splash.check_cache_dir(parser, None)
        isolated_splash.check_cache_dir(
            parser, Path("/tmp/soryu-nonexistent-cache-dir")
        )
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)
            path.chmod(0o700)
            isolated_splash.check_cache_dir(parser, path)
            path.chmod(0o755)
            with patch("sys.stderr", io.StringIO()), self.assertRaises(SystemExit):
                isolated_splash.check_cache_dir(parser, path)
        with tempfile.TemporaryDirectory() as directory:
            target = Path(directory) / "target"
            target.mkdir()
            target.chmod(0o700)
            link = Path(directory) / "link"
            link.symlink_to(target)
            with patch("sys.stderr", io.StringIO()), self.assertRaises(SystemExit):
                isolated_splash.check_cache_dir(parser, link)
        with tempfile.TemporaryDirectory() as directory:
            file = Path(directory) / "file"
            file.write_text("x")
            with patch("sys.stderr", io.StringIO()), self.assertRaises(SystemExit):
                isolated_splash.check_cache_dir(parser, file)

    def test_measure_cached(self):
        args = practical.options(["--socket", "/tmp/x"])
        body = {"max_tokens": 32}
        reply = {
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 10,
                "prompt_tokens_details": {"cached_tokens": 30},
                "completion_tokens_details": {"reasoning_tokens": 0},
            },
            "timings": {
                "prompt_n": 70,
                "predicted_n": 10,
                "cache_n": 30,
                "prompt_ms": 12,
                "predicted_ms": 20,
                "prompt_per_second": 5.833,
                "predicted_per_second": 0.5,
            },
            "choices": [{"finish_reason": "stop"}],
        }
        with (
            patch.object(practical, "call", return_value=reply),
            patch.object(practical.time, "monotonic", side_effect=[0.0, 1.0]),
        ):
            _, row = practical.measure(args, body)
            self.assertEqual(row["prompt"], 100)
            self.assertEqual(row["cached_tokens"], 30)
        bad = {**reply, "timings": {**reply["timings"], "prompt_n": 100}}
        with (
            patch.object(practical, "call", return_value=bad),
            patch.object(practical.time, "monotonic", side_effect=[0.0, 1.0]),
            self.assertRaises(ValueError),
        ):
            practical.measure(args, body)

    def test_hot_summary(self):
        rows = [
            {
                "prompt_ms": ms,
                "cached_tokens": cached,
                "prompt": 32808,
                "reuse_end": end,
            }
            for ms, cached, end in [
                (50, 32736, "mismatch"),
                (200, 32736, "mismatch"),
                (999, 0, "kv_without_state"),
            ]
        ]
        summary = probe.summary(rows, 3, 32768)
        self.assertEqual(summary["median_ms"], 200)
        self.assertEqual(summary["kv_without_state"], 1)
        self.assertEqual(summary["evictions"], 3)
        self.assertEqual(summary["hot"], 2)
