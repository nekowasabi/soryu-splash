import io
import itertools
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

import engines
from contracts import check, proposal
from supervisor import digest, eligible, main, run

OK = {"answer.py": "def score(x): return x*x+2*x-3", "README.md": "score(0) = -3"}


class Supervisor(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.path = self.root / "state.json"

    def start(self, ask, task="code-1", **options):
        return run(self.root, task, "pi", 5990, ask, **options)

    def test_bound(self):
        for flags in itertools.product([False, True], repeat=6):
            a, b, manual, approved, within, same = flags
            expected = a and b and (approved or not manual) and same and within
            self.assertEqual(
                eligible({"a": a, "b": b}, manual, approved, within, same),
                expected,
                flags,
            )
        self.assertFalse(eligible({}, False, False, True, True))

    def test_resume(self):
        for first, last in [("pi", "opencode"), ("opencode", "pi")]:
            with tempfile.TemporaryDirectory() as d:
                ask = Mock(side_effect=[json.dumps({k: v}) for k, v in OK.items()])
                a = run(Path(d), "code-1", first, 5990, ask, attempts=1)
                b = run(Path(d), "code-1", last, 5990, ask)
                self.assertEqual(a["deadline"], b["deadline"])
                self.assertEqual(b["status"], "verified")
                self.assertEqual(b["seal"]["version"]["artifact"], digest(OK))
                self.assertIn("Fix failed check: README.md", ask.call_args.args[2])

    def test_unknown(self):
        with self.assertRaises(KeyboardInterrupt):
            self.start(Mock(side_effect=KeyboardInterrupt))
        ask = Mock()
        self.assertEqual(self.start(ask)["reason"], "unknown")
        ask.assert_not_called()

    def test_stale(self):
        state = self.start(Mock(return_value=json.dumps(OK)))
        state["files"]["answer.py"] = "import os"
        self.path.write_text(json.dumps(state))
        result = self.start(
            Mock(return_value=json.dumps({"README.md": OK["README.md"]}))
        )
        self.assertNotIn("seal", result)
        self.assertEqual(result["status"], "partial")
        self.assertEqual(result["tries"], 3)

    def test_deadline(self):
        self.assertEqual(self.start(Mock(), seconds=0)["reason"], "deadline")
        self.assertEqual(self.start(Mock())["tries"], 0)

    def test_approval(self):
        task = "research-1"
        self.assertFalse(
            all(
                check(
                    task, {"report.md": "[A] old limit 1. [B] current limit 3."}
                ).values()
            )
        )
        ask = Mock(
            return_value=json.dumps(
                {"report.md": "[A] old limit 1. [B] current limit 2."}
            )
        )
        result = self.start(ask, task, approval="stale")
        self.assertEqual(result["status"], "blocked")
        self.assertEqual(
            self.start(ask, task, approval=digest(result["version"]))["status"],
            "verified",
        )
        ask.assert_called_once()

    def test_denied(self):
        ask = Mock(return_value='{"../state.json":"oops"}')
        for _ in range(2):
            self.assertEqual(self.start(ask)["reason"], "denied")
        ask.assert_called_once()
        for raw in ['{"a":"v","a":"v"}', '{"a":null}', '{"a":""}', "[]", '{"a":"']:
            with self.assertRaises(ValueError):
                proposal(raw, {"a": ""})

    def test_critic(self):
        ask = Mock(
            side_effect=[
                '{"answer.py":"..."}',
                '{"answer.py":"Missing function"}',
                json.dumps(OK),
            ]
        )
        result = self.start(ask, critic="all")
        self.assertIn("Missing function", ask.call_args.args[2])
        self.assertEqual(result["status"], "verified")
        self.assertEqual(ask.call_count, 3)

    def test_loop(self):
        ask = Mock(return_value="invalid")
        self.assertEqual(self.start(ask, intervene=True)["status"], "partial")
        self.assertIn("another approach", ask.call_args.args[2])

    def test_polynomial(self):
        bad = dict(OK)
        bad["answer.py"] += "+x*(x+3)*(x-2)*(x-7)"
        self.assertFalse(check("code-1", bad)["answer.py"])

    def test_interrupted_critic(self):
        with self.assertRaises(KeyboardInterrupt):
            self.start(
                Mock(side_effect=[json.dumps(OK), KeyboardInterrupt]), critic="all"
            )
        ask = Mock()
        self.assertEqual(self.start(ask)["status"], "verified")
        ask.assert_not_called()


class Print(unittest.TestCase):
    def main(self, ask, *argv):
        out = io.StringIO()
        with (
            patch.object(engines, "prepare", return_value=None),
            patch.object(engines, "box_error", return_value=None),
            patch.object(engines, "ask", ask),
            patch.object(sys, "argv", ["soryu", "--print", *argv]),
            patch.object(sys, "stdin", io.StringIO("要約して")),
            patch.object(sys, "stdout", out),
            patch.object(sys, "stderr", io.StringIO()),
        ):
            try:
                code = main()
            except SystemExit as e:
                code = e.code
        return code, out.getvalue()

    def test_answer(self):
        ask = Mock(return_value="答え")
        self.assertEqual(self.main(ask), (0, "答え\n"))
        self.assertEqual(ask.call_args.args[0], "pi")
        self.assertEqual(ask.call_args.args[2], "要約して")

    def test_failure(self):
        self.assertEqual(
            self.main(Mock(side_effect=RuntimeError("worker failed")))[0], 1
        )

    def test_no_task(self):
        ask = Mock()
        self.assertEqual(self.main(ask, "code-1")[0], 2)
        ask.assert_not_called()
