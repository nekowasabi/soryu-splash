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

    def test_candidate_limits_exclude_review_and_repeated_checks(self):
        with tempfile.TemporaryDirectory() as job:
            agent = Path(job, "example__a", "agent")
            agent.mkdir(parents=True)
            calls = [
                {
                    "thinking_token_budget": budget,
                    "max_tokens": budget + 4096,
                    "reasoning_tokens": used,
                    "prompt_tokens": 50,
                    "finish": "tool_calls",
                    "sec": 1,
                }
                for budget, used in [(1536, 1536), (12288, 12288), (24576, 15000)]
            ]
            (agent / "requests.jsonl").write_text("\n".join(map(json.dumps, calls)))
            self.assertEqual(report.cuts(job)[0]["candidate_stops_recorded"], 0)
            gates = [
                {
                    "kind": "solver",
                    "data": {"phase": "gate", "family": family, "stop_reason": reason},
                }
                for family, reason in [
                    ("primary", "turn_limit"),
                    ("primary", "turn_limit"),
                    ("b", "deadline"),
                ]
            ]
            (agent / "events.jsonl").write_text("\n".join(map(json.dumps, gates)))
            row = report.cuts(job)[0]
            self.assertEqual(row["candidate_requests"], 2)
            self.assertEqual(row["candidate_thinking_capped"], 1)
            self.assertEqual(row["candidate_stops_recorded"], 2)
            self.assertEqual(row["candidate_turn_limits"], 1)
            events = [
                {
                    "kind": "solver",
                    "data": {
                        "phase": phase,
                        "family": "primary",
                        "candidate_id": cid,
                        "stop_reason": reason,
                    },
                }
                for phase, cid, reason in [
                    ("gate", "a", "turn_limit"),
                    ("gate", "a", "turn_limit"),
                    ("candidate_end", "a", "turn_limit"),
                    ("candidate_end", "b", "interrupted"),
                ]
            ]
            (agent / "events.jsonl").write_text("\n".join(map(json.dumps, events)))
            self.assertEqual(report.cuts(job)[0]["candidate_stops_recorded"], 2)
            events[-1]["data"]["disposition"] = "interrupted"
            events[2]["data"]["checkpoint"] = "saved"
            (agent / "events.jsonl").write_text("\n".join(map(json.dumps, events)))
            self.assertEqual(report.cuts(job)[0]["candidate_interrupted"], 1)
            self.assertEqual(report.cuts(job)[0]["candidate_without_checkpoint"], 1)

    def test_candidate_ids_take_precedence_over_budget_and_rechecks(self):
        with tempfile.TemporaryDirectory() as job:
            agent = Path(job, "example__a", "agent")
            agent.mkdir(parents=True)
            calls = [
                {
                    "candidate_id": cid,
                    "thinking_token_budget": budget,
                    "max_tokens": 16384,
                    "prompt_tokens": 100,
                    "reasoning_tokens": 1536,
                    "finish": "stop",
                    "sec": 1,
                }
                for cid, budget in [("a", 1536), (None, 12288)]
            ]
            (agent / "requests.jsonl").write_text("\n".join(map(json.dumps, calls)))
            events = [
                {"phase": "candidate_start", "candidate_id": "a"},
                {"phase": "gate", "candidate_id": "a", "stop_reason": "answer"},
                {"phase": "gate", "candidate_id": "a", "stop_reason": "answer"},
                {
                    "phase": "candidate_end",
                    "candidate_id": "a",
                    "stop_reason": "answer",
                    "checkpoint": "saved",
                },
                {"phase": "candidate_start", "candidate_id": "b"},
            ]
            path = agent / "events.jsonl"
            path.write_text(
                "".join(
                    json.dumps({"kind": "solver", "data": event}) + "\n"
                    for event in events
                )
            )
            row = report.cuts(job)[0]
            self.assertEqual(row["candidate_without_checkpoint"], 1)
            self.assertEqual(row["candidate_stops_recorded"], 1)
            self.assertEqual(row["candidate_requests"], 1)
            self.assertEqual(row["candidate_thinking_capped"], 1)
            with path.open("a") as log:
                print(json.dumps({"kind": "solver", "data": events[3]}), file=log)
            with self.assertRaisesRegex(ValueError, "candidate_end"):
                report.cuts(job)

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
