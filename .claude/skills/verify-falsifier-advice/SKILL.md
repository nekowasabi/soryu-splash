---
name: verify-falsifier-advice
description: Issue 40 の反証器と Terminal-Bench の公式成績の分離を Lean 4 で検証する。採点結果の表示、助言の記録、検査エラーの扱いを変更するときに使う。
---

# 反証器の助言と公式成績

[名寄せで起きた誤棄却](https://github.com/nekowasabi/soryu-splash/issues/40#issuecomment-8205015745)を基準にする。リポジトリ直下で `.claude/skills/verify-falsifier-advice/check.sh` を実行する。PR 前には `--pr` を付ける。再現できないときは停止する。

## 実行環境と証拠

- Python 3 と Lean 4.34.1 対応の `statechart` が必要。別の導入先は `STATECHART` で指定する。
- 実機再現には Docker、実験アーカイブの `image/Dockerfile` から作ったイメージ、保存済みジョブと公開入力が必要。移動先は `AFBR_EXPERIMENT`、`TBENCH_JOBS_DIR`、`HARBOR_TASK_CACHE` で指定する。
- `exit-code`、`probe.log`、`report.csv` を照合する。生ログには入力レコードの識別値が含まれる。共有は判定と集計に限る。証明は `report.md` で未証明箇所と公理がないことを確認する。

## 判定の境界

`Advice.lean` は閾値判定済みの公式成績を扱う。実装との対応は代表入力に限る。未実行課題の補完、壊れた入力、集計の分母、反例の科学的妥当性、提出制御、巻き戻しは証明しない。

レポートだけが失敗したら公式報酬、表示成績、助言の順に追う。証明だけが失敗したら記録操作を見直す。仕様変更時は欠測と壊し版を含めて `/maintain-formal-verification-skill` で対応を確認する。
