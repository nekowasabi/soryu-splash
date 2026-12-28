# 対話入力の補完と履歴検索

設計案。`soryu` の対話入力で、`/` からスキル、`@` からファイル、Ctrl+R から過去の依頼を、一覧で絞り込んで選べるようにする。

## 操作

| 入力 | 動作 |
|---|---|
| 行頭の `/` | スキル名と `/exit` の一覧を開く。続けて打つと絞り込む |
| `@` | 作業ディレクトリのファイル一覧を開く。`@` の直前が ASCII の英数字なら開かない（メールアドレスを除外し、「見て@」のような日本語の直後では開くため） |
| Ctrl+R | 履歴の一覧を開く。入力欄の文字がそのまま検索語になる。もう一度押すと次の候補へ進む |
| ↑ / ↓ | 一覧が開いていれば候補を移動する。閉じていれば従来どおり履歴を呼び出す |
| Enter / Tab | 選んだ候補を入力欄に入れる。送信はしない。入力済みの語が候補と同じなら、Enter は送信する |
| Esc / Ctrl+G | 一覧を閉じる。Ctrl+R の検索中なら、検索前の入力に戻す |
| 検索中の Ctrl+C | 検索だけをやめる。それ以外の入力中は従来どおり終了コード130で終わる |

- 一覧は最大8行。端末の高さが足りなければ減らす。各行は端末の幅で切り詰める。
- 絞り込みは大文字と小文字を区別しない部分一致とする。スキルは名前の前方一致、ファイルはファイル名の一致を先に並べる。履歴は新しい順で、同じ文は1件にまとめる。
- `@` は入力の補助だけに使う。確定すると `@` を消してパスを入れる。デーモンは `@` を解釈せず、ファイルの中身も添付しない。モデルは既存の `read` で読む。
- 履歴から呼び出したままの行では一覧を開かない。`/exit` を呼び出した時点で一覧が開くと、↑でさらに遡れなくなるため。

## 比較した構造

| | A: rustyline 19 + デーモンが候補を渡す（採用） | B: reedline + CLI が候補を集める |
|---|---|---|
| 一覧の表示 | rustyline のヒント欄に複数行を描く。選択の処理は自作する | 標準のメニューを使う |
| `/名前` の決定 | デーモンだけ。一覧と実行の結果が一致する | CLI も `SKILL.md` を読む。デーモンの起動後に増えたスキルが一覧に出て、実行時には見つからない |
| 履歴ファイルの場所 | デーモンが決める。セッションと同じ認証範囲に入る | CLI がルートと保存先を別に計算する |
| 標準出力 | `/dev/tty` に描くので混ざらない | カーソル位置の問い合わせを crossterm に任せており、reedline のコメントは crossterm が標準出力に書くと述べている。`soryu > file` に混ざるおそれがある（未検証） |
| 依存 | 既存の依存を更新する | 行編集の部品を入れ替える |

rustyline 9.1.2 のままにする案は外した。候補の移動に必要な「再描画だけ」の命令（`Cmd::Repaint`）が無い。

## 境界と型

```rust
// src/daemon.rs: GET /v1/sessions/{id}/input
// 既存の Selected と Project::find で認可する。
// {"skills":[{"name":"arena","description":"..."}],"history":"/…/<scope>/input_history"}
async fn input(Selected(s): Selected, Param(id): Param<String>) -> Response;

// src/cli/input.rs（新規）: 行編集、一覧、履歴ファイルを所有する
pub(super) struct Input { /* Editor<Menu, FileHistory>, 履歴のパス */ }
impl Input {
    /// 端末で編集できない環境では None。呼び出し元は従来の read_line を使う
    pub fn open(work: &Path, source: Source) -> Result<Option<Self>>;
    pub fn read(&mut self) -> rustyline::Result<String>;
}
#[derive(Default, Deserialize)]
pub(super) struct Source { skills: Vec<Entry>, history: Option<PathBuf> }

// 以下は input.rs の内部
struct Menu(Arc<Mutex<State>>);       // Hinter が一覧を作り、Completer が確定した文を入れる
struct Key(Arc<Mutex<State>>, Action); // ConditionalEventHandler。Repaint か Complete を返す
fn token(line: &str) -> Option<(Kind, usize)>; // 開く一覧の種類と置換の開始位置
fn rank<'a>(kind: Kind, query: &str, all: &'a [Entry]) -> Vec<&'a Entry>;
```

`cli.rs` が知るのは `open` と `read` だけとする。`Progress` は端末の幅を得るためだけに `Editor` を借りているので、幅を `ioctl` で直接調べる形に変え、`Editor` への依存を外す。

## 状態の持ち主

