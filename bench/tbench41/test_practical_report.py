import json
import unittest
from pathlib import Path

from practical_report import summarize_regression

EVIDENCE = Path(__file__).resolve().parents[2] / "docs/evidence/afbr/a-e"


class PracticalReportTest(unittest.TestCase):
    def test_passing_regression_does_not_establish_improvement(self):
        # A–E passed the practical suite while solving 0/8 and rejecting 0/3.
        saved = json.loads((EVIDENCE / "practical-final.json").read_text())
        result = summarize_regression(saved["comparison"])
        self.assertNotIn("accepted", result)
        self.assertTrue(result["regression_passed"])
        self.assertEqual(result["unseen_solve_rate_change"], "not_measured")
        self.assertEqual(result["falsifier_reliability_change"], "not_measured")

    def test_inconclusive_gate_still_fails_regression(self):
        rows = json.loads((EVIDENCE / "practical-final.json").read_text())["comparison"]
        rows[0]["gate_conclusive"] = False
        self.assertFalse(summarize_regression(rows)["regression_passed"])
