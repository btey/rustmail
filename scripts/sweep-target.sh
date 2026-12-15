#!/usr/bin/env bash
# Delete build files in target/ that have not been used for N days (default 7),
# so repeated clippy/test runs do not grow it past 200 GB.
# Usage: scripts/sweep-target.sh [days] [--dry-run]
set -euo pipefail
export PATH="$HOME/.local/share/mise/shims:$HOME/.cargo/bin:$PATH"
cd "$(dirname "$0")/.."

if ! cargo sweep --version >/dev/null 2>&1; then
  echo "cargo-sweep is missing: cargo install cargo-sweep" >&2
  exit 1
fi
if [ ! -d target ]; then
  echo "no target/ directory, nothing to sweep"
  exit 0
fi

days="${1:-7}"
shift || true
cargo sweep --time "$days" "$@"
du -sh target
