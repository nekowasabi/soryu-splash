"""隔離した実デーモンで、推論前のセッション作成を観測する。"""

import json
import os
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path


def probe(binary, first):
    with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
        base = Path(tmp).resolve()
        projects = base / "projects"
        for project in ("A", "B"):
            (projects / project).mkdir(parents=True)
        state = base / "state"
        socket = state / "api.sock"
        token = "project-admission-test-only-token"
        env = dict(
            os.environ,
            SORYU_HOME=str(state),
            SORYU_SOCKET=str(socket),
            SORYU_TOKEN=token,
        )
        env.pop("SORYU_PRE_TOOL_USE", None)
        root = projects if first == "shared" else projects / first
        proc = subprocess.Popen(
            [binary, "serve", "--root", root, "--splash-socket", base / "unused.sock"],
            env=env,
        )
        try:
            for _ in range(200):
                if socket.exists():
                    break
                if proc.poll() is not None:
                    raise RuntimeError("デーモンの起動に失敗")
                time.sleep(0.025)

            def create(project):
                work = projects / project
                result = subprocess.check_output(
                    [
                        "curl",
                        "--silent",
                        "--show-error",
                        "--max-time",
                        "5",
                        "--unix-socket",
                        str(socket),
                        "-H",
                        "Authorization: Bearer " + token,
                        "-H",
                        "Content-Type: application/json",
                        "--data",
                        json.dumps({"workdir": str(work)}),
                        "-w",
                        "\\n%{http_code}",
                        "http://localhost/v1/sessions",
                    ],
                    text=True,
                )
                body, status = result.rsplit("\n", 1)
                data = json.loads(body)
                print(project, status, data.get("id") or data.get("error"), flush=True)
                if first != "shared" and first != project:
                    if (
                        status != "400"
                        or data.get("error", {}).get("message")
                        != "workdir outside authorized root"
                    ):
                        raise RuntimeError(
                            "単一ルートの対照で想定した拒否を確認できません"
                        )
                    return None
                if (
                    status != "201"
                    or data.get("workdir") != str(work)
                    or not data.get("id")
                ):
                    raise RuntimeError("登録ルート内のセッション作成に失敗しました")
                return data["id"]

            with ThreadPoolExecutor(max_workers=7) as pool:
                ids = list(pool.map(create, "AAABBBB"))
            accepted = [sid for sid in ids if sid is not None]
            if len(set(accepted)) != len(accepted):
                raise RuntimeError("セッションIDが重複しています")
            return None not in ids
        finally:
            proc.terminate()
            proc.wait(timeout=5)


if __name__ == "__main__":
    import argparse

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("root", choices=["A", "B", "shared", "all"])
    args = parser.parse_args()
    binary = args.binary.resolve()
    if args.root == "all":
        if [probe(binary, root) for root in ("A", "B", "shared")] != [
            False,
            False,
            True,
        ]:
            sys.exit("単一ルートと共通ルートの結果が一致しません")
    else:
        sys.exit(0 if probe(binary, args.root) else 1)
