#!/bin/sh
set -eu
cd "$(dirname "$0")"
case "${1:-}" in
  --pr)
    experiment=${AFBR_EXPERIMENT:-"$HOME/.local/state/soryu-splash/experiments/issue40-afbr-probe-GIXSHf"}
    jobs=${TBENCH_JOBS_DIR:-"$HOME/.local/state/local-llm-hub/tbench-jobs"}
    job="$jobs/tb41-soryu-pr5-20261226b"
    trial="$job/telecom-entity-resolution__m7SmoA8"
    digest=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["task"]["digest"].split(":")[1])' "$trial/lock.json")
    data="${HARBOR_TASK_CACHE:-$HOME/.cache/harbor/tasks/packages}/terminal-bench/telecom-entity-resolution/$digest/environment/data"
    probe="$experiment/second/telecom-entity-resolution/probe.py"
    test -d "$data" && test -f "$probe" && test -d "$trial/artifacts/app/output" || { echo '採点済み提出物・入力・反証器の保存先を確認してください' >&2; exit 2; }
    docker image inspect soryu-falsifier-probe:local >/dev/null
    evidence=$(mktemp -d "${TMPDIR:-/tmp}/advice-replay.XXXXXX")
    echo "実機再現の証拠 $evidence"
    code=0
    docker run --rm --pull=never --network=none --read-only --cap-drop=ALL --security-opt=no-new-privileges --pids-limit=96 --memory=2g --cpus=2 \
      -v "$data:/app/data:ro" -v "$trial/artifacts/app/output:/app/output:ro" -v "$probe:/check.py:ro" \
      soryu-falsifier-probe:local timeout -k 3 180 python -B /check.py >"$evidence/probe.log" 2>&1 || code=$?
    echo "$code" >"$evidence/exit-code"
    test "$code" = 42 && grep -q 'TESTED same-person split' "$evidence/probe.log" || { echo '既知の誤棄却を再現できませんでした' >&2; exit 1; }
    python3 ../../../bench/tbench41/report.py "$job" >"$evidence/report.csv"
    grep -q '^telecom-entity-resolution,solved,' "$evidence/report.csv"
    ./check.py --mutation
    ;;
  '') ./check.py ;;
  *) echo 'usage: check.sh [--pr]' >&2; exit 2 ;;
esac
charts=$(mktemp -d "${TMPDIR:-/tmp}/advice-proof.XXXXXX")
echo "証明図と監査結果 $charts"
exec "${STATECHART:-$HOME/.codex/skills/statechart/scripts/statechart}" "$PWD/Advice.lean" Falsifier.advice_is_only_advice --view "$PWD/view.mjs" --out "$charts"
