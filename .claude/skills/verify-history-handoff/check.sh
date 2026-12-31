#!/bin/sh
set -eu
cd "$(dirname "$0")"
sh ../check-model.sh Handoff LostNote Invariant "$@"
if [ "${1:-}" = --pr ]; then
    cd ../../..
    cargo test --locked --test agent
    cargo test --locked --lib vcm
fi
