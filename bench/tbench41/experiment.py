import json
import os
import sys
from pathlib import Path


def settings(env):
    def choice(name, allowed, default=None):
        value = env.get(name, default)
        if value not in allowed:
            raise ValueError(f"{name} は {allowed} から指定してください")
        return value

    minutes = choice("SORYU_TRIAL_MINUTES", (None, "15", "30", "60", "120"))
    temperature = choice("SORYU_TEMPERATURE", (None, "0", "1", "1.0"))
    budget = choice("SORYU_THINKING_BUDGET", ("12288", "24576"), "12288")
    turns = choice("SORYU_TURN_MULTIPLIER", ("1", "2"), "1")
    trial = {
        "minutes": int(minutes) if minutes else None,
        "effort": choice("SORYU_EFFORT", ("high", "xhigh"), "xhigh"),
        "temperature": int(float(temperature)) if temperature else None,
        "extend_on_improvement": choice("SORYU_EXTEND", ("0", "1"), "0") == "1",
    }
    if choice("SORYU_CAPTURE_CANDIDATES", ("0", "1"), "0") == "1":
        if not minutes:
            raise ValueError("候補保存には SORYU_TRIAL_MINUTES の明示が必要です")
        trial["capture_candidates"] = True
    if budget != "12288":
        trial["thinking_token_budget"] = int(budget)
    if turns != "1":
        trial["turn_multiplier"] = int(turns)
    if choice("SORYU_SINGLE_TRACK", ("0", "1"), "0") == "1":
        if turns != "1" or trial["extend_on_improvement"]:
            raise ValueError("単一候補とターン倍増・改善延長は併用できません")
        trial["single_track"] = True
    for key in ("stagnation_wider_once", "deeper_summary", "retry_unverified"):
        if choice("SORYU_" + key.upper(), ("0", "1"), "0") == "1":
            if trial.get("single_track"):
                raise ValueError("単一候補では分岐の実験はできません")
            trial[key] = True
    return trial


def configure(job):
    trial = settings(os.environ)
    saved = job / "config.json"
    if saved.exists():
        agent = json.loads(saved.read_text())["agents"][0]
        # Why: Jobs saved before experiment settings existed ran at high.
        previous = agent.get("kwargs", {}).get(
            "experiment", settings({"SORYU_EFFORT": "high"})
        )
        if previous != trial:
            raise ValueError(
                "保存済みの試行条件と異なります。別のジョブ名を指定してください"
            )
        return
    agent = {
        "import_path": "pi_local_agent:SoryuAgent",
        "model_name": "local/glimmer_1_5",
        "kwargs": {"experiment": trial},
    }
    if trial["minutes"]:
        agent["override_timeout_sec"] = trial["minutes"] * 60 + (
            60 if trial.get("capture_candidates") else 0
        )
    job.with_name(job.name + ".agent.json").write_text(json.dumps({"agents": [agent]}))


if __name__ == "__main__":
    configure(Path(sys.argv[1]))
