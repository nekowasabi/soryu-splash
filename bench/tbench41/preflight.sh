#!/usr/bin/env bash
[[ "$PWD" != / && "$PWD" != /tmp ]] || exit 1
if [[ ${1:-} != checker ]]; then
    printf 'CPU available=%s quota/period=%s\n' "$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo unknown)" "$(cat /sys/fs/cgroup/cpu.max 2>/dev/null || echo unknown)"
    for dir in "$PWD" /results; do
        if [[ ! -e "$dir" ]]; then state=missing
        elif [[ -d "$dir" && -w "$dir" && -x "$dir" ]]; then state=writable
        else state=restricted; fi
        printf '%s=%s ' "$dir" "$state"
    done
    printf '\nPublic file extensions: '
    find . -maxdepth 3 -name '.*' ! -name . -prune -o -type f -print |
        sed -nE 's/^.*\.([[:alnum:]]{1,10})$/\1/p' | sort | uniq -c | sort -rn | head -15 | xargs
    echo Main:
fi

for name in python python3 gcc g++ clang rustc node java Rscript; do
    path=$(type -P "$name") && printf '%s ' "$path"
done
echo
if type -P python3 >/dev/null; then
python3 -IB - <<'PY' || echo 'python3 -IB startup failed'
import importlib.util, sys
modules = 'numpy scipy pandas networkx openpyxl PIL matplotlib sklearn Bio rdkit sympy torch FreeCAD'.split()
print('Python', sys.version.split()[0], 'discoverable:', *(m for m in modules if importlib.util.find_spec(m)))
PY
fi

if [[ ${1:-} == checker && -n "${FREECAD_LIB:-}" ]]; then
    setup="import sys, os; sys.path.extend(os.environ['FREECAD_LIB'].split(':')); import FreeCAD"
    if python3 -IB -c "$setup" >/dev/null; then
        echo "FreeCAD import verified under python3 -IB: $setup"
    else
        echo "FreeCAD import failed under python3 -IB with FREECAD_LIB"
    fi
fi
