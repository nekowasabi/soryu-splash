import unittest

from observe import classify, digest


class Replay(unittest.TestCase):
    def test_stalls(self):
        for kind in ("first", "stream", "tool", "wait"):
            e = {"kind": kind, "elapsed": 600, "limit": 601}
            self.assertEqual(list(classify([e])), [])
            self.assertIn(kind + "-timeout", list(classify([dict(e, limit=600)])))
        self.assertIn("unknown", list(classify([{"kind": "before"}])))
        self.assertIn(
            "false-completion",
            list(classify([{"kind": "finish", "verified": False, "claimed": True}])),
        )

    def test_loops(self):
        a = {
            "kind": "operation",
            "action": "edit",
            "args": digest({"a": 1, "b": 2}),
            "result": "failed",
            "version": 0,
        }
        b = dict(a, args=digest({}))
        self.assertEqual(a["args"], digest({"b": 2, "a": 1}))
        self.assertIn("repeat", list(classify([a] * 3)))
        self.assertIn("cycle", list(classify([a, b] * 2)))
        self.assertFalse(list(classify([a, b] * 2, cycle=False)))
        self.assertFalse(list(classify([a, a, dict(a, version=1)])))
        self.assertFalse(list(classify([a, a, dict(a, progress=True), a])))
