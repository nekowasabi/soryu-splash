# soryu モノコック再設計と段階的実装計画（Rust 採用・敵対的レビュー反映版）

## ゴール

Mac Studio（M5 Max、128 GiB）上の Splash 1.9.1 専用ビルドと Muse Glimmer 1.5 30B を推論基盤とし、Rust 製の単一ネイティブバイナリでエージェント制御層と推論基盤を垂直統合した自律コーディングエージェント `soryu` を構築する。プリフィル速度（実測 1,142〜1,723 tok/s）とデコード速度（実測中央値 206.50 tok/s、全文編集 418.59 tok/s）を維持したまま、複数タスクの同時並行実行、`pstack`（`/poteto-mode`、`/arena`、`/interrogate`）を含む Agent Skills 互換、およびフロンティアモデルに匹敵する問題解決能力を実現する。

## 何が変わるか

従来の 4 層構成（Node.js 製 `pi` CLI、Python 製中継 `engines.py`、`llama-swap`、65K 制限の Splash）を廃止し、Splash 専用ビルド（1 レーン・32 行 DFlash2 検証）に Unix ドメインソケットで直結する **Rust 単一バイナリ `soryu`（常駐デーモン `soryu serve`、OS 隔離ツール実行ワーカー `soryu exec-tool`、および薄い CLI クライアントを統合）** に置き換える。

1. **ホスト制御層の Rust 単一バイナリ化と OS 隔離の維持**: `soryu serve` がセッション状態機械、Agent Skills ローダ、仮想コンテキストメモリ（VCM）、ストリーム監視、ターン間反復遮断、および優先度付きスケジューラを所有する。実際のファイル操作・検索・コマンド実行は同一バイナリの隔離サブプロセス（`soryu exec-tool`、macOS `sandbox-exec` / Linux `bwrap` 強制）または Harbor コンテナ実行ブリッジ経由に限定し、共有デーモンからの権限漏れを防ぐ。
2. **ネイティブ長文脈の開放と実メモリ予算に基づくホットセット管理**: Splash の `--max-context` を 65,536 から 262,144（検証後に 524,288）へ引き上げ、`--max-memory`（Metal 総メモリ予算、`auto` と明示値の比較で確定）の範囲内で「論理セッション数」と「GPU メモリ上に KV・状態が常駐するホットセッション数」を分離管理する。
3. **単一応答ストリーム監視とターン間同一行動ループ遮断の二段ガード**: すべての推論を `stream: true`（`stream_options.include_usage: true`）で行い、生成途中の反復・無音停滞を検知して切断・摂動再開する `StreamGuard` と、ワークスペース無変化のまま同一ツール呼び出しを繰り返す縮退を遮断する `ActionLoopGuard` を組み合わせる。
4. **上位呼び出し境界と外部連携契約の明確化**: `soryu serve` の HTTP/SSE セッション API（`/v1/sessions`、`/fork`）と `soryu` CLI を公開し、`pi-agent-router` 側の連携 PR（新 `kind` 追加・終了コード・再開・承認ゲート契約）と接続する。

---

## Stage-1（PR #1）全 13 試行の正確な再集計と旧前提の棄却

`~/.local/state/local-llm-hub/tbench-jobs/tb41-soryu-stage1/` の `requests.jsonl`・`pi.jsonl`・`result.json` を再集計した結果、解決すべき根本原因は次の 5 点である（すべて実測・コード確認）。

1. **最初のコンパクションより前に始まる「ターン間の同一ツール呼び出し反復」が最大の空回り要因である（実測）。**
   - `vf2-speedup-networkx`: ツール実行計 735 回のうち **708 回が完全に同一引数の `bash` 呼び出し** であり、最初のコンパクション（ツール 125 回目、計 9 回発生）より前にすでに **98 回** 同じコマンドを繰り返していた。
   - `biped-contact-dynamics`: ツール実行計 308 回のうち **285 回が完全に同一引数の `bash` 呼び出し** であり、最初のコンパクション（ツール 52 回目、開始 16 回・終了 17 回記録）より前にすでに **29 回** 同じコマンドを繰り返していた。
   - したがって、コンテキスト窓の拡大と単一応答内の文字列反復監視だけでは不十分であり、ターンを跨ぐ同一行動ループの検知・拒否・摂動介入が不可欠である。
2. **65K 窓と `pi` の LLM 要約コンパクションがプリフィル浪費と要約暴走を引き起こしている（実測）。**
   - `biped-contact-dynamics`（コンパクション 16 回）は LLM 時間 1,406.0 秒のうち 668.2 秒（47.5%）をプリフィルに費やし、最後は要約生成自体が 32,768 トークンまで反復暴走して 70,645 トークンの文脈あふれで停止した（しかも `pi` のプロセス終了コードは `0` のまま内部エラー終了していた）。`gsea-proteomics`（コンパクション 11 回）も LLM 1,371.2 秒中 567.8 秒（41.4%）がプリフィルだった。
   - モデル設定（`M/config.json` と草稿 `config.json`）は `max_position_embeddings: 1048576` であり、Splash のページ表上限 `kMaximumPageTableEntries = 32,769`（1 ページ 32 トークン）も 262,144（8,193 エントリ）と 524,288（16,385 エントリ）をコンパイル変更なしで収容できる（`ExecutionGeometry.h`、`KvExtent.h` コード確認）。
