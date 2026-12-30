# AFBR の候補を保存して独立採点する

[Issue #40 の実装計画](https://github.com/nekowasabi/soryu-splash/issues/40#issuecomment-8220648572) に従い、探索が選んだ提出物と、生成した各候補を分けて評価する。比較の4試行は段階0の全条件を満たしてから始める。事前確認に使った試行は比較に含めない。

## 実験版を固定する

1. リポジトリのルートで `cargo build --release --locked` を実行する。
2. [実験条件](../../README.md#terminal-bench-の実験条件を指定する) を設定する。候補を保存する場合は `SORYU_CAPTURE_CANDIDATES=1` と試行時間を明示する。
3. GPU を取得する前に Python 3.13 で次の記録を作成する。出力先には非公開の新規ディレクトリを指定する。

```sh
uv run --no-project --python 3.13 python -B bench/tbench41/snapshot.py "$NEW_SNAPSHOT" \
  --splash "$HOME/opt/splash-1.9.3-muse-affine/splash" \
  --models "$HOME/models/muse-glimmer-1.5-mixed" "$HOME/models/muse-glimmer-1.5-assistant"
```

`manifest.json` に Git の基点、差分、バイナリ、Splash、モデルのハッシュと試行設定が残る。`source.patch` は対象ソースの変更と未追跡の実行ファイルを含む。実験時には `agent/capture.json` のバイナリと設定、`agent/requests.jsonl` の実効値も照合する。

## 候補を回収する

条件・課題・周ごとに新しいジョブ名を使う。対象は作業場所が `/app` で、公開の `task.toml` が `/app` または `/results` の通常ファイルを個別指定する課題に限る。ディレクトリ、リンク、候補あたり合計32 MiBを超える提出物は比較できない。

`agent/candidates/<候補ID>/manifest.json` に提出先、サイズ、権限、SHA-256 を記録する。空ファイルと欠損は区別する。中断した生成も `report.py JOB --cuts` で集計する。保存状態のない候補は `candidate_without_checkpoint` に残る。

主候補と分岐の環境差は実験前に確認する。Python の依存パッケージ一覧とイメージを照合しても、作業場所の外で行った変更すべては復元できない。特に `/opt` は分岐では読み取り専用になる。外部の変更に依存する課題では分岐の効果を判定しない。

## 選択確定後に採点する

Apple container を使える環境で、公式採点を終えた試行ディレクトリと、新規の採点結果ディレクトリを指定する。課題は Harbor のキャッシュから同じ版を使用する。

```sh
uv run --no-project --python 3.13 --with harbor==0.28.0 python -B \
  bench/tbench41/replay_candidates.py "$TRIAL" "$NEW_SCORES"
```

選択候補から順に、毎回新しい環境へ提出物を復元する。生成記録、保存状態、公式提出物、選択候補の点数の不一致や採点の欠測があれば比較を止める。再採点結果は探索に渡さない。

`comparison.json` の `any_correct` は全候補の正解有無、`selection_missed` は正解があるのに選べなかったかを示す。先頭1・2・4候補の成績は候補不足なら `null` になる。親を共有する候補を独立試行の `pass@k` として扱わない。

## 探索環境が変わった試行を扱う

`dependencies_changed` は探索前後の Python パッケージ名と版の一覧のハッシュを比較する。変化があれば原則として再採点を止める。次の条件をすべて確認できた場合だけ、候補ごとの採点を続ける。

- 課題が別の採点環境を指定し、採点イメージを SHA-256 で固定している。
- 提出物は `/results` 配下の CSV、TSV、TXT だけである。
- Harbor の回収記録に欠測や追加サービスがなく、`/logs/artifacts` が空である。
- 元の実行環境と復元環境の開始時の依存関係が一致し、公式提出物と保存候補が一致する。

この場合も `comparison: "held"` を記録し、条件間の比較と選別方式の評価を止める。環境差のある試行の提出物だけを採点しても、分岐の効果は分からない。

[初回4試行の記録](../evidence/afbr/issue40-pilot/README.md) に、比較を保留した理由と候補別の結果を示す。
