import subprocess
import tempfile
import unittest
from pathlib import Path

from snapshot import source_patch


class SnapshotTest(unittest.TestCase):
    def test_tracked_and_untracked_sources_restore_without_secrets(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            def git(*args, **kwargs):
                return subprocess.check_output(["git", *args], cwd=root, **kwargs)

            git("init", "-q")
            (root / "src").mkdir()
            tracked = root / "src/lib.rs"
            tracked.write_text("before")
            git("add", "src")
            git(
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.org",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qm",
                "fixture",
            )
            tracked.write_text("after")
            (root / "src/new.rs").write_text("module")
            (root / "src/.env").write_text("not-a-real-secret")
            head, patch = source_patch(root)
            self.assertEqual(head, git("rev-parse", "HEAD").decode().strip())
            self.assertNotIn(b"not-a-real-secret", patch)
            git("apply", "--cached", input=patch)
            self.assertEqual(git("show", ":src/new.rs"), b"module")
            self.assertEqual(git("show", ":src/lib.rs"), b"after")
