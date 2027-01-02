"""既存の実務課題で回帰を判定する。"""

CASES = (
    "p01_cron_next",
    "p02_token_bucket",
    "p03_dag_scheduler",
    "p04_json_patch_rfc6902",
    "p05_incident_windows",
    "p06_bugfix_lru_ttl",
)


def comparisons_complete(verdict):
    checks = verdict.get("checks", [])
    return (
        bool(checks)
        and not verdict.get("skipped")
        and all(check.get("inconclusive") is False for check in checks)
    )


def contrasts_complete(events):
    if not any(e["phase"] == "distinguish" for e in events):
        return True
    ranks = [e for e in events if e["phase"] == "rank"]
    return len(ranks) >= 2 and all(
        e.get("comparable", True) and comparisons_complete(e["verdict"]) for e in ranks
    )


def gate_finished(events):
    phases = {event["phase"] for event in events}
    if (
        not events
        or events[-1]["phase"] != "restore"
        or not {"falsifier", "falsifier_usage"} <= phases
        or phases & {"search_error", "freeze"}
        or not contrasts_complete(events)
    ):
        return False
    restored = events[-1]["family"]
    winner = next(
        (
            event
            for event in reversed(events[:-1])
            if event["phase"] == "gate" and event["family"] == restored
        ),
        None,
    )
    return winner is not None and comparisons_complete(winner["verdict"])


def falsifier_metrics(events):
    usage = next(
        (event for event in events if event["phase"] == "falsifier_usage"), None
    )
    if usage is None:
        return None
    v0 = usage["v0_tokens"]
    cached = usage["cached_tokens"]
    prompt_ms = usage["prompt_ms"]
    reuse = min(cached, v0) / v0 if v0 else 0
    return {
        "v0_tokens": v0,
        "cached_tokens": cached,
        "v0_reuse_pct": 100 * reuse,
        "prompt_ms": prompt_ms,
        "target_met": reuse >= 0.98 and prompt_ms < 150,
    }


def compare(before, after):
    if [r["task"] for r in before] != [r["task"] for r in after]:
        raise ValueError("変更前後で実務6問の課題と順序をそろえてください")
    by_task = [
        {
            "task": old["task"],
            "passed": new["passed"],
            "gate_finished": gate_finished(new["solver"]),
            "gate_conclusive": bool(new["solver"])
            and new["solver"][-1]["phase"] == "restore"
            and new["solver"][-1].get("conclusive") is True,
            "falsifier": falsifier_metrics(new["solver"]),
            "before_s": old["wall_s"],
            "after_s": new["wall_s"],
        }
        for old, new in zip(before, after, strict=True)
    ]
    return summarize_regression(by_task)


def summarize_regression(by_task):
    if tuple(row["task"] for row in by_task) != CASES:
        raise ValueError("実務6問を CASES の順に各1件指定してください")
    before_s = sum(row["before_s"] for row in by_task)
    after_s = sum(row["after_s"] for row in by_task)
    time_target_met = after_s <= before_s * 1.25
    cache_target_met = all(
        row["falsifier"] and row["falsifier"]["target_met"] for row in by_task
    )
    compared = sum(row["gate_finished"] for row in by_task)
    return {
        "generated_comparisons": {
            "completed": compared,
            "tasks": len(by_task),
            "target_met": compared / len(by_task) >= 0.8,
        },
        "before_s": before_s,
        "after_s": after_s,
        "increase_pct": (after_s / before_s - 1) * 100,
        "time_target_met": time_target_met,
        "cache_target_met": cache_target_met,
        "unseen_solve_rate_change": "not_measured",
        "falsifier_reliability_change": "not_measured",
        "regression_passed": time_target_met
        and cache_target_met
        and all(
            row["passed"] and row["gate_finished"] and row["gate_conclusive"]
            for row in by_task
        ),
        "comparison": by_task,
    }