3. **非ストリーミング中継（`engines.py:394` の `"stream": False`）が単一応答の縮退遮断を妨げている（コード確認・実測）。**
   - 完了まで応答を一括待機するため、16,384 トークンを超えて伸び続けた 6 応答で計 402 秒を浪費し、上限到達後に HTTP 400 で 4 試行を終了させていた。
4. **中継の `<think>` 文字列拒否と無制限コマンド待機が自爆を起こしている（コード確認・実測）。**
   - `engines.py:457` の `"<think>" in content.lower()` が、`vllm-deepseek-streaming` で正常な `tool_calls` を含む 6 応答を 400 で拒否した（この試行も `pi_exit: 0` のまま内部失敗）。また `ks-solver-cpp`（コンパクション 0 回）は LLM 時間 321.2 秒に対し、コマンドタイムアウト不在で 1,800 秒の壁時計打ち切りになった。
5. **浅い思考強度（`medium` 固定）と未検証完了で解題を取りこぼしている（実測）。**
   - 全 13 試行が `medium` で走り、`foodstuff-beta-activity`（112.7 秒）、`roy-polymorph-cn`（82.1 秒）、`freecad-platform-drawing`（403.4 秒、コンパクション 2 回）はエラー停止なく自ら完了を宣言して採点 0 点となった。

---

## アーキテクチャ設計（Rust モノコック構造）

### 形状の比較と選定

| 観点 | Shape A: Rust 常駐 `soryu serve` + OS 隔離ワーカー + 専用 Splash ソケット直結（採用） | Shape B: Splash C++ `Engine` 内へのハーネス直接埋め込み（棄却） |
|---|---|---|
| プロセス構成 | Rust 単一バイナリ `soryu`（デーモン `soryu serve`、隔離ツール子プロセス `soryu exec-tool`、CLI クライアント）と専用 `splash`（1 レーン 32 行検証）を Unix ソケットで直結 | Splash の `server/` を廃し、C++ `src/runtime/` にツール・スキル・セッション管理を直接実装 |
| 状態の所有者 | KV・チェックポイント・実行中優先度退避は Splash が所有。セッション版管理、VCM、スキル、ループ遮断、受付スケジューラは Rust デーモンが単一所有 | 単一 C++ バイナリが全状態を所有 |
| 隔離と安全性 | ファイル操作・検索・`bash` をすべてセッション別の隔離ワーカー（`sandbox-exec` / `bwrap`）または Harbor コンテナブリッジに閉じ込め、共有デーモンは対象リポジトリを直接書き換えない | モデルプロセスと外部コマンド制御が同一プロセス空間に混在し、境界規律が悪化する |
| 保守性と速度 | Splash 上流の C++ 変更と衝突せず、206.50 tok/s の 32 行検証カーネルを維持できる | ローカル IPC（全体の 0.1〜0.4%）しか削れず、`Engine.cpp` の上流追従が破綻する |

**選定**: Shape A を採用する。使い捨ての初期計測プローブ（PR-1）と Harbor 連携の薄い Python グルーのみ Python を使い、本番のエージェント制御層・隔離ワーカー・CLI はすべて単一の Rust クレートで構築する。

### Splash の物理制約とメモリ・並列スケジューリング設計

1. **現行専用ビルドは 1 レーン固定とする（コード確認）**
   - `SPLASH_TARGET_VERIFY_ROWS = 32u` は C++ と Metal のコンパイル時定数（`ExecutionGeometry.h`）であり、`Runtime.cpp:853` は `geometry.target.lanes != 1` で例外を送出し、`serve_options.py:1126` も `--max-concurrent-requests 1` のみを受理する。
   - したがって本計画は **1 レーン（32 行検証・206.50 tok/s）の高速ターン多重化** を正本とする。複数レーン化の比較は C++/Metal 再ビルドを伴うため、本計画のクリティカルパスから外し独立した将来実験とする。
2. **正確な KV メモリ収支とホットセッション・アドミッション制御**
   - Splash に `--max-cache-memory` 引数は存在しない。制御引数は Metal 全体のメモリ予算 `--max-memory`（既定 `auto` は `recommendedMaxWorkingSetBytes` からマージンを引いた上限、`RuntimeResources.mm:850`）と `--max-cache-disk 0` である。
   - Muse Glimmer の全位置保持層（13 層、BF16）の KV 増分は `13 × 2 × 2 × 128 × 2 = 13,312 bytes/token`（13.0 KiB/token）であり、非共有トークンに対する容量は次の通りとなる。
     - 65,536 トークン: **0.8125 GiB / セッション**（8 セッションで 6.50 GiB、16 セッションで 13.0 GiB）
     - 200,000 トークン: **2.48 GiB / セッション**（8 セッションで 19.84 GiB、16 セッションで 39.67 GiB）
     - 262,144 トークン: **3.25 GiB / セッション**（8 セッションで 26.0 GiB、16 セッションで 52.0 GiB）
     - 524,288 トークン: **6.50 GiB / セッション**（8 セッションで 52.0 GiB、非共有 16〜24 常駐は不可）
   - これに各チェックポイント地点のスライディング注意状態（`78 MiB`）と草稿保存状態（`7,667,712 bytes = 7.3125 MiB`）、実行中草稿リング（`40 MiB`）、重み・作業領域（実測約 15.6 GiB）が加わる。
   - よって `soryu serve` は **「論理的に保持する同時セッション数（ディスク上の VCM で待機可能、16〜24+）」** と **「GPU キャッシュ上でスラッシングさせずに同時進行させるアクティブ・ホットセット（共有先頭を除いた実履歴トークン合計が KV 予算の 75% 以内に収まる数、64K 規模なら 12〜16、256K フル規模なら 4〜8）」** を分離し、超過分の新規バッチセッションは受付キューで待機させる。
