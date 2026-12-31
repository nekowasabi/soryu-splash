#!/bin/sh
set -eu
model=$1
mutant=$2
invariant=$3
shift 3
case "$*" in ''|--pr) ;; *) echo 'usage: check.sh [--pr]' >&2; exit 2 ;; esac

if command -v stla >/dev/null 2>&1; then
    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT
    stla sany -error-codes "$model.tla"
    check_model() { stla tlc -workers 1 -metadir "$work/states" -noGenerateSpecTE "$@" "$model"; }
elif command -v everystate >/dev/null 2>&1; then
    check_model() { everystate "$@" "$model.tla"; }
elif [ -n "${TLA2TOOLS_JAR:-}" ] && [ -r "$TLA2TOOLS_JAR" ]; then
    check_model() { java -cp "$TLA2TOOLS_JAR" tlc2.TLC -workers 1 "$@" "$model.tla"; }
else
    echo 'stla、everystate または TLC の TLA2TOOLS_JAR が必要です。' >&2
    exit 2
fi

check_model
[ "${1:-}" = --pr ] || exit 0
code=0
result=$(check_model -config "$mutant.cfg" 2>&1) || code=$?
if [ "$code" -ne 12 ] || ! printf '%s\n' "$result" | grep -Fq "Invariant $invariant is violated."; then
    printf '%s\n' "$result" >&2
    echo "$mutant.cfg で $invariant の違反を検出できませんでした (終了コード $code)" >&2
    exit 1
fi
echo "$mutant.cfg: $invariant"
