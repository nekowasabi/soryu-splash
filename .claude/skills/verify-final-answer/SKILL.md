---
name: verify-final-answer
description: Agent::run の検証必須モードで、古い検証結果が完了扱いされないことを確認する。提出直前の照合・再確認・未検証回答を変更するときに使う。
---

# 最終回答の検証

リポジトリ直下で `.claude/skills/verify-final-answer/check.sh` を実行する。症状の報告があった場合と PR 前には `--pr` を付ける。Cargo、Git、Python 3 と Lean 4.34.1 対応の `statechart` が必要。別の導入先は `STATECHART`、証明図の保存先は作業外の新規または空の `PROOF_OUT` で指定する。

## 判定の境界

`FeatureMap.lean` が扱うのは検証必須モードで、回答が空でなく、ダイジェスト取得に成功した時点の最終回答分岐。通常モード、検証内容の正しさ、走査範囲、先に到達した期限とターン上限、取消は対象外。照合後の並行書き込みを防ぐ保証はない。

統合試験だけが失敗したら、ファイルの変更時点と再取得した値、表示と履歴を照合する。モデル応答はスタブ。証明だけが失敗したら `finish` と `expected` の対応を確認する。実装、モデル、壊し版を一緒に保守し、必要に応じて `/maintain-formal-verification-skill` を使う。
