#!/usr/bin/env bash
# Checks qubes-open-account.sh with a fake qvm-run (no Qubes OS needed).
set -euo pipefail
here="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
mkdir "$tmp/bin"
cat >"$tmp/bin/qvm-run" <<'F'
#!/usr/bin/env bash
printf '%s\n' "$@" >"$FAKE_OUT"
F
chmod +x "$tmp/bin/qvm-run"
export PATH="$tmp/bin:$PATH" FAKE_OUT="$tmp/out"
export RUSTMAIL_QUBES_ACCOUNTS="$tmp/accounts.conf"
printf '# work\nAnn@Example.org = mail-ann\nbob@example.org=mail-bob\r\nbad@example.org=-evil\nodd@example.org=a b;rm\n' >"$tmp/accounts.conf"
fail() { printf 'FAILED: %s\n' "$1" >&2; exit 1; }

"$here/qubes-open-account.sh" ann@example.org || fail "a listed address opens its qube"
[[ "$(tr '\n' ' ' <"$FAKE_OUT")" == "--quiet -- mail-ann rustmail " ]] || fail "qvm-run arguments: $(cat "$FAKE_OUT")"
"$here/qubes-open-account.sh" bob@example.org || fail "a line with CRLF works"
grep -qx 'mail-bob' "$FAKE_OUT" || fail "bob's qube"
rm -f "$FAKE_OUT"
for argument in nobody@example.org bad@example.org odd@example.org 'x;reboot' '-h' ''; do
  if "$here/qubes-open-account.sh" "$argument" 2>/dev/null; then fail "'$argument' must be refused"; fi
done
[[ ! -e "$FAKE_OUT" ]] || fail "nothing was started for the refused ones"
if "$here/qubes-open-account.sh" 2>/dev/null; then fail "no argument is refused"; fi
printf 'qubes-open-account.sh: all checks passed\n'
