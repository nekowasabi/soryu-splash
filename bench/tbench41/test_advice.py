import json
import tempfile
import unittest
from pathlib import Path

import advice


class AdviceTest(unittest.TestCase):
    def test_archive_is_joined_with_official_grades(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            archive = root / "archive"
            jobs = root / "jobs"
            records = []
            for index, (reward, code, text) in enumerate(
                (
                    (1, 42, "TESTED private identifier"),
                    (0, 0, "TESTED: observed vs expected"),
                    (None, 0, "INCONCLUSIVE"),
                    (1, 1, "checker exception"),
                )
            ):
                trial = f"t__{index}"
                entry = {
                    "task": "t",
                    "job": "job",
                    "trial": trial,
                    "code": code,
                    "gen_s": None,
                    "exec_s": 0.01,
                    "reward": 7,
                }
                relative = f"t/{index}/run.log"
                if index == 3:
                    relative = entry["evidence"] = "t/18/run.log"
                log = archive / relative
                log.parent.mkdir(parents=True)
                log.write_text(text)
                path = jobs / "job" / trial / "result.json"
                path.parent.mkdir(parents=True)
                path.write_text(
                    json.dumps(
                        {
                            "task_name": "terminal-bench/t",
                            "verifier_result": {"rewards": {"reward": reward}},
                        }
                    )
                )
                records.append(entry)
            manifest = archive / "results.json"
            manifest.write_text(json.dumps(records))
            result = advice.calibrate(archive, jobs)
            for grade, verdict in (
                ("solved", "counterexample"),
                ("unsolved", "noCounterexample"),
                ("no-reward", "insufficient"),
                ("solved", "checkerError"),
            ):
                self.assertEqual(result["counts"][grade][verdict], 1)
            self.assertNotIn("private identifier", json.dumps(result))
            for change in (
                {"trial": "t__0"},
                {"evidence": "t/0/run.log"},
                {"job": ".."},
            ):
                with self.subTest(change=change):
                    manifest.write_text(
                        json.dumps(records[:-1] + [records[-1] | change])
                    )
                    with self.assertRaises(ValueError):
                        advice.calibrate(archive, jobs)

    def test_exit_status_alone_is_not_evidence(self):
        for code in (0, 42):
            self.assertEqual(advice.verdict(code, "listing files"), "insufficient")
        self.assertEqual(advice.verdict(1, "TESTED: beginning"), "checkerError")
        self.assertEqual(
            advice.verdict(0, "TESTED: earlier\nINCONCLUSIVE input"), "insufficient"
        )


if __name__ == "__main__":
    unittest.main()
