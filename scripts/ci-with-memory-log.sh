#!/usr/bin/env bash
# Run a command and print the machine's memory use every 20 seconds while it
# runs, so a build that is killed for lack of memory shows it in the CI log.
# Usage: scripts/ci-with-memory-log.sh <command> [arguments...]
set -uo pipefail
if [[ $# -eq 0 ]]; then
  printf 'Usage: %s <command> [arguments...]\n' "${0##*/}" >&2
  exit 2
fi
(
  while true; do
    awk '/^MemTotal:/ {t=$2} /^MemAvailable:/ {a=$2} /^SwapTotal:/ {st=$2} /^SwapFree:/ {sf=$2}
         END {printf "memory: %d MB available of %d MB, swap used %d MB of %d MB\n", a/1024, t/1024, (st-sf)/1024, st/1024}' /proc/meminfo 2>/dev/null
    sleep 20
  done
) &
logger=$!
"$@"
status=$?
kill "$logger" 2>/dev/null || true
exit "$status"
