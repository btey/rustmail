# A fetcher qube that downloads mail for a qube without network (Qubes OS)

Not built as a Rustmail program (ROADMAP Q9). This page describes the split
with tools that exist today; nothing here was run in Qubes OS.

## The idea
The qube that shows mail (and holds the keys) has no network. A second qube
with network access downloads the mail and hands finished files to it.

1. In the network qube run a downloader that writes a Maildir, for example
   `mbsync` (isync) or `offlineimap`, from cron or a systemd timer.
2. Hand the new files over with `qvm-copy` (it asks in dom0 each time) or a
   fixed `qubes.Filecopy` policy line from that qube to the mail qube:
   `qubes.Filecopy * fetcher mail ask`.
3. In the mail qube the files arrive in `~/QubesIncoming/fetcher/`. Rustmail's
   **Import mail files from other qubes** (Settings > Preferences > Qubes OS
   features) files `.eml` and mbox files into the Inbox of a Local folders
   account; a message already there is skipped, so repeating it is safe.

## Why Rustmail has no fetcher program of its own
A fetcher that is as careful as the app (bounded reads, no plaintext fallback
after a failed STARTTLS, no symlink following) would be a second mail client,
and the useful part, keeping the passwords out of the mail qube, is what the
vault (docs/qubes-vault.md) already does for the mail qube. If the mail qube
has no network at all, sending also needs the fetcher side; that is not
covered here.

## Limits
- One way: mail comes in; marks you set (read, starred) do not go back.
- Every transfer is a copy that dom0 may ask about; `allow` for one fixed pair
  removes the prompts.
