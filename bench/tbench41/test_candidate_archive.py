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
            "/app/tests/check.py",
            "/results/hidden_tests/expected.json",
            "/app/credentials.json",
            "/app/secret.PEM",
            "/app/verifier/grade.py",
            "/results/id_ecdsa",
            "/app/private_test_data.json",
            "/app/credentials_backup.json",
            "/app/secret_key.txt",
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

    async def test_secrets_are_not_written_as_public_artifacts(self):
        import base64

        validate(["/app/test_output.txt"])
        for data in (
            b"-----BEGIN PRIVATE KEY-----",
            b"access_token=not-a-real-secret",
            b"Authorization: Bearer sample",
            b'{"password":"abc"}',
        ):
            env = AsyncMock()
            env.exec.side_effect = [
                SimpleNamespace(return_code=0),
                SimpleNamespace(return_code=0, stdout="file:640:YWJj"),
                SimpleNamespace(
                    return_code=0,
                    stdout="file:600:" + base64.b64encode(data).decode(),
                ),
            ]
            with tempfile.TemporaryDirectory() as tmp:
                directory = Path(tmp) / "candidate"
                with self.assertRaises(ValueError):
                    await save(
                        env,
                        f"/tmp/.soryu-ws/{uuid.uuid4()}",
                        str(uuid.uuid4()),
                        ["/app/test_output.txt", "/app/answer"],
                        directory,
                    )
                self.assertFalse(directory.exists())

    async def test_only_package_names_and_versions_cross_the_boundary(self):
        from candidate_archive import dependency_diff, packages

        env = AsyncMock()
        env.exec.return_value = SimpleNamespace(
            return_code=0, stdout='[["sample", "2.1"], ["new", "1.0"]]'
        )
        before = [("old", "1.2"), ("sample", "2.0")]
        self.assertEqual(
            dependency_diff(before, await packages(env)),
            {"added": [("new", "1.0"), ("sample", "2.1")], "removed": before},
        )
        for row in [
            ["name", "https://example.invalid/secret"],
            ["../tests", "1.0"],
            ["name", "1.0", "private"],
        ]:
            env.exec.return_value.stdout = json.dumps([row])
            with self.assertRaises(ValueError):
                await packages(env)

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

    async def collect_primary(self, root, checkpoint, *, missing_end=False):
        from candidate_archive import collect, dependency_hash

        cid = str(uuid.uuid4())
        start = {
            "phase": "candidate_start",
            "mode": "Primary",
            "parent_id": None,
            "max_turns": 32,
            "remaining_ms": 5000,
            "max_tokens": 16384,
            "thinking_token_budget": 12288,
        }
        end = {
            "phase": "candidate_end",
            "checkpoint": checkpoint,
            "stop_reason": "answer" if checkpoint else "interrupted",
            "disposition": "selected" if checkpoint else "interrupted",
            "elapsed_ms": 100,
        }
        phases = [start, {"phase": "gate"}, end] if checkpoint else [start, end]
        if missing_end:
            phases.pop()
        events = [
            {"kind": "solver", "data": {"candidate_id": cid, **data}} for data in phases
        ]
        outputs = ["[]", "file:600:YWJj"]
        if checkpoint:
            outputs.insert(1, "")
        env = AsyncMock()
        env.exec.side_effect = [
            SimpleNamespace(return_code=0, stdout=x) for x in outputs
        ]
        bridge = SimpleNamespace(
            environment=env,
            store=f"/tmp/.soryu-ws/{uuid.uuid4()}",
            baseline=[],
            changes={checkpoint: {"added": [("new", "1.0")], "removed": []}},
        )
        metadata = {"trial_id": str(uuid.uuid4()), "dependencies": dependency_hash([])}
        await collect(bridge, ["/app/answer"], root, events, metadata)
        return cid, events, metadata

    async def test_interrupted_primary_is_saved_but_cannot_enter_comparison(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cid, _, metadata = await self.collect_primary(root, None)
            self.assertEqual((root / cid / "0").read_bytes(), b"abc")
            record = json.loads((root / cid / "manifest.json").read_text())
            self.assertEqual(record["gate_count"], 0)
            self.assertIsNone(record["checkpoint"])
            self.assertEqual(metadata["archive_errors"][0]["candidate_id"], cid)

    async def test_terminated_process_does_not_lose_an_unchecked_primary(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cid, _, metadata = await self.collect_primary(root, None, missing_end=True)
            self.assertEqual((root / cid / "0").read_bytes(), b"abc")
            record = json.loads((root / cid / "manifest.json").read_text())
            self.assertEqual(record["stop_reason"], "missing_end")
            self.assertTrue(metadata["archive_errors"])

    async def test_replay_detects_transient_change_and_tampered_budget(self):
        from replay_candidates import verify_records

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cid, events, metadata = await self.collect_primary(root, str(uuid.uuid4()))
            self.assertFalse(metadata["archive_errors"])
            self.assertEqual(metadata["dependencies"], metadata["dependencies_after"])
            self.assertTrue(metadata["dependencies_changed"])
            self.assertTrue(verify_records(root, metadata, events, [cid]))
            without_trial = metadata.copy()
            without_trial.pop("trial_id")
            with self.assertRaises(ValueError):
                verify_records(root, without_trial, events, [cid])
            events[0]["data"]["max_turns"] = 99
            with self.assertRaises(ValueError):
                verify_records(root, metadata, events, [cid])
            events[0]["data"]["max_turns"] = 32
            path = root / cid / "manifest.json"
            data = json.loads(path.read_text())
            data["dependency_diff"]["added"] = []
            path.write_text(json.dumps(data))
            with self.assertRaises(ValueError):
                verify_records(root, metadata, events, [cid])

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
            published.rename(artifacts / "empty")
            self.assertFalse(static_verifier(task, trial))
            (artifacts / "empty").rename(published)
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
