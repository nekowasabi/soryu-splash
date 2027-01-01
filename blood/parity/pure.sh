#!/bin/sh
# Compares the pure modules of both implementations on fixed and random inputs.
# usage: pure.sh [SEED [CASES]]
set -eu
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
crate="$root/target/parity/oracle"
mkdir -p "$crate"
rm -rf "$crate/src"
cp -R "$root/src" "$crate/src"
cp "$root/Cargo.toml" "$root/Cargo.lock" "$crate/"
ln -sfn "$root/bench" "$crate/bench"
mods=$(sed -n 's/^\(pub\(([a-z]*)\)\{0,1\} \)\{0,1\}mod \([a-z_]*\);/#[allow(dead_code)] mod \3;/p' "$crate/src/lib.rs" | tr '\n' ' ')
cat "$here/oracle_gate.rs" >> "$crate/src/solver/gate.rs"
echo 'pub(crate) fn oracle(q: &Value) -> Value { gate::oracle(q) }' >> "$crate/src/solver.rs"
sed "s/^MODS$/$mods/" "$here/oracle.rs" > "$crate/src/main.rs"
rm "$crate/src/lib.rs"
CARGO_TARGET_DIR="$root/target/parity-oracle" cargo build --offline -q --manifest-path "$crate/Cargo.toml"
cp "$root/target/parity-oracle/debug/soryu" "$crate/oracle"
(cd "$here/.." && blood build --dev soryu.parity.main -o "$crate/pure")
exec python3 "$here/pure.py" "$crate/oracle" "$crate/pure" "$@"
