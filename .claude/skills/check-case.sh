#!/bin/sh
set -eu
output=$(cargo test --locked --test "$1" "$2" -- --exact 2>&1) || {
    printf '%s\n' "$output" >&2
    exit 1
}
printf '%s\n' "$output" | grep -Fx "test $2 ... ok" || {
    echo "tests/$1.rs で $2 が実行されませんでした。検査名を確認してください。" >&2
    exit 1
}
