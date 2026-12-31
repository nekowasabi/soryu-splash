---
name: verify-relay-effort
description: soryu が Splash に送る推論強度と上限を検査する。旧 Python 中継の検査は旧版のみに適用する。
---

# 推論強度が Splash まで届くか

リポジトリ直下で `.claude/skills/verify-relay-effort/check.sh` を実行する。応答が返っても指定した強度とは限らない。省略した場合と明示した場合を区別し、受信側の要求で確認する。

この検査から Splash 内部の思考量、文脈長による上限の縮小、回答品質は判断できない。品質は `bench/practical.py` で別に測る。

`engines.py` を使う版を保守する場合だけ、[旧中継の検査手順](https://github.com/nekowasabi/soryu-splash/blob/d427020/.claude/skills/verify-relay-effort/SKILL.md#旧-python-中継)を参照する。
