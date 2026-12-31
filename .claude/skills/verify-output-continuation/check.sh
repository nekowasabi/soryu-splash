#!/bin/sh
set -eu
cd "$(dirname "$0")"
sh ../check-model.sh Continuation NoAttemptCheck ContinuationRule "$@"
if [ "${1:-}" = --pr ]; then
    cd ../../..
    cargo test --locked --test splash
fi