3. **TurnScheduler と Splash 優先度・キャンセル競合の扱い**
   - Splash の HTTP/SSE 切断から `Engine::cancel()` → 実行中 Metal コマンド完了 → レーン解放までには最大 0.1 秒＋1 周期分のラグがあり、解放前に次要求が届くと `503` が返り得る（`server.py:800`、`Engine.cpp:2081`）。
   - `TurnScheduler` は原則として 1 要求ずつ Splash に送り（後続セッションはツール実行中やターン境界で即座にインターリーブ）、`Foreground` 対話要求が長い `Background` 生成中に到着した場合のみ Splash の優先度退避またはターン境界待機を選択する（PR-1・PR-2 で退避再計算コストを実測して閾値を決定）。`503` 受信時は 20〜100 ms の短いバックオフ再試行を行う。
   - Rust の `Priority` 列挙型は `Foreground > Normal > Background` の順に取り出されるよう明示的比較実装と単体テストを置く。

### ストリーミング監視・キャンセル後のキャッシュ再利用・ターン間ループ遮断

1. **ATEM ツール引数バッファリングを踏まえた `StreamGuard`（P0-5, P1-7, P1-8 対応）**
   - Splash の `StreamingToolCallProjector`（`server/output.py:528,821`）は、`string` 型以外のツール引数（配列・オブジェクト、例: 複数箇所の `edits`）をパラメータ閉鎖までバッファし、その間は空の生存通知のみを送る。
   - そのため `StreamGuard` は以下の 4 指標を独立に監視する。
     1. 配信済みテキスト（`content`、`reasoning_content`、および逐次配信される `string` 引数）における行・N-gram 反復（正常な大規模編集やテスト表を誤検出しないよう、最小発動トークン長とユニーク率閾値を併用）。
     2. 非空デルタが届かない無音停滞時間（keep-alive 空チャンクを進捗に数えず、たとえば 90 秒無音で切断）。
     3. 単一ターンの総出力上限と壁時計上限。
     4. ツール実行の確定条件: `finish_reason == "tool_calls"` と引数 JSON スキーマ検証の両方が成立するまでツールを一切実行しない（途中チャンクでの先行実行を禁止し二重実行を防ぐ）。
   - すべての要求に `stream_options: {"include_usage": true}` を付与し、`finish_reason` 後も `[DONE]` まで読み切って `usage` と `timings` を記録する。途中切断時は `usage_incomplete: true` として記録し、0 トークン扱いしない。
2. **キャンセル後のキャッシュ再利用条件と `cache_salt` 規約（P1-3, P1-4 対応）**
   - 途中キャンセル時は `saveStagedReply()` を通らないため、再利用できるのは公開済みの `headBoundary` および生成開始前の `promptReplayBoundary`（32 トークン境界切り下げ）までの状態である（`Engine.cpp:1414,2503`）。
   - 摂動再試行時は **元の `messages` 先頭を変更せず末尾にのみ短い介入指示を追加** し、`repetition_penalty=1.08` を指定する（`repetition_penalty` はペナルティ表を再構築するが先頭トークン列自体は変えない）。
   - `cache_salt` は **信頼境界（リポジトリ／ジョブグループ）単位で安定した識別値** を付与し、同一セッションの再試行と許可された `fork` 子セッションへ継承する。ベンチマークのコールド測定時のみ毎回新規の `cache_salt` を使用する。
3. **ターン間同一行動ループ遮断 `ActionLoopGuard`（Stage-1 の 285 回・708 回反復対策）**
   - セッションごとに `(tool_name, canonical_args_hash, workspace_tree_digest)` の履歴を保持する。
   - ワークスペースのファイル状態が変化していないにもかかわらず同一の読み取り・`bash` コマンドが 2 回連続（または直近 12 ターン中 3 回）呼ばれた場合、**コマンドを実行せずに即時拒否応答**（「状態無変化のまま同一呼び出し `#N` が繰り返された。`#N` の出力を確認し、異なる仮説・編集・検証へ進め」）をツール結果として返す。
   - 拒否後もさらに同一パターンを試みた場合は、次回推論に `repetition_penalty=1.08` と思考強度引き上げ（`High` → `XHigh`）および戦略変更プロンプトを自動適用する。

### ツール実行境界（OS サンドボックス隔離ワーカーと Harbor コンテナブリッジ）

1. **`ToolExecutor` トレイトによる実行先の分離（P0-6, P0-8, P1-10, P1-11 対応）**
   - `LocalSandboxExecutor`: 共有デーモン自身が対象作業ツリーを直接読み書きするのではなく、セッションごとに許可された `workdir` と凍結 `.git`（`gitdir` / `commondir` 解決済み、秘密ディレクトリ遮断）だけを公開した `sandbox-exec`（macOS）/ `bwrap --unshare-all --die-with-parent --new-session`（Linux）内で `soryu exec-tool` サブプロセスを起動してファイル操作・検索・`bash` を実行する。同一実体パスへの書き込みはリポジトリ単位のミューテーションキューで直列化する。`bash` 出力は一時ファイル経由または非ブロッキング回収とし、子孫がパイプを保持してもタイムアウト時に確実に制御を戻す。
   - `HarborBridgeExecutor`: Terminal-Bench 4.1 等のコンテナ課題向けに、セッション別認証トークン付きで Harbor の `environment.exec()` へ全ツール（`read`, `write`, `edit`, `bash`, `grep`, `glob`, `ls`）を転送する。ブリッジ障害時はフェイルクローズとし、ホスト側へのフォールバック実行を禁止する。

