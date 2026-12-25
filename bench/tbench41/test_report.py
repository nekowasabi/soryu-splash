import json
import tempfile
import unittest
from pathlib import Path

import report


class ReportTest(unittest.TestCase):
    def test_rate_keeps_66_as_denominator(self):
        trials = [
            {
                "task_name": "terminal-bench/a",
                "verifier_result": {"rewards": {"reward": 1.0}},
                "started_at": "2026-12-24T22:55:02.881939Z",
                "finished_at": "2026-12-24T22:56:02.881939Z",
            },
            {
                "task_name": "terminal-bench/b",
                "verifier_result": {"rewards": {"reward": 0.0}},
            },
            {
                "task_name": "terminal-bench/c",
                "exception_info": {"exception_type": "RuntimeError"},
            },
        ]
        with tempfile.TemporaryDirectory() as job:
            for i, trial in enumerate(trials):
                Path(job, str(i)).mkdir()
                Path(job, str(i), "result.json").write_text(json.dumps(trial))
            rows = report.load(job)
        self.assertEqual(
            [r["result"] for r in rows[:3]], ["solved", "unsolved", "no-reward"]
        )
        self.assertEqual(rows[0]["total_sec"], 60)
        self.assertEqual(
            report.progress(rows),
            "実行済み 3 / 残り 49 / 環境非対応 14 / 解題 1 (66件中 1.5%)",
        )


if __name__ == "__main__":
    unittest.main()
