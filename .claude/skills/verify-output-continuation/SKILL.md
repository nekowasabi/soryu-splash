---
name: verify-output-continuation
description: soryu の Splash::infer の継続ループを変更するとき、継続が最大2回で、介入後の要求に continuation が付かない設計を検査する。
---

# 出力の継続

守る規則は「継続の要求は最大2回で、介入が起きた後の要求には continuation が付かない」。破れると、介入後の要求に前回の出力が再送され、反復や文法の扱いが変わる。

## 実行

1. **最初に実機で見る。** パッチ済みの Splash で `length` の応答が続くことと、`continuation` イベントが1行出ることを確認する。専用 Splash は GPU ロックを取って起動する。常駐の Splash を止めたりロックを迂回したりしない。
2. **変更ごと**にリポジトリ直下で `.claude/skills/verify-output-continuation/check.sh` を実行する。結果は `/statechart` で読む。
3. **PR 前**には壊し版と実コードを確認する。

```sh
cargo test --test splash
(cd .claude/skills/verify-output-continuation && everystate -config NoAttemptCheck.cfg Continuation.tla)
```

`NoAttemptCheck.cfg` は `attempt_id == 0` の確認を外す壊し版で、規則が破れることを定数で示す。正常版は `Continuation.cfg` で終了コード 0、壊し版は終了コード 12 になる。

## モデルと実装の対応

`src/splash.rs` の `Splash::infer` のループを写す。`continuations` は継続回数、`attempt_id` は介入回数、`attached` は直前の要求に continuation が付いていたか、`phase` は実行中・返却・失敗である。`Complete` は完了、`LengthWithContinuation`・`LengthNoContinuation`・`LengthWindowOverflow` は列あり・列なし・窓に収まらない、`GuardRetry`・`GuardFail` は介入の再試行と3回目で失敗である。`ContinuationRejected` は継続要求中（`attached = TRUE`）に拒否されて直前の `length` 応答で返却（`phase' = "returned"`）される遷移で、実装では HTTP 4xx（408 を除く）・出力開始前の `invalid_request_error` のみが対象で、`incomplete` イベントを出さない。終端の確認は、実行中が継続回数と介入回数の上限で有界で、返却・失敗から出る動作がないこととしてモデルに書く。

## 範囲外

Splash 側のパッチ、文法、GPU は対象外である。

## 同期

同期コミットは「この検査を追加したコミット」である。対応を確認してから進める。
