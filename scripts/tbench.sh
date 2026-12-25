#!/bin/sh
# tbench - Terminal-Bench 2.1 を harbor 経由で走らせるスクリプト
# 使い方: tbench.sh check | smoke | run [harbor args...]
#   check  前提 (uvx, harbor, apple-container の環境) を点検するだけ。何も変更しない。
#   smoke  正解例 (oracle) で1タスクだけ走らせる。LLM は使わない。
#   run    harbor run へ引数をそのまま渡す (-a/-m/--base-url/--api-key-name など)。
# 環境変数 (すべて既定値あり、上書き可):
#   TBENCH_HARBOR    harbor のバージョン指定 (既定 harbor==0.28.0)
#   TBENCH_DATASET   データセット (既定 terminal-bench/terminal-bench-2-1)
#   TBENCH_ENV       実行環境 (既定 apple-container)
#   TBENCH_JOBS_DIR  結果の出力先 (既定 ~/.local/state/local-llm-hub/tbench-jobs)
#   TBENCH_TASK      smoke が走らせるタスク (既定 terminal-bench/fix-git。harbor 0.28 は接頭辞付きの名前で照合する)
#   TBENCH_CONTAINER_ROOT  sudo なしで展開した Apple container の置き場 (既定 ~/.local/opt/apple-container)。bin があれば PATH の先頭に足す
#   TBENCH_DRY_RUN   1 なら harbor を実行せずコマンドラインを表示するだけ
# ~/.config/local-llm-hub/key は読まない。インストールはしない。
set -u

PROG="tbench"

TBENCH_HARBOR="${TBENCH_HARBOR:-harbor==0.28.0}"
TBENCH_DATASET="${TBENCH_DATASET:-terminal-bench/terminal-bench-2-1}"
TBENCH_ENV="${TBENCH_ENV:-apple-container}"
TBENCH_JOBS_DIR="${TBENCH_JOBS_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}/local-llm-hub/tbench-jobs}"
TBENCH_TASK="${TBENCH_TASK:-terminal-bench/fix-git}"
TBENCH_CONTAINER_ROOT="${TBENCH_CONTAINER_ROOT:-$HOME/.local/opt/apple-container}"
# 公式 pkg は /usr/local へ入れるため管理者権限が要る。ユーザー領域に展開した版を優先する
if [ -x "$TBENCH_CONTAINER_ROOT/bin/container" ]; then
  PATH="$TBENCH_CONTAINER_ROOT/bin:$PATH"
  export PATH
fi

err() {
  printf '%s: %s\n' "$PROG" "$*" >&2
}

usage() {
  cat <<EOF
usage: $PROG <command> [args]

commands:
  check          前提を点検する (uvx / harbor / apple-container。何も変更しない)
  smoke          oracle (正解例) で TBENCH_TASK 1タスクだけ走らせる (LLM 不要)
  run [args...]  harbor run へ引数をそのまま渡す (-a/-m/--base-url/--api-key-name など)

env:
  TBENCH_HARBOR    harbor のバージョン指定 (既定 $TBENCH_HARBOR)
  TBENCH_DATASET   データセット (既定 $TBENCH_DATASET)
  TBENCH_ENV       実行環境 (既定 $TBENCH_ENV)
  TBENCH_JOBS_DIR  結果の出力先 (既定 $TBENCH_JOBS_DIR)
  TBENCH_TASK      smoke のタスク (既定 $TBENCH_TASK)
  TBENCH_DRY_RUN   1 なら実行せずコマンドラインを表示
EOF
}

# harbor run を実行する。引数は harbor run の後にそのまま付ける。
# TBENCH_DRY_RUN=1 なら実行せずコマンドラインを表示して終わる (ディレクトリも作らない)。
harbor_run() {
  if [ "${TBENCH_DRY_RUN:-0}" = "1" ]; then
    printf 'uvx --from %s harbor run' "$TBENCH_HARBOR"
    for _arg in "$@"; do
      printf ' %s' "$_arg"
    done
    printf '\n'
    return 0
  fi
  mkdir -p "$TBENCH_JOBS_DIR" || return 1
  exec uvx --from "$TBENCH_HARBOR" harbor run "$@"
}

cmd_check() {
  _bad=0
  if command -v uvx >/dev/null 2>&1; then
    printf 'ok: uvx found\n'
    if uvx --from "$TBENCH_HARBOR" harbor --version >/dev/null 2>&1; then
      printf 'ok: harbor runnable (%s)\n' "$TBENCH_HARBOR"
    else
      printf 'NG: harbor not runnable: uvx --from %s harbor --version\n' "$TBENCH_HARBOR"
      _bad=1
    fi
  else
    printf 'NG: uvx not found\n'
    _bad=1
  fi

  if [ "$TBENCH_ENV" = "apple-container" ]; then
    if command -v container >/dev/null 2>&1; then
      printf 'ok: container command found\n'
      if container system status >/dev/null 2>&1; then
        printf 'ok: container system status ok\n'
      else
        printf 'NG: container system status failed (sudo なしの導入手順は docs/tbench-apple-container.md)\n'
        _bad=1
      fi
    else
      printf 'NG: container command not found (sudo なしの導入手順は docs/tbench-apple-container.md)\n'
      _bad=1
    fi
  fi

  if [ "$_bad" -ne 0 ]; then
    return 1
  fi
  return 0
}

cmd_smoke() {
  harbor_run -d "$TBENCH_DATASET" -e "$TBENCH_ENV" -a oracle -i "$TBENCH_TASK" -n 1 -o "$TBENCH_JOBS_DIR"
}

cmd_run() {
  harbor_run -d "$TBENCH_DATASET" -e "$TBENCH_ENV" -n 1 -o "$TBENCH_JOBS_DIR" "$@"
}

if [ $# -lt 1 ]; then
  usage >&2
  exit 2
fi

_sub="$1"
shift
case "$_sub" in
  check) cmd_check ;;
  smoke) cmd_smoke ;;
  run) cmd_run "$@" ;;
  -h|--help|help) usage ;;
  *)
    err "unknown command: $_sub"
    usage >&2
    exit 2
    ;;
esac
