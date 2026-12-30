"""選択確定後の独立採点だけを使い、生成失敗と選択漏れを区別する。"""

import uuid


def score(ids, selected, official, rewards):
    if len(set(ids)) != len(ids) or selected not in ids or set(ids) != set(rewards):
        raise ValueError("候補と採点の対応が不正です")
    for value in (official, *rewards.values()):
        if type(value) not in (int, float) or not 0 <= value <= 1:
            raise ValueError("採点が欠落しているか範囲外です")
    if rewards[selected] != official:
        raise ValueError("復元した最終候補の点数が公式結果と一致しません")

    def first_correct(k):
        if len(ids) < k:
            return None
        return any(rewards[candidate] == 1 for candidate in ids[:k])

    correct = 1 in rewards.values()
    return {
        "n_candidates": len(ids),
        "final_pass": official == 1,
        "first_1_correct": first_correct(1),
        "first_2_correct": first_correct(2),
        "first_4_correct": first_correct(4),
        "any_correct": correct,
        "selection_missed": correct and official != 1,
    }


def audit(events):
    """開始順と最終候補を返す。記録が欠けた試行は選別比較に使わない。"""
    starts = {}
    ends = {}
    gated = set()
    rewinds = set()
    restored = []
    reasons = []
    for event in events:
        if event["kind"] != "solver":
            continue
        data = event["data"]
        phase = data["phase"]
        if phase == "search_end":
            reasons.append(data.get("stop_reason"))
            continue
        if phase in ("search_error", "trial_end", "archive_error"):
            raise ValueError("探索または保存が正常に終了していません")
        if phase not in (
            "candidate_start",
            "candidate_end",
            "rewind",
            "gate",
            "restore",
        ):
            continue
        cid = data.get("candidate_id")
        if not isinstance(cid, str) or str(uuid.UUID(cid)) != cid:
            raise ValueError("候補IDが不正です")
        if phase == "candidate_start":
            if reasons:
                raise ValueError("探索終了後に候補が生成されました")
            parent = data.get("parent_id")
            mode = data.get("mode")
            if (mode in ("Continue", "Deeper")) != (parent is not None):
                raise ValueError("分岐方式と親候補の対応が不正です")
            if cid in starts or (parent is not None and parent not in starts):
                raise ValueError("候補IDの重複または親候補の欠落")
            if (not starts and mode != "Primary") or (
                starts and mode not in ("Continue", "Deeper", "Wider")
            ):
                raise ValueError("候補の生成順が不正です")
            starts[cid] = mode
        elif cid not in starts:
            raise ValueError("候補の生成開始が記録されていません")
        elif phase == "restore":
            restored.append(cid)
        elif cid in ends:
            raise ValueError("候補の終了後に重複記録があります")
        elif phase == "gate":
            gated.add(cid)
        elif phase == "rewind":
            if cid in rewinds:
                raise ValueError("分岐記録の重複")
            rewinds.add(cid)
        else:
            checkpoint = data.get("checkpoint")
            if (
                not data.get("stop_reason")
                or not isinstance(checkpoint, str)
                or str(uuid.UUID(checkpoint)) != checkpoint
            ):
                raise ValueError("候補の終了理由または保存状態が欠けています")
            if data.get("disposition") not in (
                "selected",
                "unverified",
                "evaluated",
                "interrupted",
            ):
                raise ValueError("候補の終了状態が不正です")
            ends[cid] = data["disposition"]
    ids = list(starts)
    if len(reasons) != 1 or not reasons[0] or reasons[0] == "search_error":
        raise ValueError("探索の終了理由が不正です")
    if starts.keys() != ends.keys() or set(ids[1:]) != rewinds:
        raise ValueError("生成・分岐・終了の対応が不正です")
    if (
        len(restored) != 1
        or restored[0] not in gated
        or restored != [k for k, v in ends.items() if v == "selected"]
    ):
        raise ValueError("選択結果が不明または未検査です")
    return ids, restored[0]


def calibration(controls):
    """公開仕様から分類した対照と、事前に固定した検査の結果を集計する。"""
    matrix = {
        truth: dict.fromkeys(("pass", "refuted", "unknown"), 0)
        for truth in ("correct", "alternative", "violation", "indeterminate")
    }
    for row in controls:
        truth, verdict = row["truth"], row["verdict"]
        if (
            row.get("public_basis") is not True
            or truth not in matrix
            or verdict not in matrix[truth]
        ):
            raise ValueError("公開仕様に基づく対照と検査結果が必要です")
        matrix[truth][verdict] += 1
    return {
        "matrix": matrix,
        "false_rejections": matrix["correct"]["refuted"]
        + matrix["alternative"]["refuted"],
        "misses": matrix["violation"]["pass"],
        "unknown": sum(row["unknown"] for row in matrix.values()),
        "unjustified_rejections": matrix["indeterminate"]["refuted"],
    }


def compare_selections(trials):
    """採点前に同じ候補から選んだ各方式の救済数と正答喪失数を返す。"""
    counts = {}
    methods = None
    for trial in trials:
        if (
            trial.get("dependencies_changed") is not False
            or trial.get("comparison") != "comparable"
        ):
            raise ValueError(
                "環境差がなく比較可能と確認した comparison.json を使ってください"
            )
        choices = trial["choices"]
        rewards = trial["rewards"]
        selected = trial["selected"]
        score(trial["ids"], selected, trial["official"], rewards)
        if methods is None:
            methods = set(choices)
        if (
            not choices
            or methods != set(choices)
            or not set(choices.values()) <= rewards.keys()
        ):
            raise ValueError("選択方式または対象候補が一致しません")
        before = rewards[selected] == 1
        for method, cid in choices.items():
            pair = counts.setdefault(method, {"rescued": 0, "lost": 0})
            after = rewards[cid] == 1
            pair["rescued"] += not before and after
            pair["lost"] += before and not after
    return counts
