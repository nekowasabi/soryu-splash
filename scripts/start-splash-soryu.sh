#!/bin/sh
set -eu
exec uv run --no-project --python 3.13 python3 -B "$(dirname "$0")/../bench/isolated_splash.py" "$@"
