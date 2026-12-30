"""GPU 取得前に、実験に使うコードの差分と実行ファイル・モデルの版を固定する。"""

import argparse
import hashlib
import json
import os
import subprocess
from pathlib import Path

from evaluation_plan import PLAN_SHA256
from experiment import settings

ROOT = Path(__file__).resolve().parents[2]
SOURCES = (
    "Cargo.toml",
    "Cargo.lock",
    "build.rs",
    "src",
    "tests",
    "README.md",
    "bench/tbench41",
    "bench/isolated_splash.py",
    "bench/practical.py",
    "scripts/start-splash-soryu.sh",
    "scripts/tbench.sh",
)


def sha256_file(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def source_patch(repo):
    def git(*args):
        return subprocess.check_output(["git", *args], cwd=repo)

    head = git("rev-parse", "HEAD").decode().strip()
    patch = bytearray(git("diff", "--binary", head, "--", *SOURCES))
    for name in git(
        "ls-files", "-z", "--others", "--exclude-standard", "--", *SOURCES
    ).split(b"\0"):
        if not name:
            continue
        path = Path(os.fsdecode(name))
        if path.suffix not in {".rs", ".py", ".sh", ".cpp"} or any(
            part.startswith(".") for part in path.parts
        ):
            continue
        if (repo / path).is_symlink():
            raise ValueError(f"実行対象のリンクを保存できません {path}")
        result = subprocess.run(
            ["git", "diff", "--no-index", "--binary", "--", "/dev/null", path],
            cwd=repo,
            stdout=subprocess.PIPE,
            check=False,
        )
        if result.returncode != 1:
            raise ValueError(f"未追跡ファイルを保存できません {path}")
        patch.extend(result.stdout)
    return head, bytes(patch)


def capture_snapshot(output, binary, splash, models):
    output.mkdir(mode=0o700, parents=True)
    head, patch = source_patch(ROOT)
    (output / "source.patch").write_bytes(patch)
    files = [binary, splash, splash.parent / "engine/splash"]
    for model in models:
        weights = sorted(p for p in model.rglob("*") if p.is_file())
        if not weights:
            raise ValueError(f"モデルが見つかりません {model}")
        files.extend(weights)
    hashes = {str(path): sha256_file(path) for path in files}
    manifest = {
        "head": head,
        "patch_sha256": hashlib.sha256(patch).hexdigest(),
        "evaluation_sha256": PLAN_SHA256,
        "binary_sha256": hashes[str(binary)],
        "files": hashes,
        "settings": settings(os.environ),
    }
    (output / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--binary", type=Path, default=ROOT / "target/release/soryu")
    parser.add_argument("--splash", type=Path, required=True)
    parser.add_argument("--models", type=Path, nargs="+", required=True)
    args = parser.parse_args()
    capture_snapshot(args.output, args.binary, args.splash, args.models)
