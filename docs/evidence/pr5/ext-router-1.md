# ext-router-1　pi-agent-router の連携差分

対象は `pi-agent-router` の `adfdb46`。この PR はルーターのファイルや稼働設定を変更しない。ルーター側の別 PR で、明示指定されたジョブだけを `soryu` に送る。

## 変更箇所

| ファイル | 変更 |
|---|---|
| `src/dispatcher/types.ts` | `KINDS` に `"soryu"`、`EXECUTORS` に `soryu: "soryu"` を追加する。既存チームの既定実行役は維持する。 |
| `src/dispatcher/agents.ts` | `BYPASS_DEFAULT.soryu = false` とし、`agentLaunch` に下記分岐を追加する。既存の `resolveAgentBin` 系の解決で `STUDIO_DISPATCHER_SORYU_BIN` を絶対パスとして検査する。 |
| `src/dispatcher/dispatcher.ts` | `submit` の種別表示に追加。自由文を許可し、`pilocalTask` の制限は `pilocal` のみに残す。作業ツリー確保後、端末起動前に接続先、承認フック、再開対象を確認する。`reconcile` は下表の終了コードで分岐する。 |
| `src/dispatcher/pane-prompt.ts` | 種別別の画面検出表に `soryu: []`。画面の文言や OSC 7501 の `idle` / `done` による成功判定は使わない。 |
| `src/dispatcher/request.ts` | `Plan.executor` に `"soryu"` を追加し、`parseRoute` でも許可する。 |
| `src/intake/form.ts`、`src/intake/requests.ts`、`src/intake/server.ts` | 実行役候補とエラー表示に `soryu` を追加する。固定課題の補完と検査は `glimmer` 専用のまま。`compile` には本文と `kind: "soryu"` を渡す。 |
| `src/judge/request.ts`、`src/judge/judge.ts` | 明示指定の解析・候補表に追加し、`NAMED_ONLY` に含めて自動選定から外す。 |
| `src/gate/claude-hook.ts` | `pre` を呼ぶ専用の実行ファイルをジョブ状態領域に置く。下記の入力と応答を保証する。 |
| `src/dispatcher/handoff.ts` | `HANDOFF_FILE` と既存の解析を再利用する。`pilocal` 固有の免除は追加しない。 |

## 起動契約

`AgentLaunch` の引数に、検証済みの `soryuHome` を追加する。初回の UUID は端末を起動する前にジョブ記録に保存する。再開時は同じ認証主体・同じ作業ツリーの `GET /v1/sessions/{id}` で一致を確認し、不在なら起動エラーにする。

```ts
case "soryu": {
  if (!o.soryuHome || (o.resume && !o.sessionId)) throw new Error("soryu session unavailable");
  const sid = o.sessionId ?? o.newSessionId();
  const prompt = o.resume
    ? RESUME_PROMPT
    : [o.instruction, HANDOFF_PROMPT].join("\n\n");
  return {
    argv: ["soryu", "--mode", "json", o.resume ? "--resume" : "--session-id", sid, "-p", prompt],
    env: { SORYU_HOME: o.soryuHome },
    sessionId: sid,
  };
}
```

プロンプトは1引数で渡す。引数やジョブ記録にトークンを含めない。`agentLaunch` の環境変数は現状 `/usr/bin/env` の引数になるため、ここで渡すのは非秘密のパスだけにする。親の環境から `SORYU_TOKEN` と `SORYU_SOCKET` を継承させず、ジョブ用 `SORYU_HOME` の `token` と `api.sock` を使う。

`soryu serve` は承認主体と許可ルートを起動時に固定する。共用デーモンを使う場合は、同一信頼範囲でのみ共有し、フックが正規化した作業パスから実行中のジョブを一意に特定できる場合に限る。対応できなければジョブごとの作業ルートと専用の状態ディレクトリを用意する。推論先は管理者が指定した Splash の Unix ソケットとする。ハブの本番ポート引数は不要。デーモンを複数に分けた場合、Rust の受付制御はプロセスごとになる。

## 承認と完了

`SORYU_PRE_TOOL_USE` はデーモン起動時に、作業ツリー外にある信頼済みの実行ファイルの絶対パスに設定する。フックは標準入力の JSON から `cwd`、`tool_name == "Bash"`、`tool_input.command` を読み、作業パス・ジョブ識別子・台帳を照合する。ジョブ未確定時は拒否する。既存の `pre` の判定を使い、許可時は終了0と次の1オブジェクトを返す。

```json
{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"allow"}}
```

`none` は既存フックが無出力で終わる場合がある。専用の入口では台帳検査済みの許可に限り明示的な `allow` を返す。`deny`、`ask`、終了2 は操作を保留し、`.audit/handoff.json` の `kind: "approval"` に記録する。フック起動失敗、無出力、不正応答、タイムアウトは内部エラー扱い。承認フックは OS 隔離を解除しない。Git 管理領域の変更、ネットワーク利用、外部公開は別途認可した実行経路が必要になる。

| 終了 | ルーターの扱い |
|---:|---|
| 0 | 正常終了かつ最終 JSON の `type=result`、`data.status=complete` を確認して完了とする。 |
| 1 | エラーを記録し、成功へ変換しない。 |
| 2 | `blocked` は `awaiting_approval`、`partial` は継続候補。承認後の再開には元の UUID を使う。 |
| 130 / 143 | 中断として記録する。回復時に同じ仕事を重複起動しない。 |

別リポジトリの受け入れ試験では、空白・改行・先頭ハイフンを含む指示、旧 `pilocal` 制約、UUID を指定した再開、異なる作業ツリーでの拒否、承認保留、フック障害、各終了コードを確認する。ルーター実装と結合試験は未実施。
