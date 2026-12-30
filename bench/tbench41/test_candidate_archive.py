import json
import subprocess
import sys
import tempfile
import unittest
import uuid
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock

from candidate_archive import COLLECT, restore, save, validate


class ArchiveTest(unittest.IsolatedAsyncioTestCase):
    def test_reject_unpublished_paths_and_links(self):
        for path in (
            "/app/",
            "/app/../tests/test.py",
            "/app/.env",
            "/tests/data",
            "/results/key.pem",
        ):
            with self.subTest(path=path), self.assertRaises(ValueError):
                validate([path])
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            (root / "file").write_bytes(b"abc")
            (root / "file").chmod(0o751)
            (root / "link").symlink_to(root)
            for path, size, success in [
                (root / "file", 3, True),
                (root / "file", 2, False),
                (root / "link/file", 3, False),
            ]:
                result = subprocess.run(
                    [sys.executable, "-ISB", "-c", COLLECT, str(path), str(size)],
                    capture_output=True,
                    check=False,
                )
                self.assertEqual(result.returncode == 0, success)
                if success:
                    self.assertEqual(result.stdout.strip(), b"file:751:YWJj")

    async def test_empty_is_distinct_from_missing_and_corruption_stops_restore(self):
        paths = ["/app/empty", "/results/absent"]
        env = AsyncMock()
        env.exec.side_effect = [
            SimpleNamespace(return_code=0),
            SimpleNamespace(return_code=0, stdout="file:640:"),
            SimpleNamespace(return_code=0, stdout="missing"),
        ]
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp) / "candidate"
            await save(
                env,
                f"/tmp/.soryu-ws/{uuid.uuid4()}",
                str(uuid.uuid4()),
                paths,
                directory,
            )
            files = json.loads((directory / "manifest.json").read_text())["files"]
            self.assertEqual(files["/app/empty"]["size"], 0)
            self.assertIsNone(files["/results/absent"])
            (directory / "0").write_bytes(b"not empty")
            with self.assertRaises(ValueError):
                await restore(env, paths, directory)
            env.upload_file.assert_not_awaited()

    def test_equal_zero_scores_cannot_hide_broken_restore(self):
        from replay_candidates import verify_artifacts

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            submitted = root / "artifacts/app/answer"
            submitted.parent.mkdir(parents=True)
            submitted.write_bytes(b"wrong")
            manifest = root / "manifest.json"
            manifest.write_text(
                json.dumps({"files": {"/app/answer": {"sha256": "0" * 64}}})
            )
            with self.assertRaisesRegex(ValueError, "内容"):
                verify_artifacts(root, root, ["/app/answer"])
            manifest.write_text(json.dumps({"files": {"/app/answer": None}}))
            with self.assertRaisesRegex(ValueError, "有無"):
                verify_artifacts(root, root, ["/app/answer"])

    def test_dependency_change_requires_only_pinned_separate_static_artifacts(self):
        from replay_candidates import static_verifier

        with tempfile.TemporaryDirectory() as tmp:
            trial = Path(tmp)
            artifacts = trial / "artifacts"
            published = artifacts / "logs/artifacts"
            published.mkdir(parents=True)
            manifest = [
                {"source": name, "status": "ok"}
                for name in ["/logs/artifacts", "/results/out.csv"]
            ]
            (artifacts / "manifest.json").write_text(json.dumps(manifest))
            verifier = {
                "environment_mode": "separate",
                "environment": {"docker_image": "local/task@sha256:" + "a" * 64},
            }
            task = {"artifacts": ["/results/out.csv"], "verifier": verifier}
            self.assertTrue(static_verifier(task, trial))
            self.assertFalse(
                static_verifier(
                    task | {"verifier": verifier | {"environment_mode": "same"}}, trial
                )
            )
            self.assertFalse(
                static_verifier(
                    task
                    | {
                        "verifier": verifier
                        | {"environment": {"docker_image": "local/task:latest"}}
                    },
                    trial,
                )
            )
            self.assertFalse(
                static_verifier(task | {"artifacts": ["/results/code.py"]}, trial)
            )
            (published / "extra").touch()
            self.assertFalse(static_verifier(task, trial))
