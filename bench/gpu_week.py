"""三つの入口の GPU 起動ログから、UTC の七日間に観測した競合失敗を集計する。"""

import argparse
import json
from datetime import UTC, datetime, timedelta
from pathlib import Path


def utc_time(value):
    result = datetime.fromisoformat(value)
    if len(value) == 10:
        result = result.replace(tzinfo=UTC)
    if result.utcoffset() is None:
        raise ValueError("時刻には UTC オフセットが必要です")
    return result.astimezone(UTC)


def weekly(start, production, launchers, now):
    end = start + timedelta(days=7)
    acquired = dict.fromkeys(("production", "soryu", "job"), 0)
    failures = {owner: set() for owner in acquired}
    with production.open() as stream:
        for line in stream:
            parts = line.split()
            if not parts:
                continue
            event, *parts = parts
            if event not in ("gpu_acquired", "gpu_wait_failed"):
                continue
            fields = dict(part.split("=", 1) for part in parts)
            at = datetime.fromtimestamp(int(fields["epoch"]), UTC)
            if start <= at < end:
                if event == "gpu_acquired":
                    acquired["production"] += 1
                elif int(fields["status"]) == 75:
                    failures["production"].add((at, fields["pid"]))

    for path in dict.fromkeys(launchers):
        with path.open() as stream:
            for line in stream:
                if not line.lstrip().startswith("{"):
                    continue
                try:
                    record = json.loads(line)
                except json.JSONDecodeError:
                    if '"gpu"' in line:
                        raise
                    continue
                event = record.get("gpu")
                if event not in ("acquired", "acquire_failed", "startup_failed"):
                    continue
                owner = record["owner"]
                if owner not in ("soryu", "job"):
                    continue
                at = (
                    datetime.fromtimestamp(record["timestamp_unix_ms"] / 1000, UTC)
                    if "timestamp_unix_ms" in record
                    else utc_time(record["timestamp"])
                )
                if not start <= at < end:
                    continue
                if event == "acquired":
                    acquired[owner] += 1
                elif record["reason"] in (
                    "contention_timeout",
                    "launcher_queue_timeout",
                ):
                    failures[owner].add(record.get("attempt") or (at, record["pid"]))

    counts = {owner: len(ids) for owner, ids in failures.items()}
    missing = [owner for owner in acquired if not acquired[owner] and not counts[owner]]
    complete_week = now >= end
    if any(counts.values()):
        status = "failed"
    elif not complete_week or missing:
        status = "insufficient"
    else:
        status = "passed"
    return {
        "start": start.isoformat(),
        "end_exclusive": end.isoformat(),
        "status": status,
        "elapsed_week": complete_week,
        "missing_owners": missing,
        "acquired_records": acquired,
        "contention_failures": counts,
        "coverage": "提供された記録の集計。期間途中の欠測は判定できません。",
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--start",
        type=utc_time,
        required=True,
        help="UTC の日付またはオフセット付きの開始時刻",
    )
    parser.add_argument(
        "--production", type=Path, required=True, help="本番の .local-llm-hub-gpu.log"
    )
    parser.add_argument(
        "--launchers",
        type=Path,
        nargs="+",
        required=True,
        help="soryu の server.log とジョブの標準エラーログ",
    )
    args = parser.parse_args()
    try:
        report = weekly(args.start, args.production, args.launchers, datetime.now(UTC))
    except (OSError, ValueError, KeyError, TypeError, OverflowError) as error:
        parser.exit(2, f"記録を集計できませんでした。{error}\n")
    print(json.dumps(report, ensure_ascii=False))
    return {"passed": 0, "failed": 1, "insufficient": 2}[report["status"]]


if __name__ == "__main__":
    raise SystemExit(main())
