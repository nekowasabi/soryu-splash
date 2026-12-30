# soryu（Blood 版）

`../src` の Rust 版を Blood 0.0.28 で書き直したもの。挙動は Rust 版に合わせてある。

```sh
blood build -o build/soryu     # 実行ファイル
blood test                     # 単体テスト。sandbox のテストは build/soryu を使う
blood check && blood lint
```

使い方は Rust 版と同じ（`build/soryu --help`）。

## Rust 版との比較

`parity/` は、偽の Splash を相手に両方の実行ファイルを動かし、応答・モデルへの要求・ファイルを比べる。先に `cargo build --bin soryu` と `blood build -o build/soryu` を実行しておく。

| コマンド（このディレクトリで実行） | 比べるもの |
| --- | --- |
| `python3 parity/daemon.py ../target/debug/soryu build/soryu` | 常駐サーバー、エージェント、arena |
| `python3 parity/harbor.py ../target/debug/soryu build/soryu` | `soryu harbor`（偽のコンテナ） |
| `python3 parity/exec_tool.py ../target/debug/soryu build/soryu` | ツールの実行 |
| `parity/pure.sh 1 400` | 判定の関数（乱数の種と件数） |
| `python3 parity/cross.py ../target/debug/soryu build/soryu` | 片方で始めたセッションの、もう片方での再開 |
| `python3 parity/term.py ../target/debug/soryu build/soryu` | 実行中のクライアントを SIGINT・SIGTERM で止めたとき |
| `parity/limits.sh` | 制限時間を短くした両版の期限切れ |
| `parity/rust_tests.sh blood` | `../tests` のテストを Blood 版の実行ファイルで |

`programs.blood` は `parity/embed.py` が `../src/solver` の検査プログラムから作る。直接は編集しない。

ここまでの確認は macOS だけで、本物の Splash と本物の Harbor コンテナではまだ動かしていない。

## Rust 版との違い

- 入力行の Ctrl+R/S（履歴検索）、Ctrl+T、Ctrl+Q/V、Ctrl+_ と、複数行の中での ↑↓ 移動は無い。↑↓ は常に履歴を動く。
- JSON の構文エラーの文言が違う。
- 差分の圧縮後の大きさが 1 バイト前後違うことがある。arena で他の成績が並んだ候補の順位に使われる。
- `src/solver/saved.rs`（手動で動かす再生テスト）は移していない。
