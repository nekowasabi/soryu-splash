#!/bin/sh
set -eu
cd "$(dirname "$0")"
if command -v everystate >/dev/null 2>&1; then
    exec everystate Continuation.tla
fi
if [ -n "${TLA2TOOLS_JAR:-}" ] && [ -r "$TLA2TOOLS_JAR" ]; then
    exec java -cp "$TLA2TOOLS_JAR" tlc2.TLC -workers 1 Continuation.tla
fi
echo 'everystate または TLC の TLA2TOOLS_JAR が必要です。' >&2
exit 2
