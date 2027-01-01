#!/bin/sh
# Runs the Rust integration tests that start a worker, with the Blood binary in the worker's place.
# usage: rust_tests.sh rust|blood [test target...]
set -eu
cd "$(dirname "$0")/../.."
which=$1
shift
[ $# -gt 0 ] || set -- sandbox workspace worker agent
export CARGO_TARGET_DIR=target/parity
list=$(mktemp)
trap 'rm -f "$list"' EXIT
rm -f target/parity/debug/soryu
cargo test --locked --offline --no-run --tests --message-format=json 2>/dev/null >"$list"
if [ "$which" = blood ]; then
  rm -f target/parity/debug/soryu
  cp blood/build/soryu target/parity/debug/soryu
fi
status=0
for name in "$@"; do
  exe=$(python3 -c "
import json, sys
for line in open(sys.argv[1]):
    d = json.loads(line)
    if d.get('executable') and d['target']['name'] == sys.argv[2] and 'test' in d['target']['kind']:
        print(d['executable'])
" "$list" "$name")
  echo "== $name ($which)"
  SORYU_BOXED= ; unset SORYU_BOXED
  "$exe" --quiet || status=1
done
exit $status
