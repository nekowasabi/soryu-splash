#!/bin/sh
set -eu
cd "$(dirname "$0")/../../.."
sh .claude/skills/check-case.sh cutover print_forwards_default_and_explicit_effort_and_priority
sh .claude/skills/check-case.sh splash fragmented_sse_after_busy_includes_usage
python3 -m unittest test_concurrency_probe.ProbeTest.test_launch