### Agent Skills・`pstack`・プレフィックス一致と VCM の厳密化

1. **先頭一致（`headBoundary`）の成立条件と推論履歴保持ポリシー（P1-13, P1-14 対応）**
   - Splash の `_head_tokens`（`frontend.py:173`）と Muse の `chat_template.jinja` では、システム指示・ツール定義順序だけでなく **日付文字列・`reasoning_effort`（テンプレート先頭で `8/32/256/512` に展開）・応答スキーマ** が変わると先頭トークン列が変化する。またプロジェクト固有の `.agents/skills` の絶対パスは worktree ごとに変わる。
   - そのため、先頭 `system` には **日単位で固定した日付（または日付非含有の不変ヘッダ）＋固定順ツール定義＋グローバル `~/.agents/skills` の自動広告カタログ（109 件）** のみを置き、`workdir`・プロジェクト固有スキル・ジョブ固有条件はすべて初回 `user` メッセージ先頭に配置する。同一 `Effort` の並行セッション・worktree 間で先頭トークン列が完全一致することをトークナイズ比較テストで検証する。
   - Muse テンプレートは履歴内の `reasoning_content` から `assistant to=self` を再構築するため、推論を捨てると直前返答部分（数百トークン、実測約 341 ms 対 273 ms）を再プリフィルし、返答直後の `fork` でも差が出る（推論保持なら実測 49 ms）。そこで **通常ターンはコンテキスト節約を優先する `Lean`（推論省略）と、分岐（`/fork`・`/arena`）直前や短履歴時に返答末尾キャッシュまで活かす `KeepRecentReasoning` を設定で切り替え可能** にし、PR-4 で実測比較する。
2. **`pstack` 実行契約（P1-12 対応）**
   - `/poteto-mode`: `worker.md` 先頭注入、相対パスでのプレイブック・leaf スキル参照、バックグラウンド `task`、役割別 `Effort` 指定をサポートする。
   - `/arena`: 候補ごとに独立した `git wt`（または出力ディレクトリ）を割り当てて並列起動し、脱落候補の許容と読み取り専用ジャッジ実行を行う。単一ローカルモデル（Muse Glimmer）運用時は「異ベンダ審査員が利用不能なためベンダ検査をスキップした」旨をスキル規約通り明示出力する。
   - `/interrogate`: `HEAD` からの worktree 作成だけでなく、**親作業ツリーの未コミット差分と未追跡対象ファイルを各検証用 worktree に複製** してから読み取り・検証専用モード（親ツリー編集禁止）で起動する。
3. **`VcmStore` の予算整合と非再帰規則（P1-15 対応）**
   - 1 セグメントのコンテキスト投入上限 6,000 文字の内訳を **先頭 3,200 文字 + エラー抽出 800 文字 + 末尾 1,500 文字 + 区切り・`#N` メタデータ 500 文字 = 最大 6,000 文字** と定義する（巨大な単一行やバイナリ出力もバイト境界と UTF-8 境界で安全に切り詰める）。
   - `mem_read` と `mem_grep` の返却結果は新しい `#N` セグメントとして再帰アーカイブしない。
   - セグメントは不変（append-only）とし、`fork` 時は親の確定済み `history_version` までのセグメント参照を共有し、以降の追加は子セッション固有ディレクトリに書く。
   - 毎ターン送信前に、Splash のトークン数（直前 `usage.prompt_tokens` + 新規追加分のトークン見積り）が `context_limit - max_output_tokens`（262,144 - 16,384 = 245,760）を超えないことを検査し、高水位（190,000 トークン）を超えた時点で非 LLM `WorkingMemory` 再構成を実行する。

### Rust コアデータ型とセッション整合性（P1-6 対応）

```rust
// src/types.rs
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionId(pub String);

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SegmentId(pub u32);

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct HistoryVersion(pub u64);

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort { Low, Medium, High, XHigh }

// Explicit Ord test required: Foreground must pop before Normal, Normal before Background.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Priority { Foreground, Normal, Background }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TurnEnvelope {
    pub session_id: SessionId,
    pub turn_id: u64,
    pub attempt_id: u32,
    pub base_version: HistoryVersion,
    pub event_seq: u64,
    pub cache_salt: String,
}
```

- 同一セッション内の履歴更新はセッションミューテックスで直列化し、`fork` は確定済み `HistoryVersion` のスナップショットからのみ作成する。キャンセル後に遅延到着した古い `(turn_id, attempt_id)` のイベントは破棄する。
- 親セッションが `task`（子セッション群）やツール実行を待機している間は、必ず `TurnScheduler` の推論枠を解放し、子セッションとのデッドロックを構造的に防ぐ。

### 上位呼び出し境界と `pi-agent-router` 契約（P0-7 対応）

- **CLI 終了コード契約**:
  - `0`: タスク完了（内部エラーなし、検証通過）
  - `1`: 実行エラー・モデル異常・未解決失敗（Stage-1 で発生した「内部エラーなのに終了コード 0」を禁止）
  - `2`: 部分達成（`partial`、試行回数・時間上限到達）または承認待ち（`blocked`、`.audit/handoff.json` 出力）
  - `130` / `143`: シグナル中断
