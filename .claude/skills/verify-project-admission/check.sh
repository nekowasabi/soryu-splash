#!/bin/sh
set -eu
cd "$(dirname "$0")"
sh ../check-model.sh Admission FirstRoot RegisteredJobsAccepted "$@"
if [ "${1:-}" = --pr ]; then
    cd ../../..
    cargo build --locked --bin soryu
    cargo test --locked --test cutover projects::
    python3 .claude/skills/verify-project-admission/probe.py "${CARGO_TARGET_DIR:-target}/debug/soryu" all
fi
