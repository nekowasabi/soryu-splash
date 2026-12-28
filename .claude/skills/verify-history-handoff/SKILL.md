---
name: verify-history-handoff
description: soryu の履歴再構成と引き継ぎメモの保存を、要約の成否にかかわらず本推論へ進む設計として検査する。
---
# 履歴再構成と引き継ぎメモ
守る規則は「要約の成否にかかわらず、履歴の再構成は必ず終わって本推論へ進み、一度保存した引き継ぎメモ（handoff_note）は失われない」。これは実装済みであり、同期コミットは `069cd78187f13332ee26cab6462242a6be7aba49`。破れたときの害は、失敗時に前回のメモが消え、再構成後の本推論が背景・直近の修正を失い、完了済みツールの再実行や誤った継続を招くこと。また再構成が終わらなければ本推論へ進めず、セッションが行き止まりになる。`Handoff.tla` の変更は不要。
## 実行
リポジトリ直下から次を実行する。確認した版は everystate 0.4.14。利用できない環境は Java と TLC 2.19 の jar を TLA2TOOLS_JAR で指定する。いずれもない場合は未検証で止める。
```sh
.claude/skills/verify-history-handoff/check.sh
```
## モデルと実装の対応
- `src/agent.rs`: `prepare` は `HIGH_WATER`（190,000 トークン以上）と `prompt_ratio_trigger`（64,000 トークン以上かつ直近8ターンの入力処理時間の割合が25%を超えた）で再構成し、`try_handoff` で要約推論を試み、`run` の `RepeatedGeneration` 分岐で `WorkingMemory::rebuild` を使う。`infer_turn` は `TurnScheduler::acquire` でレーンを取得する。
- `src/vcm.rs`: `WorkingMemory::rebuild_with_handoff` は、要約があればそれを、なければ直近の内部メモの `handoff_note` を引き継ぐ。`rebuild` は `rebuild_with_handoff` に `None` を渡すラッパーである。
- `src/scheduler.rs`: `TurnScheduler::acquire` と `Lane` の解放は、要約推論と本推論を順に制御する。両者は `infer_turn` の `acquire` を順に使う。
モデルは変数 `phase`・`note`・`saved`・`lane`・`round` のみで、再構成は最大3回。`KeepNote` は失敗時に前回メモを残すか切り替える。終了状態以外で行き止まりにならないことと、レーンの二重取得がないことを検査する。終了状態には自己ループの `Done` を置く。
## 範囲外
トークン数・比率の実測、要約本文の品質、ツール実行の正しさ、期限・取消の詳細はモデル外。`SummaryCancel` は要約中の取消で再構成せず終了する例外として扱う。
## PR 前の確認
リポジトリ直下から次を実行する。
```sh
cargo test --test agent
cargo test --lib vcm
```
## 壊し版の確認
壊し版 `LostNote.cfg` は `KeepNote = FALSE` で、保存済みメモを失敗時に失う。次で終了コード 12 と違反が出ることを確認する。
```sh
(cd .claude/skills/verify-history-handoff && everystate -config LostNote.cfg Handoff.tla)
```