- **ディスパッチャ連携**: `pi-agent-router` 側には別 PR（`ext-router-1`）で `kind: "soryu"`（自由文 `soryu -p`、`--resume <session_id>`、PreToolUse ゲートフック連携）を追加する。それまでの間も既存の `pilocal` 互換引数（`code-1..15`）は後方互換モードで受理する。対話モード以外では完了前に `idle`/`done` の OSC 7501 を送出しない。

---

## 現行 Issues（#3〜#6）の見直し結果

| Issue | 現行タイトル | 判定 | 処置と移行先 |
|---|---|---|---|
| #3 | 第二段: 中継が使用量を pi へ返し、圧縮の要約を会話の続きとして作らせる | **廃止** | `pi` CLI・Python 中継・LLM 自由文要約を撤去するためクローズ。256K 窓開放（PR-1）と Rust 製 VCM・非 LLM `WorkingMemory` 再構成（PR-4）に置き換える |
| #4 | 第二段の最初: 伸び続ける応答で試行を終わらせない手当て | **再設計して二段実装** | 単一応答の `StreamGuard`（ATEM 非文字列バッファ考慮・即時切断・摂動再開・`<think>` 誤拒否撤去、PR-2）に加え、Stage-1 で特定したターン間同一行動反復を止める `ActionLoopGuard`（PR-4）の二段で実装する |
| #5 | 思考量の既定を DeepSeek V4.1 Flash の標準 (`reasoning_effort high`) に合わせる | **拡張して採用** | 既定を `Effort::High`（スキルやループ脱出時に `Low`〜`XHigh` 可変）とし、安全弁 `thinking_token_budget: 12288` と併用する設計で PR-2 に統合する |
| #6 | 第三段 (条件付き): Splash に continuation 項目を足す | **凍結（原則不要）** | PR #1 の正常完了応答は最長 13,903 トークンであり、16,384 超の 6 件はすべて縮退暴走だった（実測）。PR-2 と PR-4 導入後に非縮退の長さ切れ損失が 5% を超えた場合のみ再検討する |

---

## PR 一覧と依存関係グラフ

ランディング順: **PR-1 → PR-2 → PR-3 → PR-4 → PR-5**（＋別リポジトリ連携 `ext-router-1`）
PR-1 と PR-2 は変更ファイルが重ならないため `main` から並列開発できる。

```
trunk (main)
 ├── PR-1: perf/splash-256k-and-memory-probe          (独立・隔離 Splash 起動・GPU 排他・256K/512K & ホットセット実測)
 └── PR-2: feat/rust-core-streaming-scheduler         (独立・Rust 基盤 + StreamGuard + TurnScheduler + usage/cancel 制御)
        │
        ▼ (PR-2 に依存)
     PR-3: feat/rust-skills-isolated-executors        (Agent Skills + OS 隔離 exec-tool ワーカー + Harbor コンテナブリッジ)
        │
        ▼ (PR-1, PR-3 に依存)
     PR-4: feat/rust-vcm-action-guard-and-agent       (VCM + ActionLoopGuard [285/708回反復対策] + Lean/Reasoning 切替 + 検証ゲート)
        │
        ▼ (PR-4 に依存・Review-gated)
     PR-5: feat/rust-session-api-cli-cutover          (Session API + /fork & dirty-copy /interrogate + CLI 切替 + 旧中継削除 + TB4.1 検収)
        │
        └──► [別リポジトリ pi-agent-router] ext-router-1: feat(dispatcher): add soryu free-text kind and resume contract
```

| PR | ブランチ名 | 依存 | Review gate | 変更対象ファイル |
|---|---|---|---|---|
| PR-1 | `perf/splash-256k-and-memory-probe` | なし（`main`） | なし | `scripts/start-splash-soryu.sh`, `bench/practical.py`, `bench/concurrency_probe.py`, `test_concurrency_probe.py` |
| PR-2 | `feat/rust-core-streaming-scheduler` | 開発は `main`（メモリ閾値は PR-1 反映） | なし | `Cargo.toml`, `Cargo.lock`, `.gitignore`, `.github/workflows/check.yml`, `src/lib.rs`, `src/types.rs`, `src/splash.rs`, `src/stream_guard.rs`, `src/scheduler.rs` |
| PR-3 | `feat/rust-skills-isolated-executors` | PR-2 | なし | `Cargo.toml`, `src/lib.rs`, `src/skills.rs`, `src/sandbox.rs`, `src/tools.rs`, `src/harbor_bridge.rs`, `src/bin/soryu_exec_tool.rs`（またはサブコマンド） |
| PR-4 | `feat/rust-vcm-action-guard-and-agent` | PR-1, PR-3 | なし | `Cargo.toml`, `src/lib.rs`, `src/vcm.rs`, `src/action_guard.rs`, `src/agent.rs` |
| PR-5 | `feat/rust-session-api-cli-cutover` | PR-4 | **あり**（外部 CLI/API 切替とレガシー削除） | `Cargo.toml`, `.github/workflows/check.yml`, `src/lib.rs`, `src/daemon.rs`, `src/contracts.rs`, `src/main.rs`, `bin/soryu`, `bench/tbench41/pi_local_agent.py`, `README.md`、および旧 Python 中継・旧テスト・`remote_tools.ts` の削除 |

---

