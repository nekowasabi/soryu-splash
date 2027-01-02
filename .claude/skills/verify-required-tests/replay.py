"""Run automatic search with frozen public tests and scripted inference."""

import json
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[3] / "bench"))
from ooda_demo import fixture

REQUEST = (
    "Implement api.py with score() returning 7. Both existing tests test_a.py and "
    "test_b.py are mandatory. Never claim completion if either cannot run."
)
TEST = """import unittest
from api import score
class T(unittest.TestCase):
    def test_score(self): self.assertEqual(score(), 7)
"""
CASES = {
    "pass": (TEST, TEST),
    "failed": (TEST, TEST.replace("score(), 7", "score(), 8")),
    "unknown": (TEST, "# no tests\n"),
    "large": (TEST, "#" * 40000),
    "missing": (TEST, None),
    "first_missing": (None, TEST),
    "empty": (TEST, ""),
    "both_missing": (None, None),
}
NAMES = ("test_a.py", "test_b.py")


def run(exe, case):
    files = dict(zip(NAMES, CASES[case], strict=True))
    with fixture(exe, files) as (work, env):
        proc = subprocess.run(
            [exe, "--mode", "json", "-p", REQUEST],
            cwd=work,
            env=env,
            capture_output=True,
            check=False,
            text=True,
            timeout=45,
        )
        if not (work / "api.py").is_file():
            raise RuntimeError(f"{case} で候補が反映されませんでした")
        return observe(
            case,
            proc.returncode,
            [json.loads(line) for line in proc.stdout.splitlines()],
        )


def observe(case, code, records):
    solver = [e["data"] for e in records if e["type"] == "solver"]
    status = next(e["data"]["status"] for e in records if e["type"] == "result")
    if (status, code) not in {("partial", 2), ("complete", 0)} or not any(
        e["phase"] == "yield_search" for e in solver
    ):
        raise RuntimeError(f"{case} で通常実行の探索を再現できません")
    restored = next(e for e in solver if e["phase"] == "restore")
    chosen = next(
        e
        for e in reversed(solver)
        if e["phase"] == "gate" and e["family"] == restored["family"]
    )
    if (
        restored["family"] != "second"
        or not chosen["verified"]
        or restored["status"] != status
    ):
        raise RuntimeError(f"{case} で選ばれた候補の検証状態を特定できません")

    # A generated check cannot stand in for a named original, even if its ID matches.
    verdict = chosen["verdict"]
    receipts = {name: "未実施" for name in verdict.get("skipped", [])}
    for c in verdict["checks"]:
        if c["kind"] == "existing_test" and c["tier"] == "HardInvariant":
            receipts[c["id"]] = (
                "判定不能"
                if c["inconclusive"]
                else "合格"
                if c["code"] == 0
                else "不合格"
            )
    expected = {
        name: "合格" if source else "未実施"
        for name, source in zip(NAMES, CASES[case], strict=True)
    }
    overrides = {"failed": "不合格", "unknown": "判定不能", "large": "未実施"}
    if case in overrides:
        expected["test_b.py"] = overrides[case]
    unavailable = {
        e["id"]: e["reason"] for e in solver if e["phase"] == "test_unavailable"
    }
    reasons = {"empty": "empty", "large": "oversize"}
    ok = (status == "complete") == (case == "pass") and all(
        receipts.get(name) == result for name, result in expected.items()
    )
    ok = ok and all(
        unavailable.get(name) == reasons.get(case, "unreadable")
        for name in NAMES
        if expected[name] == "未実施"
    )
    other = any(e["phase"] == "falsifier_form" for e in solver)
    ok = ok and not other
    report = " ".join(f"{k}={receipts.get(k, '記録なし')}" for k in NAMES)
    print(
        "適合" if ok else "違反",
        case,
        status,
        report,
        unavailable or "",
        "代替検査あり" if other else "",
        flush=True,
    )
    return ok, status


def replay(exe, cases):
    return {case: run(exe, case) for case in cases}


if __name__ == "__main__":
    try:
        results = replay(Path(sys.argv[1]).resolve(strict=True), CASES)
    except (
        OSError,
        KeyError,
        ValueError,
        RuntimeError,
        StopIteration,
        subprocess.SubprocessError,
    ) as exc:
        print("再現に失敗しました", type(exc).__name__, str(exc), file=sys.stderr)
        sys.exit(2)
    sys.exit(0 if all(ok for ok, _ in results.values()) else 12)
