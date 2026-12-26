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

    def test_native_context_does_not_shrink_budget_at_65k(self):
        call = {
            "max_tokens": 16384,
            "context_limit": 262144,
            "prompt_tokens": 64000,
            "thinking_token_budget": 12288,
            "reasoning_tokens": 6000,
        }
        self.assertFalse(report.thinking_capped(call))

    def test_cuts_tell_the_limit_from_the_window(self):
        def call(finish, tokens, **more):
            row = {
                "finish": finish,
                "prompt_tokens": 100,
                "completion_tokens": tokens,
                "sec": 2.0,
            }
            return row | more

        new = {"max_tokens": 32768, "thinking_token_budget": 6000}
        trials = {
            "old__a": [call("length", 6000)],
            "new__b": [
                call("length", 32768, **new, reasoning_tokens=6000),
                call("tool_calls", 6100, **new, reasoning_tokens=6000),
                # 47216 tokens in leave 18320 of room, and Splash ended the thinking at 4519
                call("stop", 4653, **new, reasoning_tokens=4519)
                | {"prompt_tokens": 47216},
                call("stop", 4653, **new, reasoning_tokens=4518)
                | {"prompt_tokens": 47216},
                call("length", 16384, **new, reasoning_tokens=5),
            ],
        }
        with tempfile.TemporaryDirectory() as job:
            for name, calls in trials.items():
                agent = Path(job, name, "agent")
                agent.mkdir(parents=True)
                (agent / "requests.jsonl").write_text("\n".join(map(json.dumps, calls)))
            result = {
                "task_name": "terminal-bench/b",
                "verifier_result": {"rewards": {"reward": 0.0}},
                "agent_result": {"metadata": {"pi_stop": "error"}},
            }
            Path(job, "new__b", "result.json").write_text(json.dumps(result))
            new, old, total = report.cuts(job)
        self.assertEqual((old["result"], old["cuts_at_limit"]), ("no-result", 1))
        self.assertEqual(
            [new[k] for k in ("cuts", "cuts_at_limit", "cuts_at_window")], [2, 1, 1]
        )
        self.assertEqual((new["thinking_capped"], new["capped_then_answered"]), (3, 2))
        self.assertEqual((total["ended_on_cut"], total["cut_sec"]), (1, 6))


if __name__ == "__main__":
    unittest.main()
