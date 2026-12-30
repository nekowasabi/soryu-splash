---
name: verify-falsifier-advice
description: Issue 40 の反証器と Terminal-Bench の公式成績の分離を Lean 4 で検証する。採点結果の表示、助言の記録、検査エラーの扱いを変更するときに使う。
---

# 反証器の助言と公式成績

守る規則は、どの助言を何件記録しても、提出物に表示する公式成績が変わらないこと。反証器が要件を誤解すると、公式合格を不合格として報告するおそれがある。[実験と採用方針](https://github.com/nekowasabi/soryu-splash/issues/40#issuecomment-8205015745)

## Run

リポジトリのルートから実行する。

- 普段の変更時は `.claude/skills/verify-falsifier-advice/check.sh`。Python 3 で実際の採点レポートのコマンドを起動し、続いて `/statechart` で Lean 4.34.1 の定理を監査する。初回はツールの取得に時間がかかる。`STATECHART` でインストール済みの実行ファイルを指定できる。
- PR 前は `.claude/skills/verify-falsifier-advice/check.sh --pr`。最初に名寄せの保存済み提出物で誤棄却を再現する。Docker、ローカルの実験イメージ、実験アーカイブ、Harbor の公式ジョブと対応する公開入力が必要。保存場所を移した場合は `AFBR_EXPERIMENT`、`TBENCH_JOBS_DIR`、`HARBOR_TASK_CACHE` を使う。イメージ作成元は実験アーカイブの `image/Dockerfile`。再現できない場合はその時点で止める。
- 実験時の検査が終了値42で不一致を報告し、同じ提出物を採点レポートが `solved` と表示することを確かめる。その後、レポートの一時コピーで助言による自動棄却を有効にし、不一致を検出できることを確認する。正本には書き込まない。
- 証拠の保存先は実行時に表示する。再現時は `exit-code`、`probe.log`、`report.csv` を照合する。生ログには入力レコードの識別値が含まれるため、共有には判定と集計を使う。証明の証拠は `report.md`、`lemmas.mmd`、`proof.mmd`。終了値0に加え、監査結果が未証明箇所と公理のない閉じた証明であることを確認する。

## 対応と限界

同期コミットは `262afbfe69180b26dca7d6b43b1c53307a697b5b`。対象は `bench/tbench41/report.py` の `row` と、その表示経路 `load` → `main`。公式報酬が1以上なら合格、未満なら不合格、欠落なら未採点とする。未実行課題の補完、壊れた入力ファイル、集計の分母は対象外。

`Advice.lean` の `officialGrade` は閾値比較済みの結果を受け取る。`record` は提案する記録操作、`history_preserves` は任意長の有限履歴についての帰納証明。現行レポートは助言を成績計算に使わない。`check.py` のメタデータ内の `advice` はこの分離を検査するための入力で、製品の助言 API ではない。Lean の証明対象はこの契約モデル。Python との対応は実際のコマンドで代表入力を照合する。反例の科学的妥当性、Rust の提出制御、将来の巻き戻し処理は別途検証する。

レポート側だけ失敗した場合は、公式報酬・表示成績・助言の順に照合する。Lean 側が失敗した場合は記録操作が成績を書き換えていないかを確認する。仕様を変える場合は該当関数・欠落時の処理・壊し版の期待動作を確認し直してから同期コミットを進める。保守には `/maintain-formal-verification-skill` を使う。
