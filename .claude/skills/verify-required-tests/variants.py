"""Compile isolated variants against the same sources and run the actual CLI."""

import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from replay import replay, run


def compile_at(root):
    target = root / "target"
    subprocess.run(
        [
            "cargo",
            "build",
            "--quiet",
            "--locked",
            "--offline",
            "--bin",
            "soryu",
            "--target-dir",
            target,
        ],
        cwd=root,
        check=True,
    )
    return target / "debug/soryu"


def check(base, repo):
    source = Path("src/solver/blind.rs")
    original = (repo / source).read_text()
    guard = 'if !required && matches!(reason, "unreadable" | "empty")'
    skipped = "suite.skipped.push(path.clone());"
    if original.count(skipped) != 1 or original.count(guard) != 1:
        raise RuntimeError("検査の取り込み処理とモデルの対応を見直してください")
    cases = ("large", "missing", "empty", "both_missing")
    if not all(ok for ok, _ in replay(base, cases).values()):
        raise RuntimeError("元の実装で対照が成立しません")
    with tempfile.TemporaryDirectory(prefix="required-tests-") as folder:
        root = Path(folder)
        for name in ["Cargo.toml", "Cargo.lock", "bench/tbench41/preflight.sh"]:
            (root / name).parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(repo / name, root / name)
        for path in (repo / "src").rglob("*"):
            if (
                path.suffix in (".rs", ".py", ".cpp")
                and path.is_file()
                and not path.is_symlink()
            ):
                target = root / path.relative_to(repo)
                target.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(path, target)

        print("壊し版　未実施の記録を取り除く", flush=True)
        (root / source).write_text(original.replace(skipped, ""))
        if run(compile_at(root), "large") != (False, "complete"):
            raise RuntimeError("実施されなかった検査の消失を見逃しました")

        print("旧規則　読み取れない必須テストを捨てる", flush=True)
        (root / source).write_text(
            original.replace(guard, guard.replace("!required && ", "")).replace(
                "for OriginalTest { path, required }", "for OriginalTest { path, .. }"
            )
        )
        results = replay(compile_at(root), cases[1:])
        if not all(result == (False, "complete") for result in results.values()):
            raise RuntimeError("旧規則の誤完了を再現できません")

    if (
        not all(ok for ok, _ in replay(base, cases).values())
        or original != (repo / source).read_text()
    ):
        raise RuntimeError("作業ツリーの対照結果またはソースが変わりました")
    print("壊し版を検出し、元の実装で対照を再確認しました")


if __name__ == "__main__":
    check(Path(sys.argv[1]).resolve(strict=True), Path.cwd())
