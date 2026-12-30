# Muse Glimmer 1.5 と soryu の Terminal-Bench 4.1 比較

2026年12月30日。公開集計と保存済み採点を照合した。追加推論は行っていない。

## 判定

外部の広い課題集合ではおおむね3割台半ば。soryuの0/8は以前に落ちた課題を選んだ再試験であり、全66問の正答率は推定できない。最も検証価値が高いのは、他の実行系で成功例があり、soryuでも公開例の部分点が伸びた音韻規則。

## 原典の照合

| 評価 | 結果 | 比較上の注意 |
|---|---|---|
| [Artificial Analysis](https://artificialanalysis.ai/articles/meta-muse-glimmer-1-5) | Glimmer 1.5 xhigh 34.8%、初代 high 0.5%、Qwen4 35B A3B xhigh 21.2% | [Meta](https://huggingface.co/meta-models/Muse-Glimmer-1.5-30B)の34.9は同じ評価系列。[評価方法](https://research.meta.ai/static/muse-glimmer-1-5-evaluation-methodology#page=4)は66問、各3回の平均、mini-swe-agent |
| [Vals AI](https://www.vals.ai/benchmarks/terminal-bench-4-1) | 37.37% | Mini-SWE-agent。1試行当たりの表示は1時間14分 |
| [Javier Cacheiro](https://javicacheiro.com/blog/muse-glimmer-15-vs-qwen4-35b) | 21/62、Qwen4 は9/62 | 4問除外、各1回。Glimmer の中央値52分。4.1はmini-swe-agentで実行。Piを含む比較は2.0 |
| [MadWeights](https://madweights.ai/bench/terminal-bench-4-1-open-models-two-tesla-v100s) | 単独17/49、共通集合12/35、Swift-Qwen4 は4/35 | 8時間上限。無効なツール呼び出しによる途中終了は12/51。比較相手はSwift版 |
| [fast-agent](https://fast-agent.ai/benchmarks/methodology/terminal-bench-4-1-subset/) | 19問×各5回、課題固有の期限 | 0.11.6の補正前は両強度とも39/95。インフラ障害の再試行反映後はhigh 40/95、xhigh 42/95 |

Xの4投稿は本文未確認。Muse Code、量子化別の差、RTX 5090の評価は提示情報として扱う。Macでの外部事例の有無も未確定。

## 共通課題

[fast-agentの公開JSON](https://github.com/evalstate/fast-agent/tree/02ce8c535cd6cfdb8d2edbbb0048faa457ace8dc/docs/benchmark_data/tb41/runs)の各課題の成功記号を数え、[Rust版の11問](../evidence/pr5/README.md)と課題名で結合した。各列は判定済みの試行数。比較は名前単位で、環境や課題パッケージの完全一致は未検証。

| 課題 | soryu PR-5 | 0.11.2 high | 0.11.2 xhigh | 0.11.6 high | 0.11.6 xhigh |
|---|---:|---:|---:|---:|---:|
| sound-change-cascade | 0/1 | 3/5 | 5/5 | 4/5 | 3/5 |
| gsea-proteomics | 0/1 | 0/5 | 0/5 | 0/5 | 0/5 |
| react-lead-form | 1/1 | 3/5 | 3/5 | 5/5 | 5/5 |
| telecom-entity-resolution | 1/1 | 5/5 | 4/5 | 5/5 | 5/5 |
| vllm-deepseek-streaming | 1/1 | 1/5 | 1/5 | 2/5 | 2/5 |
| 合計 | 3/5 | 12/25 | 13/25 | 16/25 | 15/25 |

未解決8問との共通部分は先頭2件。fast-agentの4設定合算は音韻規則15/20、GSEA 0/20。同じ課題を繰り返した記録で、独立な20課題の成績には換算できない。0.11.6の詳細は [high](https://github.com/evalstate/fast-agent/pull/1260) と [xhigh](https://github.com/evalstate/fast-agent/pull/1258) を参照。

## 優先する検証

[改善A〜E](../evidence/afbr/a-e/README.md) の音韻規則は公開例709/780、公式0。保存ジョブ tb41-afbr-a-e-20261230-165300 でエージェント実行は約14分40秒、GSEAは約10分42秒。両試行とも30分の上限に余裕があった。ログだけでは早く終わった理由や、残り時間を使った場合の効果は分からない。

1. 音韻規則とGSEAで、同じMac、モデル、入力、30分上限で各5試行。現行設定と、進捗が続く間だけ追加修正を許す設定を交互に実行する。公式合格数、成果物の有無、終了理由、使用量を記録する。公開例一致率だけで採用しない。
2. 同じ条件で推論強度とサンプリングを一要因ずつ比較する。fast-agentは温度1、top_p 0.95、top_k 64、PTC有効。soryuは主軌道の既定温度0、high。モデルの配信経路や量子化も異なるため、既存結果から個別要因の寄与は特定できない。
3. 全体性能の比較には、成功済みを含めて対象課題と欠測の扱いを先に固定する。同条件で実行可能な課題の成績と全体へのカバー率を併記する。
