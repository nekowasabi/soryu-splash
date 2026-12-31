import copy
import csv
import hashlib
import json
import re
import tempfile
import unittest
from collections import Counter
from pathlib import Path

from evaluation_plan import PLAN, PLAN_SHA256, check_calibration, check_series, schedule
from experiment import settings
from report import EXCLUDED

EVIDENCE = Path(__file__).resolve().parents[2] / "docs/evidence"
RUNS = EVIDENCE / "afbr/a-e"


def rows(name):
    with (RUNS / name).open() as stream:
        return list(csv.DictReader(stream))


class EvaluationTest(unittest.TestCase):
    def test_cohorts_match_the_saved_evidence(self):
        self.assertEqual(PLAN["regression"], [r["task"] for r in rows("eight.csv")])
        cases = [
            json.loads(line)
            for line in (RUNS / "replay.jsonl").read_text().splitlines()
        ]
        self.assertEqual(list(PLAN["calibration"]), [r["trial"] for r in cases])
        self.assertEqual([r["rejected"] for r in cases], [False] * 3)
        for row in cases:
            task = row["trial"].split("__")[0]
            self.assertEqual(PLAN["pins"][task]["package_sha256"], row["digest"])
        history = (EVIDENCE / "stage1.md").read_text()
        results = history.split("### 課題ごとの結果", 1)[1].split("\n### ", 1)[0]
        used = set(re.findall(r"^\| ([a-z0-9-]+) \|", results, re.MULTILINE))
        self.assertTrue(set(PLAN["regression"]) <= used)
        self.assertEqual(set(PLAN["other_used"]), used - set(PLAN["regression"]))
        unseen = set(PLAN["development"] + PLAN["final"])
        self.assertFalse(unseen & (used | EXCLUDED.keys()))
        self.assertEqual(len(unseen), 13)
        self.assertEqual(
            PLAN["settings"],
            settings(
                {
                    "SORYU_TRIAL_MINUTES": "30",
                    "SORYU_TEMPERATURE": "0",
                    "SORYU_CAPTURE_CANDIDATES": "1",
                }
            ),
        )

    def test_legacy_gates_do_not_count_as_generated_candidates(self):
        before, after, gates = map(rows, ("before.csv", "eight.csv", "gates.csv"))
        self.assertEqual((len(before), len(after), len(gates)), (8, 8, 43))
        self.assertTrue(all(float(r["reward"]) == 0 for r in before + after))
        self.assertEqual(sum(r["comparison_completed"] == "True" for r in before), 2)
        self.assertEqual(
            Counter((r["fixed_suite"], r["comparison_completed"]) for r in after),
            {("True", "True"): 5, ("True", "False"): 1, ("False", "False"): 2},
        )
        checked = {(r["task"], r["mode"], r["family"]): r["status"] for r in gates}
        self.assertEqual(Counter(checked.values()), {"partial": 14, "complete": 8})
        self.assertEqual(len(after) + sum(int(r["rewind_count"]) for r in after), 23)

    def test_task_order_and_alternating_arms_are_fixed(self):
        for group, count in [("development", 5), ("final", 8)]:
            names = PLAN[group]
            self.assertEqual(len(names), count)
            self.assertEqual(
                names,
                sorted(
                    names,
                    key=lambda name: hashlib.sha256(
                        f"{PLAN['seed']}/{name}".encode()
                    ).digest(),
                ),
            )
            order = schedule(PLAN, group)
            self.assertEqual(len(order), 2 * count)
            self.assertEqual(
                order[:4],
                [
                    (names[0], "baseline"),
                    (names[0], "candidate"),
                    (names[1], "candidate"),
                    (names[1], "baseline"),
                ],
            )
        for group in ("regression", "development", "final"):
            plan = copy.deepcopy(PLAN)
            plan["final"][0] = plan[group][1]
            with self.assertRaises(ValueError):
                schedule(plan, "final")
        with self.assertRaises(ValueError):
            schedule(PLAN, "calibration")
        changed = copy.deepcopy(PLAN)
        changed["development"].reverse()
        with self.assertRaises(ValueError):
            schedule(changed, "development")

    def test_calibration_rejects_a_changed_submission_or_public_input(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            trial = root / "a__sample"
            (trial / "artifacts").mkdir(parents=True)
            (root / "environment").mkdir()
            (trial / "lock.json").write_text(
                json.dumps(
                    {"task": {"name": "terminal-bench/a", "digest": "sha256:abc"}}
                )
            )
            answer, data = trial / "artifacts/file", root / "environment/data"
            sha = hashlib.sha256(b"original").hexdigest()
            case = {"artifact": "file", "sha256": sha, "inputs": {"data": sha}}
            pin = {"package_sha256": "abc"}
            for path in (answer, data):
                answer.write_bytes(b"original")
                data.write_bytes(b"original")
                check_calibration(trial, case, pin, root)
                path.write_bytes(b"changed")
                with self.assertRaises(ValueError):
                    check_calibration(trial, case, pin, root)

    def test_series_rejects_order_build_input_or_verifier_drift(self):
        order = schedule(PLAN, "final")[:4]
        with tempfile.TemporaryDirectory() as tmp:
            versions = []
            for arm in ["baseline", "candidate"]:
                version = Path(tmp) / arm
                versions.append(version)
                version.mkdir()
                (version / "manifest.json").write_text(
                    json.dumps(
                        {
                            "evaluation_sha256": PLAN_SHA256,
                            "binary_sha256": arm,
                            "settings": PLAN["settings"],
                        }
                    )
                )
            trials = []
            for i, (name, arm) in enumerate(order):
                trial = Path(tmp) / str(i)
                (trial / "agent").mkdir(parents=True)
                trials.append(trial)
                pin = PLAN["pins"][name]
                (trial / "lock.json").write_text(
                    json.dumps(
                        {
                            "task": {
                                "name": "terminal-bench/" + name,
                                "digest": "sha256:" + pin["package_sha256"],
                            },
                            "agent": {"model_name": PLAN["model"]},
                            "verifier": {
                                "disable": False,
                                "environment_mode": "separate",
                            },
                        }
                    )
                )
                capture = {
                    "evaluation_sha256": PLAN_SHA256,
                    "task_sha256": pin["task_sha256"],
                    "instruction_sha256": pin["instruction_sha256"],
                    "image": "local/test@sha256:" + pin["environment_sha256"],
                    "dependencies_changed": False,
                    "dependencies": name,
                    "settings": PLAN["settings"],
                    "binary_sha256": arm,
                    "started_at": i,
                    "archive_finished_at": i + 1,
                    "archive_errors": [],
                }
                path = trial / "agent/capture.json"
                path.write_text(json.dumps(capture))
            self.assertEqual(
                check_series(order, versions, trials)["candidate"], "candidate"
            )
            with self.assertRaises(ValueError):
                check_series(order, versions[::-1], trials)
            for bad in (trials[:-1], trials[::-1], [trials[0], *trials[:-1]]):
                with self.assertRaises(ValueError):
                    check_series(order, versions, bad)
            for key in (
                "evaluation_sha256",
                "instruction_sha256",
                "task_sha256",
                "binary_sha256",
                "dependencies_changed",
                "dependencies",
                "image",
            ):
                path.write_text(json.dumps(capture | {key: "changed"}))
                with self.assertRaises(ValueError):
                    check_series(order, versions, trials)
