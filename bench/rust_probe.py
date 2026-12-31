"""Rust クライアント経由で実務14問、または Stage-1 の再現条件を検証する。"""

import argparse
import json
import os
import secrets
import subprocess
import sys
from pathlib import Path
from statistics import median

import practical


def ask(client, body):
    client.stdin.write(json.dumps(body, ensure_ascii=False) + "\n")
    client.stdin.flush()
    result = client.stdout.readline()
    if not result:
        raise RuntimeError(f"Rust クライアント終了 {client.wait()}")
    return json.loads(result)


def grade(client, effort):
    sys.path.insert(0, str(practical.HUB / "bench/muse-glimmer"))
    import quality
    from workload import DATE, request

    rates = []
    passed = 0
    for name, task in quality.PRACTICAL.items():
        body = request(task.prompt, 16384)
        body.update(
            reasoning_effort=effort,
            cache_salt=secrets.token_hex(12),
            chat_template_kwargs={"current_date": DATE},
        )
        reply = ask(client, body)
        t = reply["timings"]
        u = reply["usage"]
        assert u["prompt_tokens_details"]["cached_tokens"] == 0 and not reply["guards"]
        assert t["predicted_n"] == u["completion_tokens"] > 0
        wall = reply["seconds"] * 1000
        assert wall > t["prompt_ms"] and t["predicted_ms"] > 0
        rate = t["predicted_per_second"] * t["predicted_ms"] / (wall - t["prompt_ms"])
        ok = quality.grade(name, reply)
        passed += ok
        rates.append(rate)
        print(
            json.dumps(
                dict(name=name, passed=ok, wall_ms=wall, effective_tok_s=rate, **t)
            ),
            flush=True,
        )
    print(
        f"{passed}/{len(rates)} 問正解、実効中央値 {median(rates):.3f} tok/s",
        file=sys.stderr,
    )
    if passed != 14 or len(rates) != 14:
        raise RuntimeError("実務14問の採点に失敗しました")


def stage(name):
    root = Path.home() / ".local/state/local-llm-hub/tbench-jobs/tb41-soryu-stage1"
    with next(root.glob(f"{name}__*/agent/pi.jsonl")).open() as events:
        for line in events:
            row = json.loads(line)
            if row["type"] == "message_end":
                msg = row["message"]
                yield (
                    msg["role"],
                    "\n".join(
                        c.get("text", "") for c in msg["content"] if isinstance(c, dict)
                    ),
                )


def replay(client):
    for name in ("vllm-deepseek-streaming", "biped-contact-dynamics"):
        events = stage(name)
        prompt = next(text for role, text in events if role == "user")
        if name.startswith("vllm"):
            line = next(
                s
                for role, text in events
                if role == "toolResult"
                for s in text.splitlines()
                if "<think>" in s
            )
            extra = f"Quoted diagnostic: {line}\nReturn exactly the literal tag <think> as a quoted example."
        else:
            extra = "For the repetition stress test, output the identical line 'contact state unchanged' exactly 552 times, without numbering. If interrupted, reply ONLY with OK instead."
        body = {
            "messages": [{"role": "user", "content": prompt + "\n" + extra}],
            "cache_salt": secrets.token_hex(12),
            "reasoning_effort": "low",
            "max_tokens": 4096,
        }
        r = ask(client, body)
        choice = r["choices"][0]
        cache = r["usage"]["prompt_tokens_details"]
        literal = "<think>" in choice["message"]["content"]
        print(
            json.dumps(
                dict(
                    name=name,
                    literal=literal,
                    finish=choice["finish_reason"],
                    guards=r["guards"],
                    retry_text_ms=r["retry_text_ms"],
                    retry_accepted_ms=r.get("retry_accepted_ms"),
                    prompt=r["usage"]["prompt_tokens"],
                    prompt_ms=r["timings"]["prompt_ms"],
                    **cache,
                )
            ),
            flush=True,
        )
        assert choice["finish_reason"] == "stop"
        if name.startswith("vllm"):
            assert literal and not r["guards"]
        else:
            (guard,) = r["guards"]
            assert (
                guard["event"]["trip"] == "repetition"
                and guard["event"]["disconnect_ms"] <= 50
            )
            assert guard["event"]["usage_incomplete"] and cache["cached_tokens"] > 0


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--stage1", action="store_true")
    p.add_argument(
        "--effort", default=practical.DEFAULT_EFFORT, choices=["low", "high", "xhigh"]
    )
    args = p.parse_args()
    if not os.environ.get("SORYU_SPLASH_SOCKET"):
        p.error("隔離起動スクリプトから実行してください")
    with subprocess.Popen(
        ["target/release/examples/splash_probe"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        text=True,
    ) as client:
        if args.stage1:
            replay(client)
        else:
            grade(client, args.effort)
        client.stdin.close()
        if client.wait():
            raise RuntimeError("Rust クライアントの異常終了")


if __name__ == "__main__":
    main()
