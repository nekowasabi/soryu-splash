# soryu-splash

Splash（ローカル推論エンジン）と、箱の中で動くコーディングエージェント pi をつなぐ実行環境の試作。設計は local-llm-hub の [PR #60](https://github.com/nekowasabi/local-llm-hub/pull/60) にある `docs/splash-pi-integration-design.md` に従う。今あるのは第一段（3.5 節）で、変えたのは中継だけである。

```
pi（サンドボックス内） ⇔ 中継 engines.py ⇔ llama-swap ⇔ Splash（muse-glimmer）
```

本番の Splash、llama-swap、muse-glimmer の設定は変えていない。pi-local-coding も変えていない。

## 第一段で変えたこと

どれも `engines.py` の中継にある。1 と 2 は `muse-glimmer` のときだけ効き、ほかのモデルは従来の値のままである。

| | 従来 | 設計書 | ここ |
|---|---:|---:|---:|
| 1. 思考上限 `thinking_token_budget` | 送らない | 3,000 | **6,000** |
| 2. 出力上限 `max_tokens` | 6,000 | 16,384 | **32,768** |
| 3. 要求ごとの計測 | なし | あり | あり |

上限を設計書の倍にしたのは、大きくて長く動く作業を前提にするためである。

思考上限に達すると、Splash が推論を閉じて回答へ進ませる。出力上限は推論と回答の合計に掛かる。Splash は出力を「65,536 − 入力」までに切り詰めるので、入力が 32,768 トークンを超えると 32,768 までは出せない。このとき長さ切れになった応答は文脈あふれとして pi に返し、pi に会話を圧縮させる。

### 計測の 1 行

上流の応答ごとに 1 行を `~/.local/state/soryu-splash/requests.jsonl` に足す。場所は環境変数 `SORYU_REQUEST_LOG` で変えられる。会話、推論、ツール引数の中身は書かない。

| 項目 | 意味 |
|---|---|
| `at`・`sec` | 要求を送った時刻と、応答までの秒数 |
| `model`・`effort`・`max_tokens`・`thinking_token_budget` | 送った条件 |
| `part` | 0 は最初の要求。1 以上は、切れた本文の続きを求めた要求 |
| `prompt_tokens`・`cached_tokens` | 入力と、そのうち再利用した分 |
| `state_source`・`reuse_end` | 再利用した状態の置き場所と、再利用が止まった理由 |
| `reasoning_tokens`・`completion_tokens` | 推論と、推論を含む出力の合計 |
| `prompt_ms`・`predicted_ms` | 入力処理と生成の時間 |
| `finish`・`text`・`calls` | 終わり方、本文の有無、ツール呼び出しの数 |
| `refused` | 中継が断った理由。`length` は出力上限、`context` は文脈の終わり、`call` は壊れたツール呼び出し、`empty` は空の応答、`think tag` は本文に混ざった `<think>`、`finish` と `content` は想定外の応答 |
| `error` | 上流の失敗 |

## 使い方

```sh
bin/soryu                          # 今いるディレクトリで pi と対話する
bin/soryu --print < 指示.txt       # 標準入力の指示に、ツールなしで答えさせる
```

初回は `~/.local/bin/soryu` へのリンクを作り、足りなければ uv と pi を導入する。既存の `pilocal` には触らない。入口の引数、箱の作り、鍵の扱いは [pi-local-coding](https://github.com/nekowasabi/pi-local-coding) と同じである。

## 測定結果

測定中。終わったらここに載せる。


## 測り直す

13 課題。止まったら 1 行目のコマンドをジョブ名だけで実行すると、残りから続く。

```sh
sh bench/tbench41/run.sh tb41-soryu-stage1 --agent-timeout-multiplier 0.0625 \
  -i terminal-bench/biped-contact-dynamics \
  -i terminal-bench/foodstuff-beta-activity \
  -i terminal-bench/formal-crypto \
  -i terminal-bench/freecad-platform-drawing \
  -i terminal-bench/gsea-proteomics \
  -i terminal-bench/ks-solver-cpp \
  -i terminal-bench/react-lead-form \
  -i terminal-bench/roy-polymorph-cn \
  -i terminal-bench/shadow-relay \
  -i terminal-bench/sound-change-cascade \
  -i terminal-bench/telecom-entity-resolution \
  -i terminal-bench/vf2-speedup-networkx \
  -i terminal-bench/vllm-deepseek-streaming
python3 bench/tbench41/report.py ~/.local/state/local-llm-hub/tbench-jobs/tb41-soryu-stage1 --cuts
```

実務 14 問。問題と採点は `~/repos/local-llm-hub` のものを読み込む。

```sh
uv run --no-project --python '>=3.13' python -B bench/practical.py                # 思考上限なし
uv run --no-project --python '>=3.13' python -B bench/practical.py --budget 6000
```

中継と集計のテスト。

```sh
python3 -m unittest
uvx --from harbor==0.28.0 python -B -m unittest discover -s bench/tbench41
```

## 移植元

| ファイル | 移植元 |
|---|---|
| `engines.py`・`supervisor.py`・`contracts.py`・`observe.py` とテスト、`bin/`、CI | pi-local-coding `f9bcca3` と未コミットの差分（`engines.py` の SHA-256 は `c128c326a783…`。従来の測定と同じもの） |
| `bench/tbench41/`・`scripts/tbench.sh` | local-llm-hub `f8dbef8`（ブランチ `disp/j20261224-de1749`） |
