#!/bin/sh
set -eu
here=$(cd "$(dirname "$0")" && pwd)
cd "$here/../../.."
if [ "$#" -gt 1 ] || { [ "$#" -eq 1 ] && [ "$1" != --pr ]; }; then
    echo "usage: check.sh [--pr]" >&2
    exit 2
fi
work=$(mktemp -d "${TMPDIR:-/tmp}/required-tests.XXXXXXXX")
echo "検査記録 $work"
finding=0

# Why: A model must never mask a failure to reach the actual publication path.
if [ "${1:-}" = --pr ]; then
    cargo build --locked --bin soryu --message-format=json >"$work/build.jsonl"
    binary=$(python3 -c '
import json, sys
print(next(e["executable"] for e in map(json.loads,sys.stdin)
           if e.get("executable") and e["target"]["name"]=="soryu"))
' <"$work/build.jsonl")
    live=0
    python3 -B "$here/replay.py" "$binary" >"$work/live.log" || live=$?
    cat "$work/live.log"
    case $live in 0) ;; 12) finding=1 ;; *) exit 2 ;; esac
fi

sh "$here/../check-case.sh" independent authority::existing_tests_are_fixed_before_the_first_edit
sh "$here/../check-case.sh" independent authority::a_skipped_original_test_cannot_disappear_from_the_verdict
sh "$here/../check-case.sh" independent authority::required_tests_keep_their_identity_even_when_a_file_is_unreadable
sh "$here/../check-case.sh" independent authority::frozen_behavior_can_fill_missing_local_proof_but_not_erase_a_failure
sh "$here/../check-case.sh" independent authority::a_requested_new_test_is_not_a_missing_original
sh "$here/../check-case.sh" independent authority::an_excluded_original_is_not_scheduled_with_a_required_test
sh "$here/../check-case.sh" cutover search::automatic_search_cannot_substitute_a_local_check_for_an_unavailable_original

command -v stla
stla --version >"$work/version"
grep '^Release 1\.49\.0 ' "$work/version" || { echo "sTLA+ 1.49.0 が必要です" >&2; exit 2; }
cp "$here/Required.tla" "$here/Required.cfg" "$here/Dropped.cfg" "$here/Required.lean" "$work/"
cd "$work"
stla sany -error-codes Required.tla >syntax.log 2>&1 || { cat syntax.log; exit 2; }
configs=Required
if [ "${1:-}" = --pr ]; then configs="Required Dropped"; fi
for cfg in $configs; do
    result=0
    stla tlc -workers 1 -noGenerateSpecTE -config "$cfg.cfg" -metadir "$cfg-states" \
        -dumpTrace json "$cfg.json" Required >"$cfg.log" 2>&1 || result=$?
    echo "$cfg.cfg"
    case "$cfg-$result" in
        Required-0) grep 'distinct states found' "$cfg.log" ;;
        Dropped-12|Required-12)
            grep -F 'Invariant NoFalseComplete is violated' "$cfg.log" || exit 2
            grep '^State ' "$cfg.log"
            if [ "$cfg" = Required ]; then finding=1; else echo "旧規則の反例を検出しました。"; fi ;;
        *) cat "$cfg.log"; exit 2 ;;
    esac
done

lean4() {
    if [ -n "${LEAN_SYSROOT:-}" ]; then "$LEAN_SYSROOT/bin/lean" "$@"
    elif lean --version 2>/dev/null | grep -Fq 'version 4.34.1,'; then lean "$@"
    else mise x http:lean@4.34.1 -- lean "$@"; fi
}
lean4 --version | grep -F 'version 4.34.1,' || exit 2
lean4 -DwarningAsError=true Required.lean >lean.log 2>&1 || { cat lean.log; exit 2; }
grep -Ex "'Required\.audit' (does not depend on any axioms|depends on axioms: \[(propext|Quot\.sound|Classical\.choice)(, (propext|Quot\.sound|Classical\.choice))*\])" lean.log || { cat lean.log; exit 2; }

if [ "${1:-}" = --pr ]; then
    cd "$here/../../.."
    python3 -B "$here/variants.py" "$binary" >"$work/variants.log" || { cat "$work/variants.log"; exit 2; }
    cat "$work/variants.log"
fi
if [ "$finding" -ne 0 ]; then echo "未解決の違反があります。$work の記録を確認してください。" >&2; fi
exit "$finding"
