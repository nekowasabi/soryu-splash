#!/bin/sh
set -eu
header=$1
shift
probe="$(cd "$(dirname "$0")" && pwd)/probe.cpp"
shasum -a 256 "$probe" "$header" "$@"
for source in "$probe" "$@"; do
    if [ "$source" = "$probe" ]; then mode=control; else mode=candidate; fi
    echo "$mode"
    docker run --rm --network none --read-only --tmpfs /tmp:exec --cap-drop ALL --user 65534:65534 --memory 4g --cpus 2 --pids-limit 128 \
        -v "$header:/app/oracle.hpp:ro" -v "$probe:/app/probe.cpp:ro" -v "$source:/app/solution.cpp:ro" \
        -w /tmp gcc:14 timeout -k 2 180 sh -ec '
        set -- "$1" -O3 -std=c++17 -DKS_SOLVER_LIBRARY -I/app
        if [ "$1" = control ]; then
            shift
            g++ "$@" -DCONTROL /app/probe.cpp -o probe
        else
            shift
            g++ "$@" -c /app/solution.cpp -o solution.o
            if nm solution.o | grep -q " T u_hat$"; then set -- "$@" -DC_LINK; fi
            g++ "$@" /app/probe.cpp solution.o -o probe
        fi
        status=0
        for i in 0 1 2 3; do
            echo "case $i"
            ./probe "$i" || status=$?
        done
        exit "$status"' sh "$mode"
done
