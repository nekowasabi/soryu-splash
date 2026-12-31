import unittest

from candidate_report import score


class CandidateReportTest(unittest.TestCase):
    def test_first_correct_and_selection_missed(self):
        result = score([10, 20, 30], 10, 0.5, {10: 0.5, 20: 1.0, 30: 0.0})
        self.assertFalse(result["final_pass"])
        self.assertFalse(result["first_1_correct"])
        self.assertTrue(result["first_2_correct"])
        self.assertIsNone(result["first_4_correct"])
        self.assertTrue(result["any_correct"])
        self.assertTrue(result["selection_missed"])
        self.assertFalse(score([7], 7, 0.25, {7: 0.25})["selection_missed"])
        self.assertTrue(
            score([1, 2, 3, 4], 4, 1, {1: 0, 2: 0, 3: 0, 4: 1})["first_4_correct"]
        )

    def test_incomplete_or_inconsistent_results_stop_comparison(self):
        for ids, rewards in [
            ([1, 1], {1: 1}),
            ([1, 2], {1: 1}),
            ([1], {1: 1, 2: 0}),
            ([1], {1: 0}),
            ([1], {1: True}),
            ([1], {1: None}),
            ([1, 2], {1: 1, 2: float("nan")}),
        ]:
            with self.subTest(ids=ids, rewards=rewards), self.assertRaises(ValueError):
                score(ids, 1, 1, rewards)

    def test_rechecks_do_not_mask_lost_candidates(self):
        from uuid import uuid4

        from candidate_report import audit

        a, b = str(uuid4()), str(uuid4())

        def event(phase, cid, **fields):
            return {
                "kind": "solver",
                "data": {"phase": phase, "candidate_id": cid, **fields},
            }

        events = [
            event("candidate_start", a, mode="Primary"),
            event("gate", a),
            event("gate", a),
            event("candidate_start", b, mode="Deeper", parent_id=a),
            event("rewind", b),
            event("gate", b),
            event("search_end", None, stop_reason="perfect"),
            event(
                "candidate_end",
                a,
                disposition="evaluated",
                checkpoint=str(uuid4()),
                stop_reason="turn_limit",
            ),
            event(
                "candidate_end",
                b,
                disposition="selected",
                checkpoint=str(uuid4()),
                stop_reason="complete",
            ),
            event("restore", b),
        ]
        self.assertEqual(audit(events), ([a, b], b))
        for reason in ("freeze", "perfect"):
            interrupted = [
                *events[:5],
                event(
                    "candidate_end",
                    b,
                    disposition="interrupted",
                    checkpoint=None,
                    stop_reason="interrupted",
                ),
                event("search_end", None, stop_reason=reason),
                event(
                    "candidate_end",
                    a,
                    disposition="selected",
                    checkpoint=str(uuid4()),
                    stop_reason="complete",
                ),
                event("restore", a),
            ]
            with self.assertRaisesRegex(ValueError, "保存状態"):
                audit(interrupted)
        for i in (0, 3, 4, 5, 6, 7, 8, 9):
            with self.subTest(i=i), self.assertRaises(ValueError):
                audit(events[:i] + events[i + 1 :])
        with self.assertRaises(ValueError):
            audit(events + [events[7]])

    def test_calibration_separates_unknown_from_missed(self):
        from candidate_report import calibration

        rows = [
            {"public_basis": True, "truth": truth, "verdict": verdict}
            for truth, verdict in [
                ("correct", "pass"),
                ("alternative", "refuted"),
                ("violation", "pass"),
                ("indeterminate", "unknown"),
            ]
        ]
        counts = calibration(rows)
        self.assertEqual(counts["false_rejections"], 1)
        self.assertEqual(counts["misses"], 1)
        self.assertEqual(counts["unknown"], 1)
        with self.assertRaises(ValueError):
            calibration([rows[0] | {"public_basis": False}])

    def test_selection_counts_both_directions_and_all_wrong(self):
        from candidate_report import compare_selections

        trials = [
            {
                "choices": {"expanded": "b"},
                "comparison": "comparable",
                "dependencies_changed": False,
                "rewards": {"a": a, "b": b},
                "ids": ["a", "b"],
                "selected": "a",
                "official": a,
            }
            for a, b in [(0, 1), (1, 0), (0, 0), (1, 1)]
        ]
        self.assertEqual(
            compare_selections(trials), {"expanded": {"rescued": 1, "lost": 1}}
        )
        for field in ("comparison", "dependencies_changed"):
            missing = trials[0].copy()
            del missing[field]
            with (
                self.subTest(field=field),
                self.assertRaisesRegex(ValueError, "comparison.json"),
            ):
                compare_selections([missing])
        for changed in ({"comparison": "held"}, {"dependencies_changed": True}):
            with self.subTest(changed=changed), self.assertRaises(ValueError):
                compare_selections([trials[0] | changed])
