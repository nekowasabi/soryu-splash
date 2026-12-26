---
name: verify-relay-effort
description: soryu が Splash に送る推論強度と上限を検査する。旧 Python 中継の検査は旧版のみに適用する。
---

# 推論強度が Splash まで届くことの検査

## Rust 版

`src/types.rs` と `src/splash.rs` の既定は `high`。出力枠 16,384 の場合、`high` と `xhigh` の思考上限は既定で 12,288。次のテストで既定値と Unix ソケットに実際に送った要求を照合する。

```sh
cargo test --lib types::tests::heap_order
cargo test --test splash fragmented_sse_after_busy_includes_usage
```

Rust 版の検査はここまで。以下は [#7 の旧中継](https://github.com/nekowasabi/soryu-splash/tree/b0ac4a8289a26dc4508d6a05667f8807eec4e7ac) で `engines.py` と `test_engines.py` が存在する場合に限る。

## 旧 Python 中継

**守る規則**: muse-glimmer への要求は、強度の指定が無ければ xhigh、指定があればその値で Splash に届く。low・medium・high・xhigh 以外の値は中継が 403 で断る。muse-glimmer の xhigh は切り替えた先のほかのモデルに移らない。

**破れたときの害**: エラーは出ず、pi なら medium、OpenCode なら本番の Splash の既定（low）で動く。回答は返るので気づけない。

### 検査

変更のたびに流す（約 20 秒。GPU は使わない）。

```sh
uv run --no-project --python 3.13 python -B -m unittest test_engines.TestEngines.test_relay_effort test_engines.TestEngines.test_relay_measures test_engines.TestEngines.test_workers test_engines.TestEngines.test_chat
```

- `test_relay_effort`: 本物の中継に、2 モデル × 強度 12 通り（指定なし、不正な値を含む）を全部送る。取りうる値が有限なので、モデル検査ではなく実コードの総当たりにした。
- `test_workers`: 本物の pi と OpenCode を起動し、何も指定しないときに届く強度を見る。箱が使えない環境では飛ばされる。
- `test_chat`: 本物の pi の対話で Ctrl+P でモデルを切り替え、モデルごとに届く強度を見る。

`skipped` が出たら、飛ばされたテストの行は確かめられていない。

PR の前に、検査が落ちることも確かめる。複製した作業ツリーで次を 1 つずつ外す。

1. `_launch` の `modelThinkingLevels` → `test_workers` の pi が `'medium' != 'xhigh'` で落ちる
2. `_answer` の `effort = effort or MUSE_EFFORT` → `test_relay_effort` と `test_workers` の opencode が落ちる
3. `_launch` の `defaultThinkingLevel` → `test_chat` で Qwen に high が届いて落ちる

### 実際の動きで確かめる

`~/.local/state/soryu-splash/requests.jsonl` の `effort` が、中継の送った値である。何も指定せずに 1 回使い、`"effort": "xhigh"` の行が増えることを見る。

### 落ちたとき

- 強度が違う: pi が設定の名前や段階の扱いを変えたか、`LEVELS` の段階が消えた。コードの不具合として直す。
- 既定や上限を意図して変えた: 期待値と README の表を一緒に直す。

### 確かめていないこと

Splash の中で強度がどう効くか、思考上限が会話の長さに応じて縮む動き（Splash の `backend.py` の `_thinking_budget`）、回答の質。質は `bench/practical.py` で測る。

### 対象と同期

- 対象: `engines.py` の `LEVELS`・`MUSE_EFFORTS`・`MUSE_EFFORT`・`MUSE_THINKING`・`_Relay._answer`・`_launch`
- 同期コミット: 5e83071（対象をこの検査が正しく表していると確かめたコミット。確かめ直したときだけ進める）
