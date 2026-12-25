"""local-llm-hub の実務14問を1回ずつ解かせ、推論の長さと正誤を JSON Lines で出す。

使い方: python -B bench/practical.py [--effort 推論強度] [--budget 思考上限]
"""

import argparse
import json
import os
import secrets
import sys
from pathlib import Path

HUB = Path(os.environ.get("LOCAL_LLM_HUB_DIR") or Path.home() / "repos/local-llm-hub")
sys.path[:0] = [
    str(Path(__file__).resolve().parents[1]),
    str(HUB / "bench/muse-glimmer"),
]

import benchmark
import quality
from workload import request

import engines


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--port", type=int, default=8080)
    p.add_argument("--effort", choices=engines.MUSE_EFFORTS, default="medium")
    p.add_argument("--budget", type=int, help="thinking_token_budget (省くと上限なし)")
    a = p.parse_args()
    passed = 0
    for name, task in quality.PRACTICAL.items():
        body = request(task.prompt, engines.MUSE_LIMITS["output"])
        # Why: a fresh salt keeps the prefix cache out, as benchmark.py does.
        body |= {"reasoning_effort": a.effort, "cache_salt": secrets.token_hex(12)}
        if a.budget is not None:
            body["thinking_token_budget"] = a.budget
        reply = benchmark.complete(a.port, engines.MUSE, body, engines._key())
        usage = reply[0]["usage"]
        row = {
            "name": name,
            "effort": a.effort,
            "budget": a.budget,
            "finish": reply[0]["choices"][0]["finish_reason"],
            "reasoning": usage["completion_tokens_details"]["reasoning_tokens"],
            "output": usage["completion_tokens"],
            "sec": round(reply[1], 1),
        }
        try:
            row["passed"] = benchmark.measure(name, body, *reply)["passed"]
        except ValueError as e:
            row |= {"passed": False, "error": str(e)}
        passed += row["passed"]
        print(json.dumps(row, ensure_ascii=False), flush=True)
    print(f"{passed}/{len(quality.PRACTICAL)} 問正解", file=sys.stderr)


if __name__ == "__main__":
    main()
