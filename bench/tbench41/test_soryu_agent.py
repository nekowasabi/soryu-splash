import asyncio
import json
import os
import shutil
import subprocess
import tempfile
import unittest
import uuid
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock, patch

from experiment import configure, settings
from pi_local_agent import Bridge, SoryuAgent, usage


async def call(port, token, command, isolated=None):
    payload = json.dumps(
        {"command": command, "timeout": 2, "isolated": isolated}
    ).encode()
    reader, writer = await asyncio.open_connection("127.0.0.1", port)
    writer.write(
        f"POST /tool HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {len(payload)}\r\n\r\n".encode()
        + payload
    )
    await writer.drain()
    response = await asyncio.wait_for(reader.read(), 3)
    writer.close()
    await writer.wait_closed()
    return response


class BridgeTest(unittest.IsolatedAsyncioTestCase):
    async def test_preflight_does_not_claim_a_broken_clone_matches(self):
        result = SimpleNamespace(return_code=1, stdout="Main:\n/usr/bin/python3\n")
        bridge = Bridge(SimpleNamespace(exec=AsyncMock(return_value=result)))
        self.assertIn(
            "Checker (empty workspace): unavailable", await bridge.preflight()
        )
        result.return_code = 0
        result.stdout += "soryu-mounted:python3 -IB startup failed"
        self.assertIn("startup failed", await bridge.preflight())

    @unittest.skipUnless(
        os.environ.get("FREECAD_PUBLIC_IMAGE"), "FreeCAD の公開イメージが未指定です"
    )
    async def test_freecad_import_in_public_clone(self):
        async def execute(command):
            proc = await asyncio.create_subprocess_exec(
                "container",
                "run",
                "--rm",
                os.environ["FREECAD_PUBLIC_IMAGE"],
                "bash",
                "-c",
                command,
                stdout=asyncio.subprocess.PIPE,
            )
            stdout, _ = await proc.communicate()
            return SimpleNamespace(return_code=proc.returncode, stdout=stdout.decode())

        facts = await Bridge(SimpleNamespace(exec=execute)).preflight()
        self.assertIn("/app=writable", facts)
        self.assertIn("1 png", facts)
        self.assertIn("FreeCAD import verified under python3 -IB", facts)
        self.assertIn("FREECAD_LIB", facts)

    async def test_session_auth_and_isolation(self):
        environment = SimpleNamespace(
            exec=AsyncMock(
                return_value=SimpleNamespace(return_code=0, stdout="ok", stderr="")
            )
        )
        one = Bridge(environment)
        two = Bridge(environment)
        async with await asyncio.start_server(one.handle, "127.0.0.1", 0) as server:
            port = server.sockets[0].getsockname()[1]
            self.assertNotIn(port, (8080, 5800))
            for token, code in [(two.token, 403), (one.token, 200)]:
                response = await call(port, token, "pwd")
                self.assertTrue(response.startswith(f"HTTP/1.1 {code} ".encode()))
        environment.exec.assert_awaited_once()
        self.assertIn("timeout -k 3 2", environment.exec.await_args.args[0])
        self.assertFalse(one.pending)

    async def test_clone_runs_while_main_is_busy_and_mount_errors_fail_closed(self):
        started, release = asyncio.Event(), asyncio.Event()

        async def execute(script):
            if "unshare" not in script:
                started.set()
                await release.wait()
            if "not-mounted" in script:
                return SimpleNamespace(
                    return_code=127, stdout="", stderr="setpriv: " + bridge.token
                )
            stdout = "soryu-mounted:isolated" if "mounted-ok" in script else ""
            return SimpleNamespace(return_code=0, stdout=stdout, stderr="")

        bridge = Bridge(SimpleNamespace(exec=execute))
        async with await asyncio.start_server(bridge.handle, "127.0.0.1", 0) as server:
            port = server.sockets[0].getsockname()[1]

            main = asyncio.create_task(call(port, bridge.token, "busy"))
            try:
                await asyncio.wait_for(started.wait(), 2)
                clone = str(uuid.uuid4())
                response = await call(port, bridge.token, "mounted-ok", clone)
                self.assertEqual(
                    json.loads(response.split(b"\r\n\r\n")[1])["stdout"], "isolated"
                )
                with self.assertLogs("pi_local_agent", level="WARNING") as captured:
                    failed = await call(port, bridge.token, "not-mounted", clone)
                self.assertIn("stage=setpriv exit=127", captured.output[0])
                self.assertNotIn(bridge.token, captured.output[0])
                self.assertTrue(failed.startswith(b"HTTP/1.1 502 "))
                self.assertEqual(
                    json.loads(failed.split(b"\r\n\r\n")[1]),
                    {"failure": "setpriv", "exit": 127},
                )
                self.assertNotIn(bridge.token.encode(), failed)
            finally:
                release.set()
                await main

    @unittest.skipUnless(
        os.environ.get("GSEA_PUBLIC_IMAGE"), "GSEA の公開イメージが未指定です"
    )
    def test_gsea_public_clone_starts_python_on_apple_container(self):
        bridge = Bridge(None)
        clone = str(uuid.uuid4())
        folder = f"{bridge.store}/iso-{clone}"
        command = bridge.command(
            {
                "isolated": clone,
                "command": 'python -c \'assert open("data/Full_dataset_curated.xlsx", "rb").read(2) == b"PK"; print(1)\'',
            }
        )
        result = subprocess.run(
            [
                "container",
                "run",
                "--rm",
                os.environ["GSEA_PUBLIC_IMAGE"],
                "bash",
                "-ec",
                f"mkdir -p {folder}/root/tmp {folder}/root/results; cp -a /app {folder}/work; {command}",
            ],
            check=False,
            capture_output=True,
            text=True,
            timeout=60,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "soryu-mounted:1")

    @unittest.skipUnless(
        os.environ.get("TELECOM_PUBLIC_IMAGE"), "通信課題の公開イメージが未指定です"
    )
    def test_read_only_public_data_is_searchable_only_on_the_clone(self):
        bridge = Bridge(None)
        clone, base, final = [str(uuid.uuid4()) for _ in range(3)]
        folder = f"{bridge.store}/iso-{clone}"

        def transaction(operation, key, isolated=None):
            script = f"operation={operation}\nkey={key}\ndest={folder}\nsrc={bridge.store}/{key}\n"
            if operation == "spawn":
                script += 'mkdir -p "$dest/root/tmp"; cp -a "$src/work" "$dest/work"'
            else:
                script += 'mkdir -p "$src/work"; cp -a data "$src/work/"'
            return bridge.command(
                {"transaction": True, "isolated": isolated, "command": script}
            )

        read = "set -o pipefail; sha256sum data/*.csv | sha256sum"
        isolated = bridge.command({"isolated": clone, "command": read})
        script = f"""set -e
test "$(stat -c %a data)" = 444
{read}
({transaction("checkpoint", base)})
({transaction("spawn", base)})
{isolated}
({transaction("checkpoint", final, clone)})
test "$(stat -c %a {bridge.store}/{final}/work/data)" = 444
test "$(stat -c %a data)" = 444
"""
        output = subprocess.check_output(
            [
                "container",
                "run",
                "--rm",
                os.environ["TELECOM_PUBLIC_IMAGE"],
                "bash",
                "-c",
                script,
            ],
            text=True,
            timeout=60,
        )
        main, branch = output.splitlines()
        self.assertEqual(branch, "soryu-mounted:" + main)

    def test_blind_clone_sees_public_input_without_grading_files(self):
        image = "soryu-falsifier-probe:local"
        if (
            not shutil.which("docker")
            or subprocess.run(
                ["docker", "image", "inspect", image], capture_output=True, check=False
            ).returncode
        ):
            self.skipTest("検査用 Docker イメージがありません")
        bridge = Bridge(None)
        clone = str(uuid.uuid4())
        folder = f"{bridge.store}/iso-{clone}"
        command = bridge.command(
            {
                "isolated": clone,
                "command": """set -e
grep public /app/input
test "$(cat input)" = public
for path in /tests /verifier /logs /solution /oracle /artifacts /tmp/.soryu-ws; do
    test ! -e "$path"
done
mkdir -p /results
printf checked > /results/output""",
            }
        )
        fixture = f"""set -e
mkdir -p {folder}/work {folder}/root/tmp
echo public > {folder}/work/input
for path in /tests /verifier /logs /solution /oracle /artifacts {bridge.store}/sibling; do
    mkdir -p "$path"
    echo dummy > "$path/grading"
done
{command}
test "$(cat {folder}/root/results/output)" = checked"""
        paths = [
            "/app",
            "/tests",
            "/verifier",
            "/logs",
            "/solution",
            "/oracle",
            "/artifacts",
        ]
        for setup in ["", f"mkdir -p /results {folder}/root/results"]:
            mounts = paths + (["/results"] if setup else [])
            result = subprocess.run(
                [
                    "docker",
                    "run",
                    "--rm",
                    "--pull=never",
                    "--network=none",
                    "--user=65534:65534",
                    *(f"--tmpfs={path}:uid=65534,gid=65534" for path in mounts),
                    "--cap-drop=ALL",
                    "--security-opt=seccomp=unconfined",
                    "--security-opt=no-new-privileges",
                    "--workdir=/app",
                    image,
                    "bash",
                    "-c",
                    setup + "\n" + fixture,
                ],
                timeout=20,
                check=False,
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout, "soryu-mounted:public\n")

    async def test_checks_are_stored_separately_from_interactive_events(self):
        evidence = {
            "phase": "blind",
            "suite": {"checks": [{"command": "printf x\nexit 42"}]},
            "results": [{"code": 42}],
        }
        stream = asyncio.StreamReader()
        for kind, data in [
            ("check_evidence", evidence),
            ("solver", {"phase": "gate"}),
            ("outcome", {"status": "complete"}),
        ]:
            stream.feed_data(json.dumps({"kind": kind, "data": data}).encode() + b"\n")
        stream.feed_eof()
        proc = SimpleNamespace(
            stdin=Mock(drain=AsyncMock()),
            stdout=stream,
            wait=AsyncMock(return_value=0),
            returncode=0,
        )
        with (
            tempfile.TemporaryDirectory() as directory,
            patch.dict(os.environ, SORYU_SPLASH_SOCKET="/unused"),
            patch("asyncio.create_subprocess_exec", return_value=proc),
        ):
            logs = Path(directory)
            job = logs / "test"
            with patch.dict(
                os.environ,
                SORYU_EFFORT="xhigh",
                SORYU_TEMPERATURE="1.0",
                SORYU_TRIAL_MINUTES="120",
                SORYU_EXTEND="1",
                SORYU_THINKING_BUDGET="24576",
                SORYU_TURN_MULTIPLIER="2",
            ):
                configure(job)
                config = (logs / "test.agent.json").read_text()
                job.mkdir()
                (job / "config.json").write_text(config)
                configure(job)
                with (
                    patch.dict(os.environ, SORYU_TRIAL_MINUTES="15"),
                    self.assertRaises(ValueError),
                ):
                    configure(job)
            saved = json.loads(config)["agents"][0]
            self.assertEqual(saved["override_timeout_sec"], 7200)
            agent = SoryuAgent(logs_dir=logs, **saved["kwargs"])
            agent.cwd = "/app"
            environment = SimpleNamespace(
                exec=AsyncMock(
                    return_value=SimpleNamespace(
                        return_code=0, stdout="Main:\npython3\nsoryu-mounted:python3"
                    )
                )
            )
            await agent.run("private instruction", environment, SimpleNamespace())
            trial = json.loads(proc.stdin.write.call_args.args[0])
            self.assertEqual(trial["effort"], "xhigh")
            self.assertEqual(trial["temperature"], 1)
            self.assertEqual(trial["minutes"], 120)
            self.assertTrue(trial["extend_on_improvement"])
            self.assertEqual(trial["thinking_token_budget"], 24576)
            self.assertEqual(trial["turn_multiplier"], 2)
            self.assertEqual(trial["instruction"], "private instruction")
            self.assertIn("same runtimes as main", trial["capabilities"])
            self.assertEqual(json.loads((logs / "checks.jsonl").read_text()), evidence)
            self.assertEqual(
                json.loads((logs / "events.jsonl").read_text()),
                {"kind": "solver", "data": {"phase": "gate"}},
            )

    async def test_capture_keeps_later_checkpoints_after_a_failed_candidate(self):
        stream = asyncio.StreamReader()
        lost, saved, checkpoint = [str(uuid.uuid4()) for _ in range(3)]
        for cid, key in [(lost, None), (saved, checkpoint)]:
            data = {"phase": "candidate_end", "candidate_id": cid, "checkpoint": key}
            stream.feed_data(
                json.dumps({"kind": "solver", "data": data}).encode() + b"\n"
            )
        stream.feed_data(b'{"kind":"outcome","data":{"status":"partial"}}\n')
        stream.feed_eof()
        proc = SimpleNamespace(
            stdin=Mock(drain=AsyncMock()),
            stdout=stream,
            wait=AsyncMock(return_value=2),
            returncode=2,
        )
        with (
            tempfile.TemporaryDirectory() as directory,
            patch.dict(os.environ, SORYU_SPLASH_SOCKET="/unused"),
            patch("asyncio.create_subprocess_exec", return_value=proc),
            patch("pi_local_agent.BINARY", Path(__file__)),
            patch("candidate_archive.dependencies", return_value="unchanged"),
            patch("candidate_archive.save", new_callable=AsyncMock) as save,
        ):
            root = Path(directory)
            (root / "task.toml").write_text('artifacts = ["/app/answer"]')
            env = SimpleNamespace(
                environment_dir=root / "environment",
                task_env_config=SimpleNamespace(docker_image="test-image"),
                exec=AsyncMock(
                    return_value=SimpleNamespace(
                        return_code=0, stdout="soryu-mounted:python3"
                    )
                ),
            )
            agent = SoryuAgent(
                logs_dir=root,
                experiment=settings(
                    {"SORYU_CAPTURE_CANDIDATES": "1", "SORYU_TRIAL_MINUTES": "30"}
                ),
            )
            agent.cwd = "/other"
            with self.assertRaises(ValueError):
                await agent.run("private instruction", env, SimpleNamespace())
            agent.cwd = "/app"
            await agent.run("private instruction", env, SimpleNamespace())
            save.assert_awaited_once()
            self.assertEqual(
                save.await_args.args[2:],
                (checkpoint, ["/app/answer"], root / "candidates" / saved),
            )
            metadata = (root / "capture.json").read_text()
            self.assertNotIn("private instruction", metadata)
            self.assertEqual(
                json.loads(metadata)["archive_errors"][0]["candidate_id"], lost
            )
            self.assertEqual(len(json.loads(metadata)["binary_sha256"]), 64)

    def test_budget_defaults_resume_existing_experiments(self):
        defaults = {"SORYU_THINKING_BUDGET": "12288", "SORYU_TURN_MULTIPLIER": "1"}
        self.assertEqual(settings({}), settings(defaults))
        self.assertNotIn("thinking_token_budget", settings({}))
        self.assertNotIn("turn_multiplier", settings({}))
        for name in ("SORYU_THINKING_BUDGET", "SORYU_TURN_MULTIPLIER"):
            with self.assertRaises(ValueError):
                settings({name: "0"})

    def test_single_track_is_an_independent_condition(self):
        self.assertEqual(settings({}), settings({"SORYU_SINGLE_TRACK": "0"}))
        single = {"SORYU_SINGLE_TRACK": "1"}
        self.assertEqual(settings(single), settings({}) | {"single_track": True})
        for option in (
            {"SORYU_TURN_MULTIPLIER": "2"},
            {"SORYU_EXTEND": "1"},
            {"SORYU_SINGLE_TRACK": "2"},
        ):
            with self.assertRaises(ValueError):
                settings(single | option)

    def test_archive_reserves_time_outside_generation(self):
        with self.assertRaises(ValueError):
            settings({"SORYU_CAPTURE_CANDIDATES": "1"})
        with (
            tempfile.TemporaryDirectory() as tmp,
            patch.dict(
                os.environ, SORYU_TRIAL_MINUTES="30", SORYU_CAPTURE_CANDIDATES="1"
            ),
        ):
            configure(Path(tmp) / "capture")
            agent = json.loads((Path(tmp) / "capture.agent.json").read_text())[
                "agents"
            ][0]
            self.assertEqual(agent["override_timeout_sec"], 1860)
            self.assertEqual(agent["kwargs"]["experiment"]["minutes"], 30)

    def test_native_usage(self):
        event = {
            "data": {
                "usage": {
                    "prompt_tokens": 400,
                    "completion_tokens": 11,
                    "prompt_tokens_details": {"cached_tokens": 352},
                    "completion_tokens_details": {"reasoning_tokens": 3},
                },
                "timings": {"prompt_ms": 20, "predicted_ms": 55},
                "finish_reason": "tool_calls",
                "max_tokens": 16384,
                "thinking_token_budget": 12288,
                "effort": "high",
                "temperature": 1.0,
                "top_p": 0.95,
                "top_k": 64,
            }
        }
        measured = usage(event)
        self.assertEqual(
            (measured["temperature"], measured["top_p"], measured["top_k"]),
            (1.0, 0.95, 64),
        )
        self.assertEqual(
            (measured["cached_tokens"], measured["context_limit"], measured["sec"]),
            (352, 262144, 0.075),
        )
