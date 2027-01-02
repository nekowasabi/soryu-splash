import json
import tempfile
import unittest
from pathlib import Path

import afbr_report


class AfbrReportTest(unittest.TestCase):
    def test_a_skipped_check_is_not_a_complete_comparison(self):
        with tempfile.TemporaryDirectory() as directory:
            trial = Path(directory)
            (trial / "agent").mkdir()
            verdict = {"checks": [{"inconclusive": False}], "skipped": ["unavailable"]}
            event = {"phase": "gate", "verdict": verdict, "hard_failures": 0}
            (trial / "agent/events.jsonl").write_text(
                json.dumps({"kind": "solver", "data": event})
            )
            self.assertFalse(afbr_report.metrics(trial)["comparison_completed"])

    def test_deterministic_probe_has_no_inference_timing(self):
        with tempfile.TemporaryDirectory() as directory:
            trial = Path(directory)
            (trial / "agent").mkdir()
            phases = [
                {"phase": "falsifier", "deterministic": True},
                {
                    "phase": "gate",
                    "verdict": {"checks": [{"inconclusive": False}]},
                    "hard_failures": 0,
                },
                {"phase": "rewind", "mode": "Deeper"},
                {"phase": "rewind", "mode": "Continue"},
                {"phase": "rewind", "mode": "Wider"},
            ]
            (trial / "agent/events.jsonl").write_text(
                "\n".join(json.dumps({"kind": "solver", "data": p}) for p in phases)
            )
            metrics = afbr_report.metrics(trial)
            self.assertTrue(metrics["fixed_suite"] and metrics["comparison_completed"])
            self.assertIsNone(metrics["v0_prefix_hit_ratio"])
            for mode in ("deeper", "continue", "wider"):
                self.assertEqual(metrics[mode + "_count"], 1)

    def test_official_reward_uses_first_falsifier_and_counts_completed_events(self):
        task, interrupted, *missing = afbr_report.TASKS
        with tempfile.TemporaryDirectory() as directory:
            job = Path(directory)
            trial = job / f"{task}__test"
            agent = trial / "agent"
            agent.mkdir(parents=True)
            (trial / "result.json").write_text(
                json.dumps(
                    {
                        "task_name": f"terminal-bench/{task}",
                        "verifier_result": {"rewards": {"reward": 0}},
                    }
                )
            )
            phases = [
                {"phase": "anchor", "v0_tokens": 100},
                {"phase": "falsifier"},
                {
                    "phase": "falsifier_usage",
                    "v0_tokens": 100,
                    "cached_tokens": 80,
                    "prompt_ms": 17,
                },
                {"phase": "gate", "verdict": {"checks": [{}, {}]}, "hard_failures": 1},
                {"phase": "rewind"},
                {"phase": "falsifier"},
                {
                    "phase": "falsifier_usage",
                    "v0_tokens": 100,
                    "cached_tokens": 120,
                    "prompt_ms": 9,
                },
            ]
            (agent / "events.jsonl").write_text(
                "\n".join(json.dumps({"kind": "solver", "data": p}) for p in phases)
            )
            (agent / "requests.jsonl").write_text('{"prompt_ms": 99}\n')
            unfinished = job / f"{interrupted}__test"
            (unfinished / "agent").mkdir(parents=True)
            (unfinished / "agent/requests.jsonl").touch()
            (unfinished / "result.json").write_text(
                json.dumps({"task_name": interrupted})
            )
            rows = afbr_report.load(job)
            self.assertEqual(
                rows[0],
                {
                    "task": task,
                    "result": "unsolved",
                    "reward": 0,
                    "v0_prefix_hit_ratio": 0.8,
                    "first_falsifier_prompt_ms": 17,
                    "falsifier_count": 2,
                    "gate_check_records": 2,
                    "hard_failure_records": 1,
                    "rewind_count": 1,
                    "fixed_suite": False,
                    "comparison_completed": False,
                    "deeper_count": 0,
                    "continue_count": 0,
                    "wider_count": 0,
                },
            )
            self.assertEqual(rows[1]["result"], "no-reward")
            self.assertIsNone(rows[1]["falsifier_count"])
            self.assertEqual([r["task"] for r in rows[2:]], missing)
            self.assertTrue(all(r["result"] == "not-run" for r in rows[2:]))


if __name__ == "__main__":
    unittest.main()
