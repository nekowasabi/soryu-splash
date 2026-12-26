"""独立した履歴を順番に投入し、再訪時の復元量と追い出しを測る。"""

import json
import random
from statistics import median

if __package__:
    from . import practical
else:
    import practical


def history(args, index):
    # Why: Instead of estimating by bytes, use the serving template to leave exact output space.
    rng = random.Random(index)
    words = [
        "in",
        "on",
        "at",
        "this",
        "from",
        "it",
        "the",
        "a",
        "and",
        "to",
        "is",
        "as",
        "for",
        "was",
        "of",
    ]
    text = f"Record {index}. Read the following sample.\n" + "".join(
        " " + rng.choice(words) for _ in range(args.tokens - 256)
    )
    end = "\nReply with only the word OK."
    body = practical.request(args, text + end)
    for _ in range(4):
        count = practical.call(args, practical.CHAT + "/count_tokens", body)[
            "input_tokens"
        ]
        if count == args.tokens:
            return body
        if count > args.tokens:
            raise ValueError(f"入力が指定長を超えました: {count}")
        text += " ." * (args.tokens - count)
        body["messages"][0]["content"] = text + end
    raise ValueError("指定長に調整できませんでした")


def summary(rows, evictions, original_tokens):
    # Why: Instead of charging new turn tokens to cache loss, compare with the previous replay boundary.
    boundary = (original_tokens - 1) // 32 * 32
    return {
        "sessions": len(rows),
        "median_ms": median(r["prompt_ms"] for r in rows),
        "kv_without_state": sum(r["reuse_end"] == "kv_without_state" for r in rows),
        "hot": sum(r["cached_tokens"] >= boundary for r in rows),
        "evictions": evictions,
    }


def main():
    args = practical.options(probe=True)
    status = practical.call(args, "/status")
    if (
        not 512
        <= args.tokens
        <= status["capabilities"]["max_context_tokens"] - args.max_tokens
    ):
        raise ValueError("出力予約を含むトークン数が範囲外です")
    budget = status["memory_plan"]["budget"]
    print(
        json.dumps(
            {
                "tokens": args.tokens,
                "context": status["capabilities"]["max_context_tokens"],
                "hard_budget_bytes": budget["hard_budget_bytes"],
                "kv_capacity_bytes": budget["kv_capacity_bytes"],
            }
        ),
        flush=True,
    )
    requests = [history(args, i) for i in range(args.sessions)]
    for round_no in range(1, 2 if args.sessions == 1 else 3):
        rows = []
        for i, body in enumerate(requests):
            reply, row = practical.measure(args, body)
            if round_no == 1:
                if row["cached_tokens"] or row["prompt"] != args.tokens:
                    raise ValueError("初回の長さまたはキャッシュ条件が一致しません")
                if args.sessions > 1:
                    body["messages"].extend(
                        [
                            reply["choices"][0]["message"],
                            {"role": "user", "content": "Repeat your answer."},
                        ]
                    )
            rows.append(row)
            print(
                json.dumps(dict(round=round_no, session=i, **row), allow_nan=False),
                flush=True,
            )
        after = practical.call(args, "/status")
        evicted = after["state"]["evictions"] - status["state"]["evictions"]
        print(
            json.dumps(dict(round=round_no, **summary(rows, evicted, args.tokens))),
            flush=True,
        )
        status = after


if __name__ == "__main__":
    main()
