#!/bin/sh
# Builds both programs with a short time limit, and compares what they do when it runs out.
set -eu
status=0
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
for case in "183 frozen" "2 late"; do
  limit=${case% *}
  copy="$root/target/parity/limit"
  rm -rf "$copy"
  mkdir -p "$copy"
  cp -R "$root/src" "$root/Cargo.toml" "$root/Cargo.lock" "$root/blood" "$copy/"
  ln -s "$root/bench" "$copy/bench"
  sed -i.bak "s/from_secs(1780)/from_secs($limit)/" "$copy/src/harbor.rs"
  sed -i.bak "s/LIMIT: u64 = 1780/LIMIT: u64 = $limit/" "$copy/blood/harbor.blood"
  if cmp -s "$copy/src/harbor.rs" "$copy/src/harbor.rs.bak" || cmp -s "$copy/blood/harbor.blood" "$copy/blood/harbor.blood.bak"; then
    echo "the limit was not found"
    exit 1
  fi
  rm "$copy/blood/harbor.blood.bak"
  CARGO_TARGET_DIR="$root/target/parity-limit" cargo build --offline -q --manifest-path "$copy/Cargo.toml" --bin soryu
  (cd "$copy/blood" && blood build -o "$copy/candidate" >/dev/null)
  python3 "$here/harbor.py" "$root/target/parity-limit/debug/soryu" "$copy/candidate" "${case#* }" || status=1
done
exit $status
