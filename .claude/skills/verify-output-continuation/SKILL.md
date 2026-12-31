---
name: verify-output-continuation
description: soryu の Splash::infer の継続ループを変更するとき、継続が最大2回で、介入後の要求に continuation が付かない設計を検査する。
---

# 出力の継続

まずパッチ済みの Splash で `length` の後に本文が続き、`continuation` イベントが1行出ることを確認する。専用環境は GPU ロックを通して起動する。常駐環境の停止とロックの迂回は禁止。

リポジトリ直下で `.claude/skills/verify-output-continuation/check.sh` を実行する。PR 前には `--pr` を付ける。反例は介入後の要求へ直前の出力が混入しなかったか、送信順で確認する。

モデルが扱うのは `Splash::infer` の制御だけ。継続を拒否された時点と本文の出力開始後の切断を区別する。サーバー側のパッチ、文法、GPU の挙動は実機で確かめる。
