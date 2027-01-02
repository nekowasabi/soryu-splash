"""Interrupt the real workspace commit between two visible filesystem updates."""

import os
import signal
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

PROGRAM = (Path(__file__).resolve().parents[2] / "src/tools/commit.py").read_bytes()
INTERRUPT = b"""
import os, sys
from pathlib import Path

def interrupt(frame, event, arg):
    if frame.f_code.co_filename != '<commit>':
        return
    paths = [Path('first'), Path('later/second' if FAULT == 'move' else 'second')]
    remaining = [path for path in paths if path.read_bytes() == b'base']
    if len(remaining) == 1:
        sys.settrace(None)
        Path('neighbor').write_text(str(FAULT))
        if FAULT == 'move':
            Path('later').rename('renamed')
            os.kill(os.getpid(), signal.SIGKILL)
        elif FAULT:
            os.kill(os.getpid(), FAULT)
        else:
            remaining[0].write_bytes(b'concurrent')
        return
    return interrupt

if FAULT == 'open':
    original = open('first', 'r+b', buffering=0)
    second = Path('second').absolute()
    def write_late(event, args):
        if event == 'open' and args[0] == 'second' and not original.closed:
            if second.read_bytes() == b'winner':
                original.write(b'user')
                os.fsync(original.fileno())
                original.close()
                Path('neighbor').write_text(FAULT)
    sys.addaudithook(write_late)
else:
    sys.settrace(interrupt)
"""


class CommitTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name).resolve()
        self.work = root / "work"
        self.work.mkdir()
        self.base = root / "store/base"
        self.winner = root / "store/winner"
        for prefix, data in ((self.base, b"base"), (self.winner, b"winner")):
            (prefix / "work").mkdir(parents=True)
            (prefix / "ready").touch()
            for name in ("first", "second"):
                (prefix / "work" / name).write_bytes(data)
        stamp = self.work.stat()
        (self.base.parent / ".origin-base").write_text(f"{stamp.st_dev}:{stamp.st_ino}")
        for name in ("first", "second"):
            (self.work / name).write_bytes(b"base")

    def apply(self, fault=None, recover=False):
        code = PROGRAM
        if fault is not None:
            if isinstance(fault, int):
                fault = int(fault)
            code = (
                f"FAULT={fault!r}\n".encode()
                + INTERRUPT
                + (f"exec(compile({PROGRAM!r}, '<commit>', 'exec'))\n").encode()
            )
        command = [sys.executable, "-I", "-B", "-", self.base, self.winner, ""]
        if recover:
            command.append("recover")
        result = subprocess.run(
            command,
            cwd=self.work,
            input=code,
            capture_output=True,
            check=False,
            timeout=10,
        )
        if fault is not None:
            self.assertEqual(
                (self.work / "neighbor").read_text(), str(fault), result.stderr
            )
        return result

    def contents(self):
        return sorted((self.work / name).read_bytes() for name in ("first", "second"))

    def test_late_change_keeps_both_user_edits(self):
        self.assertNotEqual(self.apply(0).returncode, 0)
        self.assertEqual(self.contents(), [b"base", b"concurrent"])

    def test_write_through_open_file_while_checking_another_path(self):
        self.assertNotEqual(self.apply("open").returncode, 0)
        self.assertEqual(self.contents(), [b"base", b"user"])

    def test_user_attribute_added_after_checkpoint(self):
        path = self.work / "first"
        if sys.platform == "darwin":
            tool = "/usr/bin/xattr"
            key = "com.example.user-note"
            subprocess.run([tool, "-w", key, "note", path], check=True)
        else:
            key = "user.user-note"
            os.setxattr(path, key, b"note")
        self.assertNotEqual(self.apply().returncode, 0)
        self.assertEqual(self.contents(), [b"base", b"base"])
        if sys.platform == "darwin":
            note = subprocess.check_output([tool, "-p", key, path]).strip()
        else:
            note = os.getxattr(path, key)
        self.assertEqual(note, b"note")

    def test_cancellation_rolls_back(self):
        for sig in (signal.SIGTERM, signal.SIGINT):
            with self.subTest(signal=sig):
                self.assertNotEqual(self.apply(sig).returncode, 0)
                self.assertEqual(self.contents(), [b"base", b"base"])

    def test_recovery_prevents_a_late_request_for_the_same_winner(self):
        self.assertEqual(self.apply(recover=True).returncode, 3)
        self.assertNotEqual(self.apply().returncode, 0)
        self.assertEqual(self.contents(), [b"base", b"base"])

    def test_moved_parent_does_not_block_recovery_of_other_paths(self):
        for root in (self.work, self.base / "work", self.winner / "work"):
            (root / "later").mkdir()
            (root / "second").rename(root / "later/second")
        self.assertEqual(self.apply("move").returncode, -signal.SIGKILL)
        self.assertEqual(self.apply(recover=True).returncode, 1)
        self.assertEqual((self.work / "first").read_bytes(), b"base")
        self.assertEqual((self.work / "renamed/second").read_bytes(), b"base")
        (self.work / "renamed").rename(self.work / "later")
        self.assertEqual(self.apply(recover=True).returncode, 3)

    def test_recovery_alone_never_applies_a_winner(self):
        self.assertEqual(self.apply(signal.SIGKILL).returncode, -signal.SIGKILL)
        self.assertEqual(self.contents(), [b"base", b"winner"])
        for _ in range(2):
            self.assertEqual(self.apply(recover=True).returncode, 3)
            self.assertEqual(self.contents(), [b"base", b"base"])
            self.assertEqual(
                {p.name for p in self.work.iterdir()}, {"first", "second", "neighbor"}
            )

    def test_retry_recovers_kill_and_does_not_replay_after_later_edit(self):
        self.assertEqual(self.apply(signal.SIGKILL).returncode, -signal.SIGKILL)
        self.assertEqual(self.contents(), [b"base", b"winner"])
        for recover in (False, True, False):
            result = self.apply(recover=recover)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(self.contents(), [b"winner", b"winner"])
        (self.work / "first").write_bytes(b"base")
        self.assertEqual(self.apply(recover=True).returncode, 3)
        self.assertNotEqual(self.apply().returncode, 0)
        self.assertEqual(self.contents(), [b"base", b"winner"])
        self.assertEqual((self.work / "neighbor").read_text(), str(int(signal.SIGKILL)))


if __name__ == "__main__":
    unittest.main()
