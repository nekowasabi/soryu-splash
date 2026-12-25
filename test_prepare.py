import contextlib
import io
import itertools
import os
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from engines import HUB, MODELS, prepare
from supervisor import main

SECRET = "hub-secret-value"


class TestPrepare(unittest.TestCase):
    def case(self, platform, have, npm_ok, key, resolvable, ssh_ok, target):
        """Run prepare once on a fake machine; return (result, calls, output, key file)."""
        have, calls = set(have), []

        def run(argv, **kw):
            calls.append(argv)
            if argv[:2] in (["brew", "install"], ["npm", "install"]):
                have.add("pi")
            ok = argv[0] != "ssh" or ssh_ok
            out = SECRET.encode() + b"\n" if argv[0] == "ssh" and ok else b""
            return subprocess.CompletedProcess(argv, 0 if ok else 255, out, b"")

        def resolve(host, port):
            if not resolvable:
                raise OSError("no such host")

        d = tempfile.mkdtemp()
        path = Path(d, "cfg", "key")
        if key:
            path.parent.mkdir()
            path.write_text("existing\n")
        out = io.StringIO()
        with (
            patch.dict(os.environ, {"LLM_HUB_KEY_FILE": str(path), "LLM_HUB_KEY": ""}),
            patch("engines.sys.platform", platform),
            patch("engines.shutil.which", lambda n: f"/x/{n}" if n in have else None),
            patch("engines.subprocess.run", run),
            patch("engines._npm_writable", return_value=npm_ok),
            patch("engines.socket.getaddrinfo", resolve),
            contextlib.redirect_stdout(out),
            contextlib.redirect_stderr(out),
        ):
            result = prepare(target)
        return result, calls, out.getvalue(), path, have

    def test_every_first_run(self):
        # Why: pilocal must start only when nothing is missing, never run sudo itself,
        # get the key only over an existing BatchMode ssh route, and never show it.
        tools = ("pi", "node", "bwrap", "brew")
        for platform, n, npm_ok, key, resolvable, ssh_ok, target in itertools.product(
            ("darwin", "linux"),
            range(1 << len(tools)),
            *[(False, True)] * 4,
            (8080, HUB),
        ):
            have = {t for i, t in enumerate(tools) if n >> i & 1}
            with self.subTest(
                platform=platform,
                have=sorted(have),
                npm=npm_ok,
                key=key,
                dns=resolvable,
                ssh=ssh_ok,
                target=target,
            ):
                result, calls, out, path, now = self.case(
                    platform, have, npm_ok, key, resolvable, ssh_ok, target
                )
                self.assertFalse(any("sudo" in " ".join(c) for c in calls))
                self.assertNotIn(SECRET, out + str(result))
                for c in calls:
                    if c[0] == "ssh":
                        self.assertIn("BatchMode=yes", c)
                linux = platform == "linux"
                if linux and not (
                    {"node", "bwrap"} <= have and ("pi" in have or npm_ok)
                ):
                    self.assertIn("sudo", result)
                if result is None:
                    self.assertIn("pi", now)
                    if linux:
                        self.assertTrue({"node", "bwrap"} <= now)
                    if target == HUB:
                        self.assertTrue(path.exists())
                    if target == HUB and not key:
                        self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600)
                elif target == HUB and "sudo" not in result and "pi" in now:
                    self.assertTrue(not resolvable or not ssh_ok)

    def test_cli_defaults(self):
        for argv, model in (
            (["pilocal"], "muse-glimmer"),
            (["pilocal", "--nemo"], MODELS[1]),
            (["pilocal", "--model", "muse-glimmer"], "muse-glimmer"),
        ):
            with (
                patch.object(sys, "argv", argv),
                patch("engines.prepare", return_value=None),
                patch("engines.box_error", return_value=None),
                patch("engines.chat", return_value=0) as chat,
            ):
                self.assertEqual(main(), 0)
            chat.assert_called_once_with(HUB, model)
        err = io.StringIO()
        with (
            patch.object(sys, "argv", ["pilocal", "code-1"]),
            patch("engines.prepare", return_value="run this once: sudo x"),
            contextlib.redirect_stderr(err),
            self.assertRaises(SystemExit) as stop,
        ):
            main()
        self.assertEqual(stop.exception.code, 2)
        self.assertIn("sudo x", err.getvalue())


if __name__ == "__main__":
    unittest.main()