| 状態 | 持ち主 | 更新の時点 |
|---|---|---|
| スキルの一覧と優先順 | デーモン。グローバルにプロジェクトを重ね、`disable-model-invocation` のスキルも含める | 対話の開始時に1回取得する |
| ファイルの一覧 | `Input`。`info` の `workdir` で `rg --files --hidden --glob '!.git'` を実行する。`--resume` では現在地と作業場所が異なり得るため、現在地は使わない | 各入力で最初に `@` を打ったとき |
| 履歴ファイルの場所 | デーモン。`Project.data` の `input_history` | 起動時に決まる |
| 履歴の内容 | `Input`。最大1000件 | 入力のたびに追記する |
| 選択位置、検索前の入力 | `State` | キー入力のたび |

## 処理の流れ

1. CLI がセッションを作るか再開し、`/input` を1回呼ぶ。
2. `Input::open` が履歴を読み込む。
3. 1文字打つたびに `Hinter` が入力を調べ、候補を `State` に置いて一覧を描く。
4. ↑ / ↓ は選択位置を変えて `Cmd::Repaint` を返す。
5. Enter は確定後の文を `State` に置いて `Cmd::Complete` を返す。`Completer::update` が行を置き換え、カーソルを末尾に移す。`Cmd::Replace` はカーソルを行頭に残すので使わない。
6. 送信した行を履歴に追記する。先頭が空白の行と `/exit` は残さない。

## 失敗時の動作

- `/input` が失敗したとき（更新前のデーモンでの404、不正な `SKILL.md` など）は、理由を1行で表示して対話を続ける。`/exit` と `@` は使え、履歴はその対話の中だけになる。
- 履歴ファイルを読み書きできないときも、1行で知らせて対話を続ける。
- `rg` が失敗したら、ファイルの一覧を出さない。
- `TERM=dumb`、標準エラーが端末でない場合、`/dev/tty` を開けない場合は、従来の `read_line` を使う。最後の条件が無いと、rustyline 19 は画面制御の文字を標準出力に書く。

履歴には依頼文が平文で残る。ファイルの権限は 0600 になり、置き場所は既存のセッションと同じ非公開の領域とする。トークンを変えると以前の履歴は出なくなる。

## 変更する箇所

- Cargo.toml、Cargo.lock: rustyline を 19 に上げる（`custom-bindings`、`with-file-history`）。Rust 1.95 以上が必要になる。
- src/cli/input.rs: 新規。
- src/cli.rs: エディタの生成と読み取りを `Input` に移す。`Endpoint::message` の引数と `HELP` を直す。
- src/cli/progress.rs: `Editor` への依存を外す。`hints` に `/`、`@`、Ctrl+R を加える。
- src/daemon.rs: `/v1/sessions/{id}/input` を加える。
- tests/cutover.rs: `Terminal::start` で擬似端末を制御端末にする。現在は入出力につなぐだけなので、`/dev/tty` を開けない。
- README.md: 操作表、API の表、「メモリ内だけに保持する」の記述を直す。

## 実装の順番と受け入れ条件

1. rustyline を更新し、`Progress` を切り離す。操作は変えない。日本語の削除、履歴と中断を含む既存の端末テストが通る。
2. `/input` と履歴の保存を加える。再起動後に↑で前回の依頼が出る。別プロジェクトの依頼は出ない。先頭が空白の行と `/exit` は残らない。権限は 0600。プロジェクトのスキルが同名のグローバルより優先される。
3. 一覧を加える。端末テストで次を確かめる。
   - `/`、`@`、Ctrl+R で開き、絞り込み、移動、確定、取り消しができる。
   - 確定だけでは送信されない。`/exit` は Enter 1回で終わる。
   - `a@b.com` では開かず、`見て@` では開く。
   - 最下行、100件超、全角の長い説明でも表示が崩れない。
   - `soryu > file` のファイルに画面制御の文字が入らない。
   - `TERM=dumb` では従来どおり動く。

## 試作で確かめたこと

リポジトリの外に rustyline 19.0.0 の試作を作り、擬似端末（14行×40列、macOS）で動かした。一覧の表示、絞り込み、移動、確定、取り消し、日本語の候補、履歴の再読み込み、権限 0600 を確認した。最下行から110件の一覧を開いても入力行の位置は保たれた。制御端末が無い場合は、画面制御の文字が標準出力に出た。

未検証: Linux、tmux、入力中に端末の幅を変えたときの表示、大きなリポジトリでの `rg` の待ち時間、CI の Rust のバージョン。

## 作らないもの

ファイル内容の添付、あいまい検索、ディレクトリの補完、キー割り当ての設定、`-p` で渡した依頼の履歴への保存、実行中の対話どうしの履歴の即時共有。
