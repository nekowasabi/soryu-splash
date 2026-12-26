# soryu-splash

Splash（ローカル推論エンジン）と、箱の中で動くコーディングエージェント pi をつなぐ実行環境の試作。設計は local-llm-hub の [PR #60](https://github.com/nekowasabi/local-llm-hub/pull/60) にある `docs/splash-pi-integration-design.md` に従う。今あるのは第一段（3.5 節）で、変えたのは中継だけである。

```
pi（サンドボックス内） ⇔ 中継 engines.py ⇔ llama-swap ⇔ Splash（muse-glimmer）
```

本番の Splash、llama-swap、muse-glimmer の設定は変えていない。pi-local-coding も変えていない。

## 第一段で変えたこと

どれも `engines.py` にある。1〜3 は `muse-glimmer` のときだけ効き、ほかのモデルは従来の値のままである。

| | 従来 | 設計書 | 第一段 | 今 |
|---|---:|---:|---:|---:|
| 1. 推論強度 `reasoning_effort` の既定 | medium | 指定なし | medium | **xhigh** |
| 2. 思考上限 `thinking_token_budget` | 送らない | 3,000 | 6,000 | **24,576** |
| 3. 出力上限 `max_tokens` | 6,000 | 16,384 | 32,768 | 32,768 |
| 4. 要求ごとの計測 | なし | あり | あり | あり |

出力上限を設計書の倍にしたのは、大きくて長く動く作業を前提にするためである。

### 推論強度

所有者の決定（[issue #5](https://github.com/nekowasabi/soryu-splash/issues/5)）で、既定を xhigh にした。Splash は `xhigh` をそのまま受け付け、モデルには `Reasoning strength: 512` と伝わる（medium は 32、high は 256）。別の段階への読み替えはしていない。

既定は 2 か所で決めている。pi は何もしなければ medium を送るので、pi の設定（`modelThinkingLevels`）で muse-glimmer だけ xhigh にする。強度を送らない OpenCode には、中継が xhigh を補う。補わないと、本番の Splash の既定である low で動く。対話中に Shift+Tab で選んだ強度は、これまでどおりそのまま送る。Ctrl+P でほかのモデルに切り替えると、そのモデルの従来の既定（Qwen は medium、NemoChonk は high）になる。

思考上限を 24,576 に上げたのは、6,000 のままでは xhigh の思考を切るためである。実務 14 問では、上限なしの xhigh の推論が最長 17,006 トークンになり、7 問が 6,000 を超えた。上限を外さなかったのは、推論だけで出力上限を使い切り、本文の無い応答で終わるのを防ぐためである。文脈の残りが 32,768 トークン以上あれば、推論が上限に達しても 8,192 トークンが回答に残る。

会話が長くなって残りがそれを切ると、Splash は思考上限を縮め、回答に残る分は文脈の残りの 4 分の 1 以下になる。残り 16,000 なら 4,000 で、第一段の約 11,600 より少ない。第一段の 13 課題で完了した 1,672 応答のうち、回答がこの分より長かったものは 120 件ある（思考上限 6,000 で同じ計算をすると 50 件）。長い会話で xhigh の推論が上限に達すると、ツール呼び出しが途中で切れるおそれがある。実際にどれだけ起きるかは測っていない。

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

初回は `~/.local/bin/soryu` へのリンクを作り、足りなければ uv と pi を導入する。既存の `pilocal` には触らない。コマンドの引数、箱の作り、鍵の扱いは [pi-local-coding](https://github.com/nekowasabi/pi-local-coding) と同じである。

## 測定結果

2026-12-25 に、従来の記録と同じ Terminal-Bench 4.1 の 13 課題を、本番の muse-glimmer で 1 回ずつ動かした。1 課題は 30 分で打ち切った。このときの設定は第一段（medium、思考上限 6,000）で、xhigh ではまだ測っていない。

**設計書の合格条件（本文の無い長さ切れで終わる試行が 1 件以下）には届かなかった。** 9 件から 4 件に減ったが、上限を倍にしても途中のトークン切れは起きる。

| | 従来 | 第一段 |
|---|---:|---:|
| 本文の無い長さ切れで終わった試行 | 9 / 13 | 4 / 13 |
| そのうち、推論が出力上限を使い切ったもの | 6 | 0 |
| 長さ切れの応答 | 42 / 379（11.1%） | 34 / 1,723（2.0%） |
| ├ 出力上限で切れた | 40（上限 6,000） | 2（上限 32,768） |
| └ 文脈の終わりで切れた | 2 | 32 |
| 長さ切れに使った時間 | 1,048 / 3,518 秒（29.8%） | 511 / 8,386 秒（6.1%） |
| 文脈あふれで終わった試行 | 0 | 1 |
| 解題 | 0 / 採点 12 | 1 / 採点 13 |
| 30 分の時間切れ | （打ち切りなし） | 3 |

従来の記録には 30 分の打ち切りが無い。ただし、採点した 12 試行はどれも 11 分以内に自分で終わっていたので、打ち切りの有無は従来の数字に影響しない。どの課題も 1 回ずつなので、解題数の差が上限の効果かどうかは分からない。

### 倍にした上限は効いたか

- 思考上限 6,000 は効いた。上限に達した 17 応答のうち 15 件はツール呼び出しまで進んだ。残る 2 件は、文脈の残りが 121 と 532 トークンしか無いときに切れた。3,000 を超えて自分で推論を終えた応答も 14 件あり、設計書の 3,000 ならこれらは途中で閉じられていた。文脈の残りが 32,768 を切ると、Splash は残りに合わせて思考上限を縮める。17 件はこの縮んだ上限で数えた。
- 出力上限を 6,000 から上げたことは効いた。6,000 を超えて完了した応答が 19 件ある。一方、16,384 を超える部分が役に立った例は無い。完了した応答の最長は 13,903 トークンで、16,384 を超えた 6 応答はすべて切れた。

### 残った長さ切れの内訳

| 種類 | 件数 | 時間 | 説明 |
|---|---:|---:|---|
| 文脈がほぼ埋まってからの応答 | 28 | 110 秒 | 入力が 60,000 トークンを超えていた。中継が使用量を pi に返さないので、pi は圧縮を始めるのが遅れる。ほかに、入力だけで文脈を超えて Splash が断った要求が 16 件ある |
| 16,384 を超えて伸び続けた応答 | 6 | 402 秒 | 2 件は出力上限で、4 件は文脈の終わりで切れた。2 件は pi が会話を圧縮するための要約で、そのうち中身が残る 1 件は 552 行中 58 種類の行の繰り返しだった。残る 4 件は本文が無く、途中で切れたツール呼び出しと見られる（未検証）。生成は毎秒 301〜588 トークンで、完了した長い応答の中央値 142 より速い |

**試行を終わらせたのは 2 つ目である。** 長さ切れで終わった 4 試行は、どれも伸び続けた応答で終わった。文脈あふれで終わった biped-contact-dynamics も、32,768 で切れた要約に続きをつないだものが文脈に戻り、次の入力が 70,645 トークンになって止まった。1 つ目の 28 件に、単独で試行を終わらせたものは無い。

このため、設計書の第二段（中継が使用量を pi に返す）は 1 つ目の 28 件と、断られた 16 件を減らす見込みだが、それだけでは合格条件の「長さ切れで終わる試行」は減らない見込みである。減らすには、伸び続けた応答で試行を終わらせない手当てが要る。上限を上げても直らない。

### 課題ごとの結果

| 課題 | 従来の終わり方 | 第一段の終わり方 | 要求 | 長さ切れ |
|---|---|---|---:|---:|
| react-lead-form | 長さ切れ | **解題** | 6 → 31 | 1 → 0 |
| gsea-proteomics | 長さ切れ | 時間切れ | 15 → 184 | 1 → 1 |
| ks-solver-cpp | 長さ切れ | 時間切れ | 2 → 49 | 1 → 0 |
| telecom-entity-resolution | 長さ切れ | 時間切れ | 37 → 70 | 3 → 4 |
| biped-contact-dynamics | 長さ切れ | 文脈あふれ（要約が 32,768 を超えて伸び、次の入力が 70,645 トークン） | 8 → 337 | 1 → 11 |
| formal-crypto | 長さ切れ | 長さ切れ（出力 32,768。推論は 95 だけで、残りはツール呼び出しと見られる） | 55 → 19 | 3 → 1 |
| shadow-relay | 長さ切れ | 長さ切れ（出力 23,700 で文脈の終わり） | 9 → 54 | 1 → 3 |
| sound-change-cascade | 長さ切れ | 長さ切れ（出力 18,341 で文脈の終わり） | 22 → 89 | 1 → 4 |
| vf2-speedup-networkx | 長さ切れ | 長さ切れ（圧縮の要約が 32,135 まで伸びて失敗） | 9 → 754 | 2 → 10 |
| vllm-deepseek-streaming | 中継が拒否 | 中継が拒否（本文に `<think>` を含む） | 11 → 29 | 0 → 0 |
| foodstuff-beta-activity | 正常終了、未解題 | 正常終了、未解題 | 16 → 11 | 0 → 0 |
| roy-polymorph-cn | 正常終了、未解題 | 正常終了、未解題 | 12 → 10 | 0 → 0 |
| freecad-platform-drawing | 途中で終わり、採点なし | 正常終了、未解題 | 177 → 86 | 28 → 0 |

vllm-deepseek-streaming の従来の原因は推測だったが、同じ課題で `refused` に `think tag` が残り、この規則で終わることを確かめた。

### そのほかに分かったこと

- 入力の 95.0% は prefix キャッシュから再利用されていた。要求の計 8,388 秒のうち、入力処理は 2,581 秒、生成は 5,732 秒。
- 測定中に Splash の要求数は 1,708 増えた。こちらの記録は 1,707 件（エンジンに届く前に断られた 16 件を除く）なので、ほかの利用の混入は多くて 1 件である。Splash の再起動は無かった。

### 実務 14 問

推論強度と思考上限を変えて、出力上限 32,768 で 1 回ずつ解かせた。medium の 3 行は第一段の記録、xhigh の 2 行は 2026-12-26 の測定である。

| 推論強度 | 思考上限 | 正解 | 上限に達した問題 | 推論の合計 | 最長の推論 | 所要時間 |
|---|---:|---:|---:|---:|---:|---:|
| medium | なし | 12 / 14 | 0 | 21,501 | 2,969 | 225 秒 |
| medium | 6,000 | 13 / 14 | 0 | 20,600 | 2,969 | 218 秒 |
| medium | 2,000 | 14 / 14 | 3（3 問とも正解） | 18,995 | 2,000 | 204 秒 |
| xhigh | なし | 14 / 14 | 0 | 112,938 | 17,006 | 819 秒 |
| **xhigh** | **24,576** | **14 / 14** | 0 | 112,134 | 19,421 | 823 秒 |

今の設定（最後の行）は全問正解だった。第一段の設定に比べて、推論は 5.4 倍、時間は 3.8 倍になる。同じ 14 問の問題文を `--print` で中継に通すと、`requests.jsonl` の `reasoning_tokens` は 14 問とも増え、合計は 18,030 から 66,095 になった。medium でも 12〜14 問は解けるので、14 問を 1 回ずつ解いた差だけでは、xhigh のほうが正しく解けるとは言えない。

第一段で思考上限 2,000 も測ったのは、6,000 に達する問題が無かったためである。

思考上限を送ると、上限に達しない問題でも回答の長さが変わることがある（14 問中、medium では 8 問、xhigh では 9 問）。上限なしの medium をもう 1 回測ると、14 問とも前の回と同じ長さと正誤になった。違いは回ごとの揺れではなく、項目を送ったことで生じている。Splash の中で何が変わるのかは調べていない。

記録は Mac Studio の `~/.local/state/local-llm-hub/tbench-jobs/tb41-soryu-stage1/` と `~/.local/state/local-llm-hub/evidence/j20261225-dac59b/`、xhigh の測定は `~/.local/state/local-llm-hub/evidence/j20261225-815b77/` にある。応答の本文を含むものがあるので、このリポジトリには入れない。


## 測り直す

13 課題。止まったら 1 行目のコマンドをジョブ名だけで実行すると、残りから続く。設定を変えて測るときは、ジョブ名も変える。

```sh
sh bench/tbench41/run.sh tb41-soryu-xhigh --agent-timeout-multiplier 0.0625 \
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
python3 bench/tbench41/report.py ~/.local/state/local-llm-hub/tbench-jobs/tb41-soryu-xhigh --cuts
```

実務 14 問。問題と採点は `~/repos/local-llm-hub` から読み込む。起動スクリプトがハブと同じ GPU ロックを取り、一時 Unix ソケットに Splash を起動する。検証コマンドが終了するとサーバーも停止する。接続先は `--socket` または `--port` で明示し、8080 と 5800 は使えない。

```sh
scripts/start-splash-soryu.sh --context 262144 -- sh -ec '
  python3 -B bench/practical.py --socket "$SORYU_SPLASH_SOCKET" --effort xhigh --max-tokens 32768 --budget 24576
  python3 -B bench/practical.py --socket "$SORYU_SPLASH_SOCKET" --model glimmer_1_5 --effort high --stream
  python3 -B bench/concurrency_probe.py --socket "$SORYU_SPLASH_SOCKET" --tokens 32768 --sessions 8 --stream
'
```

実務問題の出力枠は既定で 16,384 トークン。`high` と `xhigh` では出力枠が 16,384 以上の場合、思考上限を 12,288 とする。`--budget` で変更できる。`--cache-salt` を省略すると毎問異なる値を使う。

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