## 各 PR の実装・検証チェックリスト

### PR-1: `perf/splash-256k-and-memory-probe`

正しい起動引数（`--max-context 262144` / `524288`、`--max-memory`、`--max-cache-disk 0`、`SPLASH_MUSE_DRAFT_MAP`、`--served-model-name glimmer_1_5`）と `gpu_guard` 排他ロックを用いて隔離 Splash（1 レーン・32 行検証）を計測し、短文・長文プリフィル速度と再プリフィルなしで常駐可能なホットセッション容量を実機確定する。

- [ ] **Depends on**: `main`（独立）
- [ ] **Files**: `scripts/start-splash-soryu.sh`, `bench/practical.py`, `bench/concurrency_probe.py`, `test_concurrency_probe.py`
- [ ] **One change**: `local-llm-hub` と同じ GPU ファイルロック排他を取得して隔離 Unix ソケット／ポートに専用 Splash を起動するスクリプトを作成し、`bench/practical.py` を隔離接続先必須・モデル名 `glimmer_1_5` 対応・`effort` / `stream` / `cache_salt` 指定可能・`prompt_ms` / `predicted_ms` / `tok/s` 出力対応に更新し、長文（64K / 200K / 256K）および 4・8・12 並行セッション交互実行のキャッシュ保持限界を測る `concurrency_probe.py` を追加する。
- [ ] **Visible result**: 本番ポート 8080/5800 に一切触れずに GPU 排他下で 65K 対 256K（および 512K）の速度・ピーク RSS・`--max-memory` 実効上限・ホットセッション上限数が出力される。
- [ ] **Verification**:
  - [ ] **Unit**: `python3 -m unittest test_concurrency_probe.py`（モデル名・引数構築・本番ポート誤接続拒否・集計ロジック）が全件パスする。
  - [ ] **Live**: GPU 排他下で隔離 Splash（256K）を起動し、`bench/practical.py --socket <path> --model glimmer_1_5 --effort high --stream` が 14/14 正解で完走し、8 セッション（各 32K〜64K 履歴）の交互要求で `kv_without_state` やキャッシュ追い出し回数が記録される。
  - [ ] **Perf**: 先に同一スクリプト・同一条件（`glimmer_1_5`、`effort=low` および `high`）で `65536` ベースラインを測定した上で、`262144` 設定における実務 14 問の単一生成中央値低下が 5% 超（206.5 tok/s 基準で 196.0 tok/s 未満）、または 8 セッション（各 32K 履歴）交互時の 2 巡目 `prompt_ms` 中央値が `500 ms` 超なら不合格とする（200K 長文の初回プリフィル秒数も実測記録する）。

### PR-2: `feat/rust-core-streaming-scheduler`

Rust クレート基盤を立ち上げ、Splash Unix ソケット SSE クライアント（`include_usage: true`・503 バックオフ付き）、ATEM バッファリング対応の `StreamGuard`、およびホットセット予算・優先度付きの `TurnScheduler` を実装する（Issues #4 の単一応答側と #5 を解決）。

- [ ] **Depends on**: `main`（PR-1 と並列開発可能、ホットセット予算既定値は PR-1 結果を反映）
- [ ] **Files**: `Cargo.toml`, `Cargo.lock`, `.gitignore`, `.github/workflows/check.yml`, `src/lib.rs`, `src/types.rs`, `src/splash.rs`, `src/stream_guard.rs`, `src/scheduler.rs`
- [ ] **One change**: `TurnEnvelope` / `HistoryVersion` / `Priority`（明示的優先順序実装）を含む `types.rs`、正規化イベント境界の `InferenceBackend` トレイトと Unix ソケット SSE 実装（`stream_options.include_usage=true`、`[DONE]` 完読、キャンセル直後の 503 バックオフ、信頼境界別 `cache_salt` 継承）を持つ `splash.rs`、本文・推論・文字列引数の反復と非空デルタ無音停滞を分離監視し大規模編集での誤検出を防ぎつつ切断・末尾介入＋`repetition_penalty=1.08` 再開を行う `stream_guard.rs`、およびホット KV 予算アドミッション付きの `TurnScheduler` を実装する。`"<think>"` 文字列拒否は入れない。
- [ ] **Visible result**: 反復暴走・無音停滞・`<think>` 含有応答のいずれでも試行が 400 で死なず、切断時は `usage_incomplete` とキャンセル確定までの時間・再開時の `cached_tokens` / `reuse_end` が正確に記録される。
- [ ] **Verification**:
  - [ ] **Unit**: `cargo test` で、(a) `Priority` ヒープ取り出し順（`Foreground -> Normal -> Background`）、(b) 552 行反復の早期切断と、正常な 500 行テスト表・複数 `edits` JSON 配列（空 keep-alive 区間あり）が誤切断されない陰性試験、(c) `finish_reason == "tool_calls"` 未達時のツール不発火、(d) キャンセル直後の 503 からのバックオフ回復、(e) `<think>` リテラル含有応答の通過を検証する。
  - [ ] **Live**: 隔離 Splash に対し、(a) Stage-1 で縮退したプロンプトでの切断→同一 `cache_salt`・末尾介入での `promptReplayBoundary` キャッシュ再利用再開、(b) `vllm-deepseek-streaming` の `<think>` プロンプト通過を実機確認する。
  - [ ] **Perf**: Rust クライアント経由の実務 14 問ストリーミングプローブ。ベースライン（PR-1 の 256K 直接計測）に対し、実効 tok/s 低下が 2% 超、または反復検出からクライアント側ソケット切断完了までが `50 ms` 超（サーバー側レーン解放・次要求開始までの実測 ms も別途記録）なら不合格とする。

