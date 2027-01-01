# soryu

soryu は、[shi3z/housho3090](https://github.com/shi3z/housho3090)（HOUSHO、鳳翔）を Mac 用に作り直したものです。RTX 3090 の上で推論エンジンとコーディングエージェントを一体として設計した HOUSHO の考え方を、Apple シリコンの Mac で使えるようにしました。推論エンジンには Splash を使い、エージェント側は Rust で書いています。

HOUSHO を作り、コードと測定記録を公開してくださった作者の [shi3z](https://github.com/shi3z) さんに、心から感謝します。うまくいかなかった実験まで残された記録と[解説記事](https://note.com/shi3zblog/n/nddef49299c29)が、このプロジェクトの出発点になりました。

Mac Studio の Splash と Unix ソケットで通信する Rust 製コーディングエージェント。セッション管理、ツールの隔離実行、対話、バッチ実行を単一の `soryu` バイナリにまとめた。実行時に pi、Node.js、Python 中継、llama-swap は使わない。ベンチマーク、隔離サーバーの起動、Harbor との接続には Python を使う。

## どれくらい良くなったか

![改良前後の比較。17課題を各5回試した完遂数は70件から85件、Terminal-Bench の同じ11課題の解題数は0件から3件に増えた。所要時間は多くの項目で短くなり、4項目で長くなった](docs/images/performance.png)

- やり切る力: 17課題を各5回試して、指定条件どおりに完遂した数は 70/85 件から 85/85 件に増えた。
- 難しい課題: Terminal-Bench 4.1 の同じ11課題で、解けた数は0件、1件、3件と増えた（改良前の中継、中継を改良、Rust 版の順）。出力の長さ切れで終わる課題は7件、2件、0件と減った。各1回の結果なので、差には偶然も含まれる。
- 待ち時間: 別の生成中に送った短い質問の回答は1.76秒から0.75秒、読み取り4課題の合計は9.28秒から6.67秒になった。
- 変わらないもの: モデルの生成速度は毎秒約206トークンで、Splash を直接使う場合と同じ。
- 遅くなったもの: 割り込まれた側の生成、ファイルの多い場所での単発の検証、一部の Rust 課題、失敗理由の報告は時間が延びた。

HOUSHO とは機材も推論エンジンも違うため、速度の優劣は比べていない。測定条件と元の記録は[対話と課題実行](docs/evidence/interactive/README.md)、[セッションの信頼性](docs/evidence/session-reliability.md)、[旧中継](docs/evidence/stage1.md)、[Rust 版の最終評価](docs/evidence/pr5/README.md)にある。

## インストールと起動

このリポジトリで `make` を実行すると、リリース版をビルドし、`~/.local/bin/soryu` から `bin/soryu` へのリンクを作る。更新時も同じコマンドを使う。既存の別ファイルやシェルの設定は変更しない。`~/.local/bin` が PATH にない環境では、シェルの起動設定に `export PATH="$HOME/.local/bin:$PATH"` を追加しておく。

作業したいリポジトリで `soryu` を実行する。サーバーが未起動なら、登録済みのプロジェクト（未設定時は現在のディレクトリ）を許可範囲として専用 Splash とデーモンを起動し、接続できるまで待つ。次回からは起動中のサーバーを再利用する。他の利用者が GPU を保持している間は最大40分待つ。Ctrl+C で起動待ちを中断できる。ログは `~/.local/state/soryu/server.log` に残る。

```sh
soryu
```

`/exit` は対話だけを終了する。最後のターンが完了してから10分間仕事がなければ、自動起動したサーバーと専用 Splash は終了し、GPU を解放する。対話画面を開いたままでも、次の入力で同じセッションを再開できる。GPU をすぐ解放する場合、許可範囲の外で作業する場合、更新したバイナリを使う場合は `soryu stop` で停止する。次の `soryu` で再び起動する。

ローカルツールには macOS の `sandbox-exec` または Linux の `bwrap` が必須。検索に `rg`、子作業ツリーに `git wt` を用いる。

専用 Splash の起動には `uv` と `~/repos/local-llm-hub/bench/gpu_guard.py` を使用する。ハブの場所は `LOCAL_LLM_HUB_DIR` で変更できる。既定の専用ビルドは `~/opt/splash-1.9.3-muse-affine/splash`（公式の 1.9.3 には、この構成が使う `SPLASH_MUSE_DRAFT_MAP` と 32 行検証が無い）、重み・草稿・語彙表は `~/models/muse-glimmer-1.5-{mixed,assistant}` を参照する。ハブと同じロックを保持し、一時 Unix ソケットで起動する。soryu が自動起動する Splash は、状態ディレクトリの `splash-cache`（`0700`、それ以外なら起動を拒否）に KV を暗号化して残し、停止やアイドル解放の後も続きから使える。上限は Splash の `auto`（空きの4分の1、最大 32 GiB）。鍵は `~/models/muse-glimmer-home/Library/Application Support/Splash/thinking.key` にあり、同じユーザーのプログラムからは両方読める。消すには `soryu stop` の後で `splash-cache` を削除すること。`bench` から `start-splash-soryu.sh` を直接使う場合はキャッシュなしのままである。ジョブとして起動する場合の GPU 待機上限は60分、取得後の占有上限は既定で起動時間を含めて30分。配分の仕様と検証手順は [GPU 割り振りの検証](docs/requirements/gpu-allocation-verification.md) を参照。測定記録は [persistent-cache](docs/evidence/persistent-cache/README.md) にある。

手動で起動するには `soryu serve --root DIR` を使う。既に管理している Splash があれば `SORYU_SPLASH_SOCKET` または `soryu serve --splash-socket PATH --root DIR` で指定できる。外部から指定した Splash は `soryu stop` でも停止しない。

## 複数のプロジェクトで並列実行する

状態ディレクトリの `projects.json` に、依頼を受けるプロジェクトの絶対パスを登録する。既定の保存場所は `~/.local/state/soryu/projects.json`。以下は toybox と soryu-splash を使う場合の例。

```json
[
  "/Users/takets/repos/toybox",
  "/Users/takets/repos/soryu-splash"
]
```

設定は利用者本人が所有する通常のファイルに保存する。重複や親子関係にあるルートは登録できない。起動済みのサーバーに登録変更を反映するには、実行中の依頼が終わってから一度 `soryu stop` する。次回から muse や dots は、各プロジェクトの作業ディレクトリで `soryu -p '依頼'` を実行するだけでよい。手動起動で登録を上書きする場合は `soryu serve --root DIR_A --root DIR_B` と指定する。

各クライアントは独立したセッションを持つ。全プロジェクトでデーモンと専用 Splash を共有し、GPU の推論順を調停する。あるプロジェクトでツールが動いている間にも、別のプロジェクトは作業を進められる。再開は対象プロジェクトの中で `soryu --resume ID` を実行する。実行中のクライアントで Ctrl+C を押すとその依頼を中断する。`soryu stop` は共有サーバー全体を停止する。サーバーがメモリに置くセッションは、使用中のものを除いて64件までにする。外したセッションは、再開時に保存ファイルから復元する。

## 使用例

```sh
soryu -p '失敗するテストを再現し、直して確認して'
soryu --mode json -p 'README の記述と実装の差を列挙して'
soryu --resume "$SESSION_ID" -p '続きを実行して'
soryu --print < question.txt
soryu code-1
```

対話は `/exit` または入力の終端で終了。通常実行では再開に使える ID を標準エラーに出す。`--mode json` は各イベントを1行の JSON で出力する。`type=session` の `data.id` がセッション ID。`type=result` と終了コードで完了を判定する。`--print` は標準入力をツールなしで処理する。空の `-p` と `--priority`、`--effort`、`--reasoning` の無効値は起動前に拒否し、`--session-id` を確保しない。`--print` でも優先度を指定でき、省略時は `normal`。`--print` の応答が途中で切れたときは、届いた分を標準出力に、理由を標準エラーに出し、終了コード 1 で終わる。

通常の対話では、処理内容・経過時間・操作回数を端末の1行に表示する。「下書き」は生成中の冒頭部分で、再試行や操作の開始時に消える。確定した回答を標準出力に、進捗と完了状態を標準エラーに出す。`--mode json`、`-p`、パイプからの入力ではこの進捗行を表示しない。

| 操作 | 動作 |
|---|---|
| ↑ / ↓ | プロジェクトの履歴ファイル（最大1000件）から前回の依頼を呼び出す。先頭が空白の行と `/exit` は履歴に残さない |
| 実行中の Ctrl+C | 同じセッションの実行中・待機中の依頼を中断し、受け付けられたら入力に戻る。実行済みの変更は残る |
| 入力中の Ctrl+C | 対話を終了する（終了コード130） |
| `/exit`、空行で Ctrl+D | 最後の依頼の終了コードで対話を終了する |

矢印キー用の入力履歴は、プロジェクトの状態領域の `input_history` に平文で保存する。最大1000件で、権限は 0600。先頭が空白の行と `/exit` は残さない。デーモンと対話を再起動しても前回の依頼が出る。別プロジェクトの依頼は出ない。トークンを変えると以前の履歴が出なくなる。送信した依頼は、先頭が空白のものも含めてセッションに保存する。`--resume` で会話を再開できる。

直前の依頼でファイルの閲覧や検索だけを行い、同じ依頼を再送すると、現在の内容を読み直すようモデルに伝える。以前のシェルコマンドを履歴から自動実行することはない。同一質問・同一 `read` で結果をそのまま答えた連続区間では、直近32回以上を残し、古い32回ずつを送信時にまとめ、記録番号と各回答を保ち、保存履歴を書き換えない。

| 終了コード | 意味 |
|---:|---|
| 0 | 正常完了。固定課題は契約を検証済み |
| 1 | 内部エラー、接続失敗、引数不正、終了未確認、途切れた応答（`--print`） |
| 2 | 部分達成または承認待ち |
| 130 / 143 | 実行中に SIGINT / SIGTERM を受信 |

再試行しても自由文の検証ができなかった場合は、最後の回答本文に「【未検証】」を前置して終了コード2で返す。

`code-1`〜`code-15` は許可された整数式と使用例を検証し、`.audit/code-N/state.json` に提案内容、試行数、検証結果を保存する。提案された Python は実行しない。旧ルーターの `--engine pi` と `--port` は固定課題でのみ受け付け、接続先には使わない。旧中継専用のモデル切替・批評・手動承認課題は対象外。[ルーター側の連携仕様](docs/evidence/pr5/ext-router-1.md) は別 PR 用。

## 認証と隔離

既定の状態領域は `~/.local/state/soryu`。環境変数 `SORYU_HOME` で変更できる。作業ツリーと分離し、所有者だけが読める権限にする。初回に `token` と `api.sock` を作成する。環境変数 `SORYU_TOKEN` と `SORYU_SOCKET` も指定可能。トークンは空白を含まない32文字以上。認証主体・許可ルートごとに履歴を分ける。トークンを変更すると以前の履歴にはアクセスできない。

ソケットはローカル専用。認証済みの利用者は指定ルート内の作業ツリーを操作できる。同じトークンを異なる信頼範囲に渡さない。履歴、推論、ツール出力は非公開の状態領域に平文で保存する。自動削除はしない。作業ツリー内の情報を許可するため、秘密を含むディレクトリ全体を公開しない。

ツールは `soryu exec-tool` を OS 隔離内で起動する。Git 管理領域は既定で読み取り専用で、ネットワークは許可しない。Linux では `/proc` をマウントしない。macOS では別セッションに移り親も失った子孫の全回収までは保証できない。承認を使う場合はデーモンの `SORYU_PRE_TOOL_USE` に作業範囲外の信頼済み実行ファイルを指定する。シェル実行の保留時は `.audit/handoff.json` に記録する。

## ローカルコマンド

`~/.soryu/config.yml` を編集すると、次の `bash` 呼び出しから反映される。親と子の両方に適用する。設定ファイルがない場合は `rm` を拒否し、Git 管理領域への書き込みを許可しない。

```yaml
deny: [rm, unlink, sudo, dd, mkfs, diskutil, shutdown, reboot]
allow_git_commit: true
```

- `deny` は拒否するコマンド名の一覧を置き換える。引数、パス、ワイルドカードは指定できない。`rm` で `/bin/rm` も拒否する。設定が不正なら実行を止める。拒否は承認フックより優先する。
- 実行前に複合コマンド内の名前も調べる。子プロセスには macOS で同名の実行ファイルの起動を禁止し、Linux で隔離環境の `PATH` 上の実行ファイルを隠す。別名のプログラムや、スクリプトからのファイル削除までは防げない。
- `allow_git_commit: true` なら、通常のリポジトリのルートで `git add -- ファイル名` と `git commit -m 'メッセージ'` を**別々に**実行できる。`&&` でつなげずに呼び出す。引数は直接 Git に渡す。コミットのためにホストから引き継ぐのは既定の名前とメールアドレスだけで、リポジトリの設定とフックは有効。読み取り専用の作業とリンクされた作業ツリーでは許可しない。

`cargo test` は導入済みの Rust ツールチェーンと Cargo レジストリのキャッシュを読み取り専用で使う。`CARGO_HOME` はレジストリだけを見せる読み取り専用の共有先である。

`HOME` と `TMPDIR` は呼び出しごとの一時領域とする。一時ログが必要なら同じ呼び出し内で確認する。認証情報は引き継がない。依存パッケージはホストで事前に取得しておく。通信や隔離環境の入れ子が必要なテストはホストで実行する。

`read` の `offset` は1始まりの行番号、`limit` は行数。ローカルでは指定範囲に対して64 MiBの出力上限を適用する。通常実行で既存ファイルを `edit`・`write` する前に、そのパスを `read` で読む。初めて読むファイルは読み取り結果を受け取ってから編集を提案する。同じ提案に含めた読み取りではその編集を許可しない。範囲指定でもファイル全体の内容と権限を記録する。書き込み直前に版が変わっていれば上書きを保留し、`Blocked` を返す。新規ファイルは既に同名のファイルがあれば置換しない。この照合は `bash` 内の書き込みには適用しない。

### 通常の対話と `soryu -p` での検証

1ターンごとに観測、状況判断、意思決定、実行を繰り返す。soryu が検査結果と対象の版をセッションに記録し、未達の条件や維持すべき成功を次の推論に渡す。初回編集時には未読の仕様書、テスト、呼び出し元の候補を最大5件示す。関連ファイルの探索には上限があり、動的な呼び出しは見落とし得る。

例えば、再送の除去に成功して別注文の保持に失敗した場合、後者の修正後に両方の検査をやり直す。別の検査の成功で未解消の動作検査を打ち消さない。履歴を圧縮しても、過去の訂正と検査の参照先を残す。

`bash` で `verify=true` を指定した検証は `set -eo pipefail` で実行する。検証成功は、検査として扱えるコマンドが終了コード0を返したことを示す。テストの網羅性やスクリプト内部の判定までは保証しない。ただし、`if` の分岐やループの中だけにある検査は、条件が満たされず実行されなくても終了コード0で終わることがあるため、それだけでは検証済みとはみなさない。確実に実行したい検査は、分岐の外で独立して実行する。

| 操作例 | 確認できる範囲 |
|---|---|
| `head`、`tail`、単純な `git status`・`git diff` | 表示のみ。新しい検証には使わない |
| `test -s file`、`cargo check` | それぞれファイルが空でないこと、コンパイル時の検査まで |
| `grep`、`rg`、`cmp`、`git diff --check` | 指定した条件や内容の確認 |
| `cargo test`、`python3 -m unittest`、`pytest`、Python の動作に対する `assert` | 実際に検査した動作。検査が起動しなかった場合や、実行件数が0と判別できた場合は判定不能 |

判定にはコマンドと実行結果を使う。任意のプログラムの意味や依頼の全条件を満たすことまでは保証しない。未判定のスクリプトしか実行していない場合は、対象を特定できるテストやアサーションで確認する。表示だけの Git 操作や、`verify` 未指定の単独の検索が作業場所を変えていなければ、直前の検証結果は保持する。

一度限りの副作用がある `bash` 呼び出しには `one_shot=true` と、操作を識別する一定の `operation_id` を指定する。soryu は許可された操作を起動直前に予約し、同じセッションとその分岐・再開先で同じ識別子または正規化したコマンドの再実行を止める。結果不明でも再送しない。識別子のない一度限りの操作は、この範囲で合計1回までとする。異なるセッションや、識別子もコマンドも異なる処理が同じ副作用を持つかは判別できない。

検証後の追跡対象に権限を含み、ビルド出力ディレクトリ等は除外する。サブディレクトリに置かれた linked worktree（`.git` が通常ファイルで `gitdir:` が `.git/worktrees/` を指すもの）は別の作業場所なので除外し、サブモジュール（`.git/modules/` を指すもの）は含める。走査の起点自体が linked worktree の場合は除外しない。後続の読み取りや `bash` で作業ツリーの変化を検出した場合は再検証を求める。

## セッション API

Unix ソケット上の HTTP。すべての要求に `Authorization: Bearer <token>` が必要。送信本文は JSON とする。

複数ルートで API を直接使う場合、セッション一覧と ID を使う操作には `x-soryu-workdir` ヘッダーを付ける。値は作業ディレクトリの絶対パスのバイト列を Base64 URL 形式で符号化し、末尾のパディングを除いたもの。新規作成では本文の `workdir` からも選べる。単一ルートでは従来どおりヘッダーを省略できる。CLI は自動で付与する。

| メソッドとパス | 内容 |
|---|---|
| `POST /v1/sessions` | `{"workdir":"/absolute/path","temperature":1.0,"top_p":0.95,"top_k":64}` で作成。`session_id` は UUID。`effort`、`priority`、`reasoning`、`require_verification`、`temperature`、`top_p`、`top_k` は任意。型不正は 422、値不正は 400 |
| `GET /v1/sessions` | 現在の認証範囲にあるセッション ID 一覧 |
| `GET /v1/sessions/{id}` | 作業場所と確定した `history_version` |
| `POST /v1/sessions/{id}/fork` | `{"history_version":2,"temperature":1.0}` で現在の確定版と上書きを指定する。不一致は409。履歴と VCM の確定分を共有し、以降は子固有の履歴になる。`temperature`、`top_p`、`top_k` は任意で、未指定は親設定を継承し、指定分のみ上書きする。値不正は 409 より前に 400、型不正は 422 |
| `POST /v1/sessions/{id}/messages` | `{"content":"依頼内容"}`。任意で `base_version` を指定する。同じセッションへの要求は直列化。SSE で結果またはエラーを送り、`[DONE]` で終了 |
| `GET /v1/sessions/{id}/input` | グローバルにプロジェクトのスキルを重ねた一覧（同名はプロジェクトが優先）と履歴ファイルのパスを返す。`disable-model-invocation` のスキルも含む |
| `POST /v1/sessions/{id}/cancel` | その時点の実行中および待機中の要求を中断 |
| `POST /v1/shutdown` | 新規接続の受け付けを止め、処理中の要求が終わったらデーモンを停止 |
| `POST /v1/chat/completions` | OpenAI 形式の単発要求。ストリーミング時の使用量は `stream_options.include_usage=true` で取得。ツール呼び出しの実行は呼び出し元が担当 |

サンプリングの既定と有効範囲は共通。未指定時は `temperature: 0`、`top_p`・`top_k` 未送信。有効範囲は `temperature>=0`、`0<top_p<=1`、`top_k` は非負整数。

`POST /v1/chat/completions` のストリームは `delta.reasoning_content` も逐次返す。セッション API と `--mode json` には流さない。

`require_verification=true` を明示すると、読み取り専用の依頼にも検証を要求する。通常実行でも検証結果を使って回答を確定する直前に対象の版を照合する。非空だけを調べたファイルを特定できる場合は、そのファイルだけを再確認する。再開時は保存した結果の参照と内容を照合し、古い形式で検証記録がなければ未検証として扱う。

`--effort` は `low`、`medium`、`high`、`xhigh`（既定）。`--reasoning` は `keep_recent_reasoning`（既定）または `lean`。同じリポジトリの許可された作業ツリーでは共通先頭を再利用できる。推論は1レーン。子・ツールを待つ間は他のターンに譲る。

`--priority` は `foreground`、`normal`、`background` から選ぶ。新しい通常の対話では `foreground` が既定で、実行中の `background` の推論に一度だけ割り込める。先行処理を待たせたくないときは `soryu --priority normal` を使う。`-p`、`--mode json`、標準入力からの一括実行と API の既定は `normal`。`--resume` では作成時の優先度を維持する。

`--temperature`、`--top-p`、`--top-k` はセッション作成と `--print` で指定項目のみ送信する。`soryu --temperature 1.0 --top-p 0.95 --top-k 64 -p '依頼'` のように指定する。サーバー起動前にパース・検証し、不正値と `--resume`・`code-N` 同時指定は終了コード 1 で拒否する。

`--mode json` とセッションのイベントでは、`tool_start` の `data.verify` が検証指定の有無、`tool_end` の `data.verified` がその時点の検証状態を表す。読み取り専用の確認でも、先に行った検証の結果が残ることがある。個々の操作の成否は `tool_end` の `data.code` を見る。子タスクの処理でエラーが発生した場合も `child_end` を通知する。

履歴は 190,000 トークン以上、または 64,000 トークン以上かつ直近8ターンの入力処理時間の割合が25%を超えたときに再構成する。その前に引き継ぎ要約（結論・変更ファイル・棄却した仮説・記録番号）を作り、作れなければ要約なしで再構成して前回のメモを残す。`--mode json` の `memory_rebuild` イベントで `reason` と `handoff` の結果を確認できる。

[旧中継の測定](docs/evidence/stage1.md#実務-14-問)で使った `xhigh`・思考上限 24,576 は [#7](https://github.com/nekowasabi/soryu-splash/pull/7) 当時の設定。Rust 版の既定は `xhigh` で、出力枠 16,384 のうち思考には最大 12,288 を使う。

## スキルと子タスク

デーモンは起動時に `~/.soryu/skills` を作り、`~/.agents/skills`、`~/.soryu/skills` の順で `SKILL.md` を読み込む。同名なら後者を優先する。グローバルスキルの追加や名前の変更は、デーモンの再起動後に反映される。

作業ツリーの `.agents/skills` は最初の依頼と `/` で始まる依頼のときに読み込む。同名のグローバルスキルより優先する。`disable-model-invocation: true` のスキルは自動掲載されない。`/<名前>` と `/skill:<名前>` で明示的に呼び出せる。

壊れた `SKILL.md`（frontmatter 欠落・YAML 不正・name 不正・非 UTF-8・読めない）と壊れた symlink は飛ばし、理由をサーバーのログに残して読み込みを続ける。同じルートに同名のスキルがあれば、パス順で先のものを使う。ルート自体が読めない場合はエラーになる。

- `/poteto-mode` は `worker.md` を先頭に置き、絶対パス付きで展開する。
- `/interrogate` は未コミット変更を含む2つの検証用作業ツリーで読み取り専用の検証を行う。
- `/arena` は隔離した作業ディレクトリで Harbor と同じ探索を行う。盲検検査と候補選別を経た成果物の場所を表示する。親の作業ツリーには自動適用しない。Git リポジトリでは作業ツリーを作成し、それ以外では一時ディレクトリに成果物を残す。先頭の `temperature=<値>`・`top_p=<値>`・`top_k=<値>` は候補のサンプリングを指定する。単独の `--` 以降はタスク本文になる。
- `task` は子に `effort` を指定できる。`run_in_background=true` で開始し、別の呼び出しで `wait=true` を指定して回収する。`wait=true` は待機専用で、回収対象がなければエラーを返す。`copy_changes` は未追跡ファイルを含む変更の複製、`read_only` は書き込みの禁止を指定する。`temperature`、`top_p`、`top_k` は親設定へ子の指定を上書きし、不正値はツール失敗として返す。開始前の失敗（`prompt` の欠落・空、`count` の超過、変更の取得失敗など）はツール失敗として返し、依頼は続く。Approval と cancel は従来どおり中断する。

子の作業ツリーは `git wt` で作り、レビューのため残す。子の検証は子の作業ツリーが対象で、親に変更があれば親でも検証する。API の通常の `fork` は作業ツリーを複製しない。

## 測定と検証

[対話画面・速度・課題実行の測定結果](docs/evidence/interactive/README.md)に、実モデルの試行と、応答を固定してローカル処理の時間を測った試行を掲載している。

[セッション信頼性の測定結果](docs/evidence/session-reliability.md)は、Cargo キャッシュ、修正・検証、失敗理由報告、ローカル走査、読み取り履歴の集約の導入前後比較を記録している。

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
scripts/start-splash-soryu.sh --context 262144 -- python3 -B bench/session_probe.py concurrent groups session poteto practical
```

直接計測には `bench/practical.py --socket PATH --model glimmer_1_5 --effort high --stream` を使う。接続先は必須で、本番ポートは拒否する。`--cache-salt` を省略すると毎問異なる値を使う。出力枠の既定は16,384。強度が `high` 以上で出力枠が16,384以上なら、思考上限は12,288となる。

出力が 16,384 トークンで切れたとき、Splash が `metrics.continuation` を返せば、同じ要求を最大2回（合計 49,152 トークン）自動で続ける。パッチの無い Splash や、反復の介入後、窓に収まらないときは、従来どおり分割の指示に落ちる。[Splash 1.9.3 continuation](patches/splash-1.9.3-continuation/README.md) のパッチを当てた Splash が前提である。既定の専用ビルド（1.9.3）には適用済みである。

Terminal-Bench は `scripts/start-splash-soryu.sh` を通して `bench/tbench41/run.sh` に新しいジョブ名と対象課題を渡す。Harbor は試行ごとに異なる認証トークンを持つ。ツールは課題コンテナに転送し、接続に失敗したときは実行を停止する。

### Terminal-Bench の実験条件を指定する

リリース版をビルドし、1回の起動につき1課題を指定する。次の例は60分枠で、改善が続く間だけ候補を追加する。

```sh
cargo build --release --locked
SORYU_EFFORT=xhigh SORYU_TEMPERATURE=1.0 SORYU_TRIAL_MINUTES=60 SORYU_EXTEND=1 \
  scripts/start-splash-soryu.sh -- sh bench/tbench41/run.sh phase4-run1 -i terminal-bench/sound-change-cascade
```

| 環境変数 | 指定できる値 | 省略時 |
|---|---|---|
| `SORYU_EFFORT` | `high`、`xhigh` | `xhigh` |
| `SORYU_TEMPERATURE` | `0`、`1`、`1.0`。指定時は両条件で `top_p=0.95`、`top_k=64` | 温度0、`top_p=1`、`top_k=0` |
| `SORYU_TRIAL_MINUTES` | `15`、`30`、`60`、`120` | soryu は30分枠。Harbor は課題の既定期限を使用 |
| `SORYU_THINKING_BUDGET` | `12288`、`24576`。回答用に4,096を加えた総出力枠を確保 | `12288` |
| `SORYU_TURN_MULTIPLIER` | `1`、`2`。主候補32、分岐24、後続のある `Wider` 12の各上限に掛ける | `1` |
| `SORYU_EXTEND` | `1` で計画消費後も、直前の変更が過去最高の実測値を更新した間だけ `Deeper` を追加。満点、停滞、比較不能、探索期限で終了 | `0`。主候補を含め最大4候補 |
| `SORYU_SINGLE_TRACK` | `1` で条件B。主候補だけを最大256ターン探索し、探索凍結前に最終ターン180秒と検査240秒を暫定で確保する。ターン倍増、改善延長、分岐実験とは併用不可 | `0` |
| `SORYU_CAPTURE_CANDIDATES` | `1` で選択後に全候補の提出ファイルを回収する。`SORYU_TRIAL_MINUTES` の指定が必要。Harbor の期限だけに60秒を加える | `0` |
| `SORYU_RETRY_UNVERIFIED` | `1` で、公開検査で未確認の要件が残ったまま完了する場合に別案を1回試す | `0` |
| `SORYU_DEEPER_SUMMARY` | `1` で `Deeper` に親の確認結果と提出状況を渡す | `0` |
| `SORYU_STAGNATION_WIDER_ONCE` | `1` で、計画消費後に実測値が停滞して時間が残っていれば `Wider` を1回追加する | `0` |

推論強度は主候補・分岐候補・計画生成・反証器に共通で適用する。温度は主候補と分岐候補に適用し、計画生成は1、反証器は0で固定する。再開時は同じ条件を指定する。実験設定を記録する前のジョブを再開するときは `SORYU_EFFORT=high` を明示する。条件を変えるときはジョブ名も変える。

思考予算とターン数の効果は別々のジョブで比べる。いずれも計画生成と反証器には適用しない。`bench/tbench41/report.py JOB --cuts` の `candidate_thinking_capped / candidate_requests` は候補生成の思考上限到達率を示す。`candidate_turn_limits / candidate_stops_recorded` は終了理由が記録された候補のうちターン上限で止まった割合を示す。分母が0なら判定できない。

時間を指定すると、モデルへの指示と Harbor のエージェント実行期限の基準がその時間になる。soryu は終了処理に20秒、その内側で成果物の復元などに180秒を残す。非常駐 Splash の GPU 占有上限は起動・準備用の5分を加えたジョブ全体の時間で、準備が長引くと試行時間が短くなる。

試行ごとの `agent/requests.jsonl` に推論設定とトークン使用量が残る。`agent/events.jsonl` の `candidate_start` と `candidate_end` は生成ごとに1組、`gate` は再検査ごとに同じ `candidate_id` で記録する。`remaining_ms` は生成開始時には候補の期限、検査時と探索終了時には試行の期限までの残り時間を示す。

[候補の保存・復元と比較の停止条件](docs/requirements/afbr-candidate-replay.md) に従って、実験版の固定と独立採点を行う。

盲検反証と巻き戻しの検証条件、実務6問の所要時間、未解決8問の公式採点は [Issue #40 の検証記録](docs/evidence/afbr/README.md) にまとめた。

### 反証器の助言を校正する

保存済みの Python 検査を、同じ課題・同じ版の複数の提出物に適用できる。校正に使った提出物と未使用の提出物は、別々の出力先で評価する。検査用イメージは `docker build -t soryu-falsifier-probe:local - < bench/tbench41/Probe.Dockerfile` で用意する。

```sh
python3 bench/tbench41/run_probe.py "$PROBE" "$NEW_ARCHIVE" "$TRIAL" \
  --data "$PUBLIC_DATA" --requirement "$REQUIREMENT" --expected "$EXPECTED"
python3 bench/tbench41/advice.py "$NEW_ARCHIVE" "$TBENCH_JOBS_DIR"
```

`TRIAL` は Harbor の試行ディレクトリで、複数指定できる。`--data` は課題で公開された入力を `/app/data` に置く場合に指定する。検査には保存済みの `artifacts/app` と `artifacts/results` を読み取り専用で渡す。公式採点・ソルバ履歴は渡さない。新規ディレクトリに検査コード、対象要件、期待値、実行コマンド、観測ログと終了値を残す。実行済みアーカイブの校正だけなら2番目のコマンドを使う。

校正結果は公式成績別の JSON。終了値42と反例の報告は反証器の**棄却主張**として数える。終了値0で比較結果を報告した場合は「検査範囲内で反例なし」、根拠不足や観察のみは「証拠不足」、例外や時間切れは「検査エラー」として扱う。公式成績は Harbor の `result.json` から読む。初期の実験形式では同一課題内の記録順をログ番号と対応付ける。

[計画](docs/requirements/monocoque-soryu-plan.md) ・ [旧中継の測定](docs/evidence/stage1.md) ・ [窓とメモリ](docs/evidence/pr1/README.md) ・ [ストリーム監視](docs/evidence/pr2/README.md) ・ [隔離とスキル](docs/evidence/pr3/README.md) ・ [VCM と反復](docs/evidence/pr4/README.md) ・ [最終評価](docs/evidence/pr5/README.md)
