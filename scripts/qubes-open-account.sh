#!/usr/bin/env bash
# Open Rustmail in the qube that belongs to one account (ROADMAP Q11).
#
# With one app qube per account (docs/qubes-per-account.md) each account has
# its own Rustmail, data folder and keys. This script, run in dom0 or in a
# launcher qube allowed to call `qvm-run`, starts the right one:
#
#   qubes-open-account.sh ann@example.org
#
# The mapping is a text file, one `address=qube` per line (blank lines and
# lines starting with # are ignored), by default
# ${XDG_CONFIG_HOME:-$HOME/.config}/rustmail/qubes-accounts.conf, or the file
# named by RUSTMAIL_QUBES_ACCOUNTS. The address and the qube name are checked
# and passed as separate arguments, never through a shell. Nothing is written.
set -euo pipefail

if [[ $# -ne 1 || "$1" == -* ]]; then
  printf 'Usage: %s <account address>\n' "${0##*/}" >&2
  exit 2
fi
address="$1"
if [[ ! "$address" =~ ^[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+$ ]]; then
  printf 'That is not an email address.\n' >&2
  exit 2
fi
config="${RUSTMAIL_QUBES_ACCOUNTS:-${XDG_CONFIG_HOME:-$HOME/.config}/rustmail/qubes-accounts.conf}"
if [[ ! -f "$config" ]]; then
  printf 'No mapping file at %s (lines like: ann@example.org=mail-ann).\n' "$config" >&2
  exit 1
fi
lower() { printf '%s' "$1" | tr 'A-Z' 'a-z'; }
wanted="$(lower "$address")"
qube=""
while IFS= read -r line || [[ -n "$line" ]]; do
  line="${line%$'\r'}"
  [[ -z "$line" || "$line" == \#* ]] && continue
  key="${line%%=*}"
  value="${line#*=}"
  key="${key//[[:space:]]/}"
  value="${value//[[:space:]]/}"
  if [[ "$(lower "$key")" == "$wanted" ]]; then
    qube="$value"
    break
  fi
done <"$config"
if [[ -z "$qube" ]]; then
  printf 'No qube is listed for %s in %s.\n' "$address" "$config" >&2
  exit 1
fi
# A qube name: letters, digits, - _ . and never a leading dash.
if [[ ! "$qube" =~ ^[A-Za-z0-9._][A-Za-z0-9._:-]{0,63}$ ]]; then
  printf 'The qube name listed for %s is not valid.\n' "$address" >&2
  exit 1
fi
exec qvm-run --quiet -- "$qube" rustmail
