#!/usr/bin/env bash
# Give a GitHub-hosted Linux runner extra swap, so the very large Slint crate
# does not end the job when it needs more than the machine's 16 GB of memory.
# Usage: scripts/ci-add-swap.sh [size in GB, default 16]
set -euo pipefail
size="${1:-16}"
if [[ ! "$size" =~ ^[0-9]+$ || "$size" -lt 1 || "$size" -gt 64 ]]; then
  printf 'The size must be a whole number of GB between 1 and 64.\n' >&2
  exit 2
fi
sudo swapoff -a || true
sudo rm -f /mnt/swapfile /swapfile
sudo fallocate -l "${size}G" /swapfile
sudo chmod 600 /swapfile
sudo mkswap /swapfile >/dev/null
sudo swapon /swapfile
free -m
df -h / | tail -1
