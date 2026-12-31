---
name: verify-history-handoff
description: soryu の履歴再構成と引き継ぎメモの保存を、要約の成否にかかわらず本推論へ進む設計として検査する。
---

# 履歴再構成と引き継ぎメモ

リポジトリ直下で `.claude/skills/verify-history-handoff/check.sh` を実行する。PR 前には `--pr` を付ける。検査器がなければ未検証として止める。Java 版を使う場合は `TLA2TOOLS_JAR` を指定する。

前回のメモを失うと、完了済みの操作を繰り返しかねない。失敗時は `src/agent.rs` の `try_handoff` と `src/vcm.rs` の `rebuild_with_handoff` を照合する。本推論に進めない場合は `infer_turn` が推論枠を解放する時点を追う。

モデルは再構成3回までを扱う。要約中の取消は再構成しない終了経路。要約の質、トークン数、実時間、ツールの正しさ、取消の詳細は対象外。
