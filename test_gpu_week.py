import json
import subprocess
import sys
import tempfile
import unittest
from datetime import timedelta
from pathlib import Path

from bench.gpu_week import utc_time, weekly


class GpuWeekTest(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.prod = Path(folder.name) / "production.log"
        self.soryu = Path(folder.name) / "server.log"
        self.job = Path(folder.name) / "job.log"
        self.start = utc_time("2026-12-01")
        self.end = self.start + timedelta(days=7)
        self.prod.write_text(
            f"gpu_acquired epoch={int(self.start.timestamp())} pid=10 model=muse\n"
        )
        self.soryu.write_text("soryu: gpu-wait\n")
        self.job.write_text("")
        self.add(self.soryu, "soryu", "acquired")
        self.add(self.job, "job", "acquired")

    def add(self, path, owner, event, time=None, **fields):
        record = {
            "gpu": event,
            "owner": owner,
            "pid": 123,
            "timestamp": (time or self.start).isoformat(),
            **fields,
        }
        if "timestamp_unix_ms" in record:
            del record["timestamp"]
        with path.open("a") as stream:
            print(json.dumps(record), file=stream)

    def report(self, now=None):
        return weekly(self.start, self.prod, [self.soryu, self.job], now or self.end)

    def test_seven_days_and_half_open_window(self):
        self.add(self.job, "job", "acquire_failed", reason="cancelled")
        self.add(
            self.job, "job", "acquire_failed", self.end, reason="contention_timeout"
        )
        self.add(
            self.job,
            "job",
            "acquire_failed",
            self.start - timedelta(seconds=1),
            reason="contention_timeout",
        )
        self.add(self.soryu, "soryu", "startup_failed", reason="startup_timeout")
        with self.prod.open("a") as stream:
            print(
                f"gpu_wait_failed epoch={int(self.start.timestamp())} pid=11 status=1 model=muse",
                file=stream,
            )
        report = self.report()
        self.assertEqual(report["status"], "passed")
        self.assertEqual(
            report["contention_failures"], {"production": 0, "soryu": 0, "job": 0}
        )
        self.assertEqual(
            self.report(self.end - timedelta(microseconds=1))["status"], "insufficient"
        )

    def test_counts_unique_contention_by_owner(self):
        stamp = int(self.start.timestamp())
        with self.prod.open("a") as stream:
            print(
                f"gpu_wait_failed epoch={stamp} pid=10 status=75 model=muse",
                file=stream,
            )
        self.add(
            self.soryu,
            "soryu",
            "startup_failed",
            reason="contention_timeout",
            timestamp_unix_ms=1000 * stamp + 345,
            attempt="same",
        )
        self.add(
            self.soryu,
            "soryu",
            "acquire_failed",
            reason="contention_timeout",
            attempt="same",
        )
        self.add(
            self.soryu,
            "soryu",
            "startup_failed",
            reason="launcher_queue_timeout",
            timestamp_unix_ms=1000 * stamp + 678,
            attempt="next",
        )
        self.add(self.job, "job", "acquire_failed", reason="contention_timeout")
        report = self.report()
        self.assertEqual(report["status"], "failed")
        self.assertEqual(
            report["contention_failures"], {"production": 1, "soryu": 2, "job": 1}
        )

    def test_missing_evidence_or_file(self):
        self.job.write_text("")
        self.add(self.job, "job", "acquire_failed", reason="cancelled")
        report = self.report()
        self.assertEqual(report["status"], "insufficient")
        self.assertEqual(report["missing_owners"], ["job"])
        result = subprocess.run(
            [
                sys.executable,
                "-m",
                "bench.gpu_week",
                "--start",
                "2026-12-01",
                "--production",
                str(self.prod),
                "--launchers",
                str(self.prod.with_name("missing")),
            ],
            check=False,
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 2)
        self.assertIn("集計できませんでした", result.stderr)
