---
name: verify-required-tests
description: soryu の自動探索で、明示された必須テストが未実施のまま Complete になる誤りを検出する。公開入力、既存検査の収集、代替検査、候補の検証・採用・反映を変更するときに使う。
---

# 必須テストを完了判定まで保持する

**守る規則**　利用者が必須と指定したテストが全て、採用する候補に対して合格するまで `Complete` を返さない。欠落を記録せず残りのテストだけを評価すると、利用者が未確認の成果物を合格と受け取る。

## 実行

1. **初回・症状報告時・PR 前は実物で再現する。** リポジトリ直下で `.claude/skills/verify-required-tests/check.sh --pr` を実行する。最初に実際の `soryu serve` と通常の `soryu -p` で、停滞、独立検査、別案の選択、確定まで進める。推論応答だけを専用のローカルソケットで固定し、GPU や利用者の設定を使わない。`live.log` がない、探索に入らない、候補が確定しない場合は再現条件を直してから進む。
2. **再現済みの変更ごとに** `.claude/skills/verify-required-tests/check.sh` を実行する。Cargo の結合試験で編集前の原本固定、容量超過、件数と公開資料の上限、未実施の識別子と理由、実行対象からの明示的な除外を確認し、sTLA+ の現行設定と Lean の証明を検査する。PR 前には旧規則のモデル検査、一時コピーでの壊し版と旧規則の実行、元の対照の再確認も行う。
3. **TLA+ の各結果を pstack の `/statechart` で読む。** `Required.tla` に対する現行の `Required.cfg` と旧規則の `Dropped.cfg` を別々に確認する。表示名は `states.mjs`。Lean の監査対象は `Required.lean` の `Required.audit`、表示名は `lean-view.mjs`。生成物は作業ツリー外に置く。Lean 単独のコンパイルと公理の照合も必須。

Rust と Cargo、Python 3.10 以降、sTLA+ 1.49.0、Lean 4.34.1 を使う。Lean は `LEAN_SYSROOT`、`PATH`、mise の順に探す。PR 前の一時ビルドは Cargo の取得済み依存を使う。出力先は検査開始時に表示する。

## 結果の読み方

- 終了コード0は対象の検査が全て通過した場合に限る。現行の `NoFalseComplete` 違反や実機の不一致は未解決の指摘として扱う。PR 前の検査では旧規則だけで反例を検出する。ビルド失敗、道具不足、再現失敗、証明エラーは判定不能とする。
- `gate` は `restore` が選んだ候補に絞り、指定した識別子ごとに `existing_test` の結果か `skipped` を探す。読めない、空、容量超過、代替検査への移行は、それぞれ理由と対象を追えるログを1行残すこと。生成検査で同名の検査を作っても原本の合格にはならない。
- `Dropped.json` の反例を状態ごとに `variants.log` と突き合わせる。現行でも失敗する場合は `Required.json` と `live.log` を調べる。両方を読めない場合は `both_missing`、片方なら `missing` と `first_missing`、空なら `empty`。補助検査の合格や残りだけの合格で完了すれば実装の問題。再現できなければ、公開ファイルの選定、読み取り、検査の種別、採用候補がモデルと一致するかを先に調べる。
- `variants.log` では未実施の記録を削った版と欠落を捨てる旧規則がどちらも誤完了し、元の実装でチェックが再び通ることを確認する。検査が壊し版を見逃したら検証側を直す。

## 対応箇所と同期

基準コミットは `bb8b39ff1eb09cde47592b1cb933e9efce778aaa`。対象には未コミットの変更がある。修正前のソースツリーは `fd1243ef3403e21521e718c999a0bf4b5c53c91a`。検査した作業ツリーの `src/solver/blind.rs` は Git オブジェクト名 `1b7eda40d6105e7715dda24047be094f70147958` に対応する。基準コミット単独では再現できない。

| 検査 | ファイルと関数 |
|---|---|
| 通常実行から探索へ | `src/daemon.rs` の `drive`、`src/agent.rs` の `Agent::drive`、`src/solver/primary.rs` の `Primary::run` と `isolate` |
| 原本の保持、未実施、代替検査 | `src/solver/blind.rs` の `requested_tests`、`test_use`、`paths_in`、`public_paths`、`BlindInput::capture`、`existing_tests`、`src/tools/workspace.rs` の `transaction`、`src/solver/falsify.rs` の `Search::falsify` |
| 検査結果と採用 | `src/solver/gate.rs` の `verify`、`GateVerdict::satisfies_requirements`、`src/solver.rs` の `Search::run`、`SearchOrchestrator::solve` |
| 最終状態 | `src/solver/publication.rs` の `Candidate::awaiting_proof`、`confirm_originals`、`adoption_status`、`assess`、`Search::finish_saved`、`publish`、`src/epistemic.rs` の `decide`、`src/agent/adoption.rs` の `Session::publish` |

モデルは停滞から独立検査に入った場合の明示された必須テストを扱う。自然言語からの必須性の判定、選ばれなかった候補の正しさ、並行編集の安全性、速度は保証しない。[検証項目と適用範囲](../../../docs/requirements/issue47-required-tests.md)を参照。

変更時は `/maintain-formal-verification-skill` で実装・設定・反例・証明・実機試験を対応させる。仕様どおりに直ったら現行の設定を更新し、旧規則を壊し版として残す。変更後のコミットで対応を確認してから同期記録を進める。
