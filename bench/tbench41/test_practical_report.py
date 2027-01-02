import json
import unittest
from pathlib import Path

from practical_report import (
    compare,
    falsifier_metrics,
    gate_finished,
    summarize_regression,
)

EVIDENCE = Path(__file__).resolve().parents[2] / "docs/evidence/afbr/a-e"


class PracticalReportTest(unittest.TestCase):
    def test_failed_or_missing_contrast_cannot_be_reported_as_complete(self):
        valid = {"checks": [{"inconclusive": False}]}
        stages = [
            {"phase": "falsifier"},
            {"phase": "falsifier_usage"},
            {"phase": "gate", "family": "primary", "verdict": valid},
            {"phase": "distinguish"},
            {"phase": "restore", "family": "primary"},
        ]
        self.assertFalse(gate_finished(stages))
        rank = {"phase": "rank", "verdict": valid}
        stages.insert(-1, rank)
        stages.insert(-1, {**rank, "verdict": {"checks": [{"inconclusive": True}]}})
        self.assertFalse(gate_finished(stages))
        stages[-2] = {**rank, "comparable": False}
        self.assertFalse(gate_finished(stages))
        stages[-2] = {**rank, "comparable": True}
        self.assertTrue(gate_finished(stages))

    def test_one_comparison_cannot_hide_a_skipped_check(self):
        verdict = {"checks": [{"inconclusive": False}], "skipped": ["unavailable"]}
        stages = [
            {"phase": "falsifier"},
            {"phase": "falsifier_usage"},
            {"phase": "gate", "family": "primary", "verdict": verdict},
            {"phase": "restore", "family": "primary"},
        ]
        self.assertFalse(gate_finished(stages))
        verdict["skipped"] = []
        self.assertTrue(gate_finished(stages))

    def test_passing_regression_does_not_establish_improvement(self):
        # A–E passed the practical suite while solving 0/8 and rejecting 0/3.
        saved = json.loads((EVIDENCE / "practical-final.json").read_text())
        result = summarize_regression(saved["comparison"])
        self.assertNotIn("accepted", result)
        self.assertTrue(result["regression_passed"])
        self.assertEqual(
            result["generated_comparisons"],
            {"completed": 6, "tasks": 6, "target_met": True},
        )
        self.assertEqual(result["unseen_solve_rate_change"], "not_measured")
        self.assertEqual(result["falsifier_reliability_change"], "not_measured")

    def test_inconclusive_gate_still_fails_regression(self):
        rows = json.loads((EVIDENCE / "practical-final.json").read_text())["comparison"]
        rows[0]["gate_conclusive"] = False
        self.assertFalse(summarize_regression(rows)["regression_passed"])

    def test_correct_answers_do_not_override_time_or_cache_limits(self):
        rows = json.loads((EVIDENCE / "practical-final.json").read_text())["comparison"]
        for row in rows:
            row.update(before_s=100, after_s=125)
        self.assertTrue(summarize_regression(rows)["regression_passed"])
        rows[0]["after_s"] += 1
        self.assertFalse(summarize_regression(rows)["regression_passed"])
        rows[0]["after_s"] -= 1
        rows[0]["falsifier"]["target_met"] = False
        self.assertFalse(summarize_regression(rows)["regression_passed"])

    def test_missing_or_repeated_tasks_cannot_pass_as_the_full_suite(self):
        rows = json.loads((EVIDENCE / "practical-final.json").read_text())["comparison"]
        for batch in (rows[:-1], [*rows[:-1], rows[0]]):
            with (
                self.subTest(tasks=[r["task"] for r in batch]),
                self.assertRaisesRegex(ValueError, "実務6問"),
            ):
                summarize_regression(batch)

    def test_unknown_and_unattempted_comparisons_stay_in_the_denominator(self):
        rows = json.loads((EVIDENCE / "practical-final.json").read_text())["comparison"]
        for missing in (1, 2):
            rows[missing - 1]["gate_finished"] = False
            self.assertEqual(
                summarize_regression(rows)["generated_comparisons"],
                {"completed": 6 - missing, "tasks": 6, "target_met": missing == 1},
            )

    def test_results_must_match_the_baseline_task_order(self):
        rows = json.loads((EVIDENCE / "practical-final.json").read_text())["comparison"]
        with self.assertRaisesRegex(ValueError, "順序"):
            compare(rows, rows[::-1])

    def test_first_falsifier_usage_is_not_aggregated_with_retries(self):
        first = {
            "phase": "falsifier_usage",
            "v0_tokens": 100,
            "cached_tokens": 98,
            "prompt_ms": 149,
        }
        retry = {**first, "cached_tokens": 0, "prompt_ms": 250}
        metrics = falsifier_metrics([{"phase": "anchor"}, first, retry])
        self.assertEqual(metrics["v0_tokens"], 100)
        self.assertEqual(metrics["v0_reuse_pct"], 98)
        self.assertTrue(metrics["target_met"])

    def test_only_the_reuse_percentage_is_capped(self):
        row = {
            "phase": "falsifier_usage",
            "v0_tokens": 100,
            "cached_tokens": 120,
            "prompt_ms": 150,
        }
        metrics = falsifier_metrics([row])
        self.assertEqual(metrics["cached_tokens"], 120)
        self.assertEqual(metrics["v0_reuse_pct"], 100)
        self.assertFalse(metrics["target_met"])
        self.assertEqual(
            falsifier_metrics([{**row, "v0_tokens": 0}])["v0_reuse_pct"], 0
        )
        self.assertIsNone(falsifier_metrics([]))
