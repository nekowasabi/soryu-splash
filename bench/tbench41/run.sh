#!/bin/sh
# Terminal-Bench 4.1 を pi-local-coding + 本番 muse-glimmer で直列に測る。同じ名前で再実行すると残りから続ける。
# 使い方: run.sh <job-name> [harbor run の追加引数 (例: -i terminal-bench/gsea-proteomics)]
set -eu
here=$(cd "$(dirname "$0")" && pwd)
job="${1:?usage: run.sh <job-name> [harbor args]}"
shift
jobs="${TBENCH_JOBS_DIR:-$HOME/.local/state/local-llm-hub/tbench-jobs}"
export TBENCH_JOBS_DIR="$jobs" TBENCH_DATASET=terminal-bench/terminal-bench@4.1.0
export PYTHONPATH="$here" PATH="$HOME/.local/opt/apple-container/bin:$PATH"
export LITELLM_LOCAL_MODEL_COST_MAP=True

mkdir -p "$jobs"

progress() {
  seen=
  while :; do
    now=$(python3 "$here/report.py" "$jobs/$job" --progress 2>/dev/null || true)
    if [ -n "$now" ] && [ "$now" != "$seen" ]; then
      printf '%s %s\n' "$(date '+%F %T')" "$now" >>"$jobs/$job.progress.log"
      seen=$now
    fi
    sleep 30
  done
}
progress &
watcher=$!
trap 'kill $watcher 2>/dev/null; python3 "$here/report.py" "$jobs/$job" --progress' EXIT

if [ -f "$jobs/$job/config.json" ]; then
  caffeinate -i uvx --from harbor==0.28.0 harbor jobs resume -p "$jobs/$job"
else
  set -f
  # shellcheck disable=SC2046 # one word per task name
  caffeinate -i sh "$here/../../scripts/tbench.sh" run -n 1 -y --job-name "$job" \
    -a pi_local_agent:PiLocalAgent -m local/muse-glimmer \
    $(python3 "$here/report.py" --exclude-args) "$@"
fi