### PR-3: `feat/rust-skills-isolated-executors`

Agent Skills ローダ（不変グローバル先頭構築）に加え、OS カーネル隔離されたローカルツール実行ワーカー（`soryu exec-tool`）と Harbor コンテナ実行ブリッジの 2 系統 `ToolExecutor` を実装する（PR-4 で本物の Terminal-Bench コンテナ課題を走らせる前提をここで揃える）。

- [ ] **Depends on**: PR-2
- [ ] **Files**: `Cargo.toml`, `src/lib.rs`, `src/skills.rs`, `src/sandbox.rs`, `src/tools.rs`, `src/harbor_bridge.rs`
- [ ] **One change**: グローバルスキル（自動広告 109 件、固定順）のみを不変 `system` 先頭に置きプロジェクト固有スキルと `workdir` を初回 `user` メッセージへ分離する `skills.rs`（`/<skill>`・`/skill:<name>` 展開対応）、全ローカルツール操作を `sandbox-exec` / `bwrap` 内の隔離子プロセスと実体パス単位の書き込み直列化キューで実行する `LocalSandboxExecutor`（非ブロッキング出力回収・タイムアウト強制終了・`.git` の `gitdir`/`commondir` 凍結・未コミット差分込み `git wt` 複製ヘルパ付き）、およびセッション別トークン認証付きでコンテナ内実行へ転送し障害時はフェイルクローズする `HarborBridgeExecutor` を実装する。
- [ ] **Visible result**: 共有デーモンプロセス自体は対象ツリーを直接開かず、ローカル worktree と Harbor 課題コンテナの両方で同一の 8 ツール（`read`, `write`, `edit`, `bash`, `grep`, `glob`, `ls`, `todolist`）が隔離境界内で安全に動作する。
- [ ] **Verification**:
  - [ ] **Unit**: `cargo test`（macOS 実機 `sandbox-exec` と Ubuntu CI `bwrap` の両方）で、(a) シンボリックリンク経由を含む `~/.ssh`・ハブ鍵読み取り拒否と `.git/hooks` 書き込み拒否、(b) 別プロセスグループ生成や標準出力パイプ保持を行う孫プロセス付き `bash` のタイムアウト回収、(c) Harbor ブリッジ切断時のホスト実行フォールバック拒否、(d) 同一 `Effort`・異なる 2 worktree でのテンプレート展開後先頭トークン列の完全一致を検証する。
  - [ ] **Live**: 実環境 `~/.agents/skills`（179 件）を用い、異なる 2 つの一時 worktree（プロジェクト固有スキルありを含む）から隔離 Splash へ要求を送り、`headBoundary` までの約 13,000+ トークンが 2 つ目の worktree 初手から `cached_tokens` としてヒットすることを確認する。
  - [ ] **Perf**: 2 つ目以降の worktree での初回ターン先頭プリフィル時間。同一 `Effort` 下で先頭再利用率が `98%` 未満、または先頭部分の `prompt_ms` が `250 ms` 超なら不合格とする。

### PR-4: `feat/rust-vcm-action-guard-and-agent`

予算整合済みの `VcmStore`、Stage-1 最大の空回り原因（285 回・708 回の同一コマンド反復）を止める `ActionLoopGuard`、推論履歴保持ポリシー（`Lean` / `KeepRecentReasoning`）、および完了前検証ゲートを備えたエージェント状態機械を統合し、Harbor コンテナ実課題で検証する（Issue #3 と #4 のターン間側を解決）。

- [ ] **Depends on**: PR-1, PR-3
- [ ] **Files**: `Cargo.toml`, `src/lib.rs`, `src/vcm.rs`, `src/action_guard.rs`, `src/agent.rs`
- [ ] **One change**: メタデータ込み 6,000 文字上限（3,200 + 800 + 1,500 + 500）・非再帰 `mem_read`/`mem_grep`・実トークン数と出力予約（`262,144 - 16,384 = 245,760`）照合・高水位 190K での非 LLM `WorkingMemory` 再構成を持つ `vcm.rs`、ワークスペース無変化時の同一ツール反復を即時拒否し摂動と `Effort` 引き上げへ誘導する `action_guard.rs`、セッション版直列化・推論枠解放待機・未検証完了差し戻しゲートを持つ `agent.rs` を実装する。
- [ ] **Visible result**: 同一 `bash` を繰り返そうとすると 2〜3 回目で実行前に遮断されて別アプローチへ進み、大出力がコンテキストを潰さず、未検証の早期終了宣言が差し戻される。
- [ ] **Verification**:
  - [ ] **Unit**: `cargo test` で、(a) 6,000 文字境界（巨大単一行・バイナリ混入含む）と `mem_read` 非再帰保存、(b) 出力予約込み上限超過前の `WorkingMemory` 再構成、(c) ワークスペース無変化での同一 `bash` 連続呼び出し拒否とファイル編集後のロック解除、(d) 親が子待機中に `TurnScheduler` 枠を保持しないことを検証する。
  - [ ] **Live**: `HarborBridgeExecutor` と隔離 Splash を使い、Stage-1 で失敗した 5 課題（`vf2-speedup-networkx`, `biped-contact-dynamics`, `vllm-deepseek-streaming`, `ks-solver-cpp`, `roy-polymorph-cn`）を実コンテナで走らせ、同一コマンド 10 回以上の空回り 0 件、文脈あふれ 0 件、`<think>` 拒否 0 件、コマンド無期限ハング 0 件を確認する。
  - [ ] **Perf**: 1) 50 MB アーカイブへの `mem_grep` が `5 ms` 以下。2) `Lean` と `KeepRecentReasoning` のツール往復・`fork` 時 `prompt_ms` を実測比較して既定値を確定。3) 上記長時間課題での LLM 時間に対する `prompt_ms` 比率が `15%` 以下（Stage-1 実測 41.4%〜47.5%）。

