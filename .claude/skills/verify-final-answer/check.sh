#!/bin/sh
set -eu
skill=$(cd "$(dirname "$0")" && pwd)
cd "$skill/../../.."
case "${1:-}" in ''|--pr) ;; *) exit 2 ;; esac
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
check="$skill/../check-case.sh"
scenario=a_final_git_inspection_preserves_but_cannot_create_a_verification
if [ "${1:-}" = --pr ]; then
    sh "$check" agent "$scenario"
fi
sh "$check" agent third_unverified_answer_is_returned_with_prefix_and_kept_in_history
statechart=${STATECHART:-"$HOME/.codex/skills/statechart/scripts/statechart"}
"$statechart" "$skill/FeatureMap.lean" FinalAnswer.feature_map --view "$skill/view.mjs" --out "${PROOF_OUT:-$scratch/proof}"
if [ "${1:-}" = --pr ]; then
    mkdir "$scratch/mutant"
    # Why: Rust includes files outside src, and the mutation must exercise unstaged edits too.
    git ls-files -z >"$scratch/paths"
    tar -cf "$scratch/tree.tar" --no-recursion --null -T "$scratch/paths"
    tar -xf "$scratch/tree.tar" -C "$scratch/mutant"
    cd "$scratch/mutant"
    python3 - <<'PY'
from pathlib import Path
path = Path("src/agent.rs")
source = path.read_text()
guard = "if current != *verified {"
if source.count(guard) != 1:
    raise SystemExit("ダイジェストの照合箇所を再確認してください")
path.write_text(source.replace(guard, "if false && current != *verified {"))
PY
    if CARGO_TARGET_DIR="$scratch/mutant/target" sh "$check" agent "$scenario" >"$scratch/mutation.log" 2>&1; then
        echo '古い検証で完了する変更を見逃しました' >&2
        exit 1
    fi
    for expected in 'checkfile, edit_after=Some(1)' 'left: Complete' 'right: Partial'; do
        grep -F "$expected" "$scratch/mutation.log" || { cat "$scratch/mutation.log"; exit 1; }
    done
    cd "$skill/../../.."
    sh "$check" agent "$scenario"
fi
