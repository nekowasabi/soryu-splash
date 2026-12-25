"""操作本文を残さず、同じ記録を異なる介入条件で再生する。"""

import hashlib
import json


def digest(value):
    return hashlib.sha256(
        json.dumps(value, sort_keys=True, ensure_ascii=False).encode()
    ).hexdigest()


def classify(events, repeats=3, cycle=True):
    history = []
    for event in events:
        kind = event["kind"]
        if kind in ("first", "stream", "tool", "wait"):
            if event["elapsed"] >= event["limit"]:
                yield kind + "-timeout"
            continue
        if (
            kind == "finish"
            and not event["verified"]
            and event.get("reason") != "approval"
        ):
            yield "false-completion" if event["claimed"] else "unmet"
        if kind == "operation":
            if event.get("progress"):
                history.clear()
                continue
            history.append(
                (event["action"], event["args"], event["result"], event["version"])
            )
            if len(history) >= repeats and len(set(history[-repeats:])) == 1:
                yield "repeat"
            elif (
                cycle
                and len(history) >= 4
                and history[-4:-2] == history[-2:]
                and history[-1] != history[-2]
            ):
                yield "cycle"
    if events and events[-1]["kind"] == "before":
        yield "unknown"