### PR-5: `feat/rust-session-api-cli-cutover`（Review-gated）

`soryu` 単一バイナリに HTTP/SSE Session API、`/pstack` 完全対応の並列 `task` / `fork`（未コミット差分複製付き）、および厳密な終了コード契約を持つ CLI を統合し、旧 Python 中継と Node `pi` 依存を削除して Terminal-Bench 4.1 全 13 課題と並列負荷で最終検収する。

- [ ] **Depends on**: PR-4（**Review-gated**: 外部 CLI/API 境界切替とレガシー削除のためマージ前にオペレータ確認。`pi-agent-router` からの自由文投入有効化は別 PR `ext-router-1` と連携）
- [ ] **Files**: `Cargo.toml`, `.github/workflows/check.yml`, `src/lib.rs`, `src/daemon.rs`, `src/contracts.rs`, `src/main.rs`, `bin/soryu`, `bench/tbench41/pi_local_agent.py`, `README.md`、および旧 Python 中継・旧テスト・`remote_tools.ts` の削除
- [ ] **One change**: 認証主体別の `workdir`/セッション権限境界を持つ HTTP/SSE API（`/v1/sessions`、確定済み `HistoryVersion` からの `/fork`、`/messages`、`/cancel`、`/v1/chat/completions`）、未コミット変更複製オプション（`/interrogate` 対応）と単一モデル時ベンダ審査スキップ明示（`/arena` 対応）を備えた並列 `task` ツール、厳密な終了コード（`0`/`1`/`2`/`130`、内部エラー時の `0` 終了禁止）と `--resume`・後方互換 `code-N` を持つ `src/main.rs`、および並列試行安全な Harbor アダプタへの切り替えを実装し、旧中継コードと CI の Node 導入を削除する。
- [ ] **Visible result**: 単一バイナリ `soryu` で対話、自由文バッチ、`/poteto-mode`・`/arena`・`/interrogate`、Harbor 並列評価、および複数ジョブ同時実行が完結する。
- [ ] **Verification**:
  - [ ] **Unit**: `cargo test --all-targets`（同時 POST 直列化、古い `attempt_id` 破棄、dirty worktree 複製 `/interrogate`、`/arena` 3 候補集約、内部エラー時の非 0 終了、`code-1` 互換）と `bench/tbench41/test_report.py` が全件パスし、CI が Node.js なしでグリーンになる。
  - [ ] **Live**:
    1. 未コミット変更がある作業ツリーで `/interrogate` と `/arena`（3 候補）を実行し、各候補 worktree への変更複製・先頭キャッシュ再利用・親ツリー不変を確認する。
    2. 4 つの独立したコーディング課題を同時に `soryu serve` へ投入し、全 4 件がデッドロック・503 失敗・文脈あふれなしで完走する。
    3. Terminal-Bench 4.1 の同じ 13 課題を完走させ、本文なし長さ切れ終了 0 件、文脈あふれ終了 0 件、`<think>` 拒否 0 件を達成し、解題数を Stage-1（1/13）および同一 13 課題のフロンティア参照記録と比較表にして報告する。
  - [ ] **Perf**: 1) `soryu --version` 起動 `10 ms` 以下。2) 単一実行の実務 14 問生成中央値 `196.0 tok/s` 以上かつ 14/14 正解。3) 4 並列課題走行時のキャッシュ再利用率中央値 `90%` 以上。4) Terminal-Bench 13 課題の長さ切れ時間損失 `1%` 以下（Stage-1 `6.1%`）。

---

## 未検証・実行時に確定する項目（Unproven items）

1. **`--max-memory auto` 下での実効 KV 容量と 200K/256K 長文初回プリフィル秒数**: ページ表収容（32,769 エントリ内）と KV 単価（3.25 GiB / 256K）はコード確認済みだが、全注意 13 層の長文 $O(n^2)$ 初回プリフィル時間とホットセッション上限数は PR-1 で実測確定する。
2. **`Foreground` 割り込み時の Splash 優先度退避コスト対ターン境界待ち**: 実行中要求を優先度退避させた場合の再計算時間と、ターン境界まで待たせる方式のどちらが対話応答性と総効率で勝るかは PR-2 で実測比較して決める。
3. **`Lean`（推論省略）対 `KeepRecentReasoning`（推論保持）の実課題トータル時間**: 1 ターン当たりの再プリフィル差（約 68 ms、分岐時は約 290 ms）と文脈節約量のトレードオフは PR-4 で実測確定する。
4. **Terminal-Bench 4.1（13 課題）の到達解題数とフロンティア参照値との差**: 5 つの構造的失敗要因を除去した上で Muse Glimmer 1.5 30B 単体＋アリーナ並列探索がどこまで解題数を伸ばせるかは PR-4・PR-5 の本測定で検証する。
