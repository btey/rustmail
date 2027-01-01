---
name: add-backend
description: Checklist for adding a mail backend (like local Maildir/MH or NNTP) to Rustmail.
---

Use `crates/rustmail-core/src/local/` and `nntp/` as templates.

1. Module in `rustmail-core` with an actor started from `sync::engine::spawn_account` (branch on protocol/settings marker). Poll per the account's sync interval.
2. Persist via a new `db/migrations/NNN_*.sql`; update the schema test.
3. Reuse message-insert code (`local/scan.rs`), MIME parsing and threading; mutations via `Core::perform_action` / the action queue.
4. Sending: hook into the existing send dispatcher; keep a Sent copy.
5. Account test/add/edit in `lib.rs`, `src/account_controller.rs`, form in `ui/components/account-setup-form.slint` (short labels for phone width).
6. UI messages in `ui/app.slint`; run `update-translations`.
7. Tests: unit tests plus integration tests against fixtures or an in-process fake server (see `crates/rustmail-core/tests/`).
8. Safety: bounded reads/timeouts, no symlink following, no plaintext fallback, credentials only through the keychain slots.
   Encrypted profiles: store message and attachment files under `mail/` or `draft_attachments/` and read and write them through `file_io` or `vault`, so they are sealed. Anything cached elsewhere is plaintext: put it where `vault::wipe_caches` removes it.
9. Update `ROADMAP.md` including limits and what was not tested against real servers; then run `verify`.

Exchange ActiveSync (`crates/rustmail-core/src/activesync/`) is the template for a backend that is not IMAP-shaped:
- It has its own session type (`session::Session`: HTTP client, device identity, policy key) and keeps **one sync key per folder** in its own tables (`activesync_state`, `activesync_folders`, `activesync_folder_map`, `activesync_messages`), saved in the same transaction as the items they belong to, so a failed page is read again, never lost.
- Mail, calendar, contacts and (opt-in) tasks are separate modules called from `sync::cycle`; one failing part is reported after the others had their turn. Calendar runs through the shared calendar task, tasks through `tasks::remote_sync` (a `RemoteTasks` provider), so new data kinds should plug into those engines instead of getting their own loops.
- A fake server in `tests/support/eas_server*.rs` (one file per data kind, one dispatch line each) is how every step is tested.
- Settings travel in the account export (server address, no password, no device identity or policy key); an imported account provisions again with a new device id.

