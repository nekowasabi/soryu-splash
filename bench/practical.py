"""隔離した Splash に実務14問を送り、採点と計時を JSON Lines で出力する。"""

import argparse
import json
import math
import os
import secrets
import socket
import sys
import time
from http.client import HTTPConnection
from pathlib import Path
from statistics import median

CHAT = "/v1/chat/completions"
DEFAULT_EFFORT = "xhigh"
HUB = Path(os.environ.get("LOCAL_LLM_HUB_DIR") or Path.home() / "repos/local-llm-hub")


class UnixConnection(HTTPConnection):
    def __init__(self, path, timeout):
        super().__init__("localhost", timeout=timeout)
        self.path = path

    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(self.timeout)
        self.sock.connect(self.path)


def options(argv=None, *, probe=False):
    parser = argparse.ArgumentParser()
    target = parser.add_mutually_exclusive_group(required=True)
    target.add_argument("--socket")
    target.add_argument("--port", type=int)
    parser.add_argument("--model", default="glimmer_1_5")
    parser.add_argument(
        "--effort", choices=["low", "medium", "high", "xhigh"], default=DEFAULT_EFFORT
    )
    parser.add_argument("--stream", action="store_true")
    parser.add_argument(
        "--budget",
        type=int,
        help="思考上限。high 以上で出力枠が 16,384 以上なら既定は 12,288",
    )
    parser.add_argument("--max-tokens", type=int, default=32 if probe else 16384)
    if probe:
        parser.add_argument("--tokens", type=int, required=True)
        parser.add_argument("--sessions", type=int, choices=[1, 4, 8, 12], default=1)
    else:
        parser.add_argument("--cache-salt", help="省略時は毎問異なる値を生成")
    args = parser.parse_args(argv)
    if not args.socket and (
        not args.port or not 1 <= args.port <= 65535 or args.port in (5800, 8080)
    ):
        parser.error("隔離ソケットまたは本番以外のループバックポートを指定してください")
    if getattr(args, "cache_salt", None) == "":
        parser.error("cache_salt が空です")
    if (
        args.budget is None
        and args.effort in ("high", "xhigh")
        and args.max_tokens >= 16384
    ):
        args.budget = 12288
    if args.max_tokens <= 0 or (
        args.budget is not None and not 0 < args.budget <= args.max_tokens
    ):
        parser.error("出力・思考上限が不正です")
    return args


def request(args, text):
    body = {
        "model": args.model,
        "messages": [{"role": "user", "content": text}],
        "max_tokens": args.max_tokens,
        "temperature": 0,
        "reasoning_effort": args.effort,
        "stream": args.stream,
        "cache_salt": getattr(args, "cache_salt", None) or secrets.token_hex(12),
    }
    if args.stream:
        body["stream_options"] = {"include_usage": True}
    if args.budget is not None:
        body["thinking_token_budget"] = args.budget
    return body


def collect(lines):
    message = {"role": "assistant", "content": "", "reasoning_content": ""}
    choice = {"message": message}
    result = {"choices": [choice]}
    for line in lines:
        if not line.startswith(b"data:"):
            continue
        data = line[5:].strip()
        if data == b"[DONE]":
            if not (
                choice.get("finish_reason")
                and result.get("usage")
                and result.get("timings")
            ):
                raise ValueError("SSE の終了理由・使用量・計時が不足しています")
            return result
        event = json.loads(data)
        if "error" in event:
            raise ValueError(str(event["error"])[:256])
        for key in ("usage", "timings", "metrics"):
            if event.get(key):
                result[key] = event[key]
        for part in event.get("choices", []):
            delta = part.get("delta", {})
            if delta.get("tool_calls"):
                raise ValueError("実務問題で予期しないツール呼び出し")
            for key in ("content", "reasoning_content"):
                message[key] += delta.get(key) or ""
            if part.get("finish_reason"):
                choice["finish_reason"] = part["finish_reason"]
    raise ValueError("SSE が [DONE] の前に切断されました")


def call(args, path, body=None, timeout=3600):
    if not args.socket and args.port in (None, 0, 5800, 8080):
        raise ValueError("隔離した接続先が必要です")
    client = (
        UnixConnection(args.socket, timeout)
        if args.socket
        else HTTPConnection("127.0.0.1", args.port, timeout=timeout)
    )
    try:
        payload = (
            json.dumps(body, ensure_ascii=False).encode() if body is not None else None
        )
        headers = {"Content-Type": "application/json"}
        if (
            args.socket
            and args.socket == os.environ.get("SORYU_SOCKET")
            and os.environ.get("SORYU_TOKEN")
        ):
            headers["Authorization"] = "Bearer " + os.environ["SORYU_TOKEN"]
        client.request(
            "POST" if payload else "GET",
            path,
            payload,
            headers,
        )
        with client.getresponse() as response:
            if response.status != 200:
                raise ValueError(f"HTTP {response.status}: {response.read(512)!r}")
            if path == CHAT and body["stream"]:
                return collect(response)
            return json.load(response)
    finally:
        client.close()


def measure(args, body):
    start = time.monotonic()
    reply = call(args, CHAT, body)
    elapsed = time.monotonic() - start
    usage = reply["usage"]
    t = reply["timings"]
    prompt = usage["prompt_tokens"]
    output = usage["completion_tokens"]
    cache = usage["prompt_tokens_details"]
    if (t["prompt_n"], t["predicted_n"], t["cache_n"]) != (
        prompt - cache["cached_tokens"],
        output,
        cache["cached_tokens"],
    ) or not (
        0 < output <= body["max_tokens"]
        and 0 <= cache["cached_tokens"] <= prompt
        and prompt > 0
        and 0 < t["prompt_ms"] <= elapsed * 1000
        and 0 <= t["predicted_ms"] <= elapsed * 1000
        and 0 <= t["predicted_per_second"] < math.inf
    ):
        raise ValueError("使用量と計時が不正です")
    return reply, dict(
        prompt=prompt,
        output=output,
        reasoning=usage["completion_tokens_details"]["reasoning_tokens"],
        finish=reply["choices"][0]["finish_reason"],
        sec=elapsed,
        **cache,
        prompt_ms=t["prompt_ms"],
        predicted_ms=t["predicted_ms"],
        prefill_tok_s=t["prompt_per_second"],
        tok_s=t["predicted_per_second"],
        drafted=t.get("draft_n"),
        accepted=t.get("draft_n_accepted"),
    )


def main():
    args = options()
    sys.path.insert(0, str(HUB / "bench/muse-glimmer"))
    import quality
    from workload import DATE

    rates = []
    passed = 0
    for name, task in quality.PRACTICAL.items():
        body = request(args, task.prompt)
        body["chat_template_kwargs"] = {"current_date": DATE}
        reply, row = measure(args, body)
        ok = quality.grade(name, reply)
        if not args.cache_salt and row["cached_tokens"]:
            raise ValueError("コールド測定でキャッシュが再利用されました")
        if row["tok_s"] <= 0:
            raise ValueError("生成速度が取得できません")
        row.update(name=name, effort=args.effort, budget=args.budget, passed=ok)
        print(json.dumps(row, ensure_ascii=False, allow_nan=False), flush=True)
        passed += ok
        rates.append(row["tok_s"])
    print(
        f"{passed}/{len(rates)} 問正解、中央値 {median(rates):.3f} tok/s",
        file=sys.stderr,
    )
    return int(passed != 14 or len(rates) != 14)


if __name__ == "__main__":
    sys.exit(main())
