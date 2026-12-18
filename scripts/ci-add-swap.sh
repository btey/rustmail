#!/usr/bin/env bash
# Give a GitHub-hosted Linux runner extra swap, so the very large Slint crate
# (about 20 GB of memory at its peak) does not end the job on a 16 GB machine.
# Usage: scripts/ci-add-swap.sh [size in GB, default 16] [file, default /swapfile]
# Inside a container job (run it with --privileged) use a file in the work
# folder that the host mounts, for example /__w/swapfile: a container's own
# overlay filesystem cannot hold swap.
set -euo pipefail
size="${1:-16}"
file="${2:-/swapfile}"
if [[ ! "$size" =~ ^[0-9]+$ || "$size" -lt 1 || "$size" -gt 64 ]]; then
  printf 'The size must be a whole number of GB between 1 and 64.\n' >&2
  exit 2
fi
if [[ "$file" != /* || "$file" == *[[:space:]]* ]]; then
  printf 'The swap file must be an absolute path without spaces.\n' >&2
  exit 2
fi
sudo=()
if [[ "$(id -u)" != 0 ]]; then
  sudo=(sudo)
fi
"${sudo[@]}" swapoff -a || true
"${sudo[@]}" rm -f /mnt/swapfile "$file"
"${sudo[@]}" fallocate -l "${size}G" "$file"
"${sudo[@]}" chmod 600 "$file"
"${sudo[@]}" mkswap "$file" >/dev/null
"${sudo[@]}" swapon "$file"
grep -E '^(MemTotal|SwapTotal):' /proc/meminfo
df -h "$(dirname "$file")" | tail -1
