# One qube per account (Qubes OS)

ROADMAP Phase 16, item Q11. This is the safest way to keep accounts apart:
each account lives in its own app qube, with its own copy of Rustmail's data,
its own network rules and its own keys. A problem in one cannot read the mail of
another. Nothing here is built into the app; it is how to set Qubes up. It has
not been tried on a real system.

## Why it needs no new code
An app qube has its own home folder, so its own Rustmail profile (mail database,
settings, credentials in that qube's keychain or file). Run the app in two qubes
and you have two separate profiles. Do not copy a profile between qubes.

## Setup
1. In a template (a Debian or Fedora template you already trust) install Rustmail
   once. Shut the template down.
2. Create one app qube per account, for example `mail-work` and `mail-private`,
   based on that template. Give each its own network qube if you want
   (`sys-firewall`, a VPN qube, `sys-whonix`), and set the firewall of each to
   the mail servers' addresses and ports only.
3. In each qube, in Settings > Preferences > Qubes OS features, turn the
   switch on and add one account. Use "Check Qubes setup" and copy the dom0
   policy lines it shows.
4. Make each qube's menu entry: in the qube's settings, Applications, add
   Rustmail. Open it from the Qubes menu under that qube's name.

## Opening links and files
Send links to a separate browsing qube (for example a disposable) instead of the
mail qube: choose "Another qube" for links, leave the name empty for a new
disposable. In dom0 the policy for `qubes.OpenURL` and `qubes.OpenInVM` should
name the qube pairs you accept, with `ask` until you are sure.

## Moving mail between accounts
Use "Send to qube…" in the message menu (whole message) or on an attachment; the
file arrives in `~/QubesIncoming/<qube>/` of the other qube. "Import mail files"
and "Import contacts" open there.

## Limits
- Each qube asks for its own sign-in and keeps its own offline copy of its mail.
- Contacts and calendars are per qube too; use the account's own server sync to
  share them, not file copies.
- A launcher that opens the right qube for a mail link (a `mailto:` handler that
  chooses the account) is not built.
