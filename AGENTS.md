# Rustmail: guide for coding agents

Rustmail is a desktop email client (Rust + Slint UI, Blitz HTML renderer),
forked from Flectar Mail. Goal: the account/preference features of Claws Mail.
No backend services are provided or hosted. Linux first; Windows/macOS kept;
Android/iOS removed. App ID `org.rustmail.mail`.

`ROADMAP.md` is the source of truth for phases and pending work. Update it
whenever you finish or add an item, and state limits honestly.

## Layout
- `src/`, `ui/`: root crate `rustmail` (controllers, Slint UI). `ui/app.slint` is the root.
- `crates/rustmail-core`: mail engine (IMAP `imap/`, SMTP `smtp/`, JMAP, Gmail, `local/` Maildir/mbox/MH, `nntp/`, `sync/engine.rs`, `db/` + `migrations/*.sql`, `actions.rs`, `filters.rs`, `risk.rs` (local sender/link warnings; UI in `src/risk_controller.rs`), `signatures.rs`, `auto_reply.rs` + `auto_reply_gmail.rs` + `exchange/auto_replies.rs` + `jmap/vacation.rs` + `sieve/` (ManageSieve, out-of-office per backend), `mcp/` (opt-in read-only local MCP server for agents, with the `rustmail mcp` stdio bridge and an activity log; `src/mcp_controller.rs` is its settings), `tls.rs` (the one TLS crypto provider: aws-lc-rs with the post-quantum hybrid key exchange first, installed as the process default; never build a rustls client with `ring`), `vault.rs` + `vault_recovery.rs` (opt-in profile encryption, ML-KEM-768 + X25519 recovery key, key rotation; app-managed files must be read and written through `file_io` or `vault`, never `std::fs`; a new app-managed folder of private files goes into `SEALED_DIRS`, a new database into `profile_databases`, `db/restore.rs` `LIVE_NAMES` and the snapshot; UI in `src/profile_lock.rs`), `hardening.rs` (memory locking, no core dumps), `accounts/`, `activesync/` Exchange ActiveSync: `wbxml.rs`, `session.rs`, `mail.rs`, `calendar/`, `contacts_sync.rs`, `tasks.rs`; fake server in `tests/support/eas_server*.rs`).
- Tasks: engine in `crates/rustmail-core/src/tasks/` (`mod.rs` documents the sync-readiness and iCalendar mapping; `store.rs` SQL behind the `TaskStore` trait, `api.rs` the `Core::task_*` calls, which emit `CoreEvent::TasksChanged`). UI: `src/tasks_controller.rs` with `ui/views/tasks-view.slint` and the `TasksUi` global (one `command(action, a, b)` callback). A new task setting means a `Settings` field (`#[serde(default)]`), `TaskSettingsUi`, and the `set_task_defaults` path.
- `crates/blitz-*`, `parley*`, `candle-core`: vendored and patched. Never edit directly; use `scripts/blitz-patches.sh` / `patches/`.
- `lang/`: gettext catalogs (de es fr tr). `scripts/`: checks, packaging, benchmarks.

## Environment
- Toolchain via mise: `export PATH="$HOME/.local/share/mise/shims:$HOME/.cargo/bin:$PATH"`.
- `.cargo/config.toml` sets `jobs = 1`; override with `CARGO_BUILD_JOBS=8` on a big machine.
- `target/` grows without limit (it reached 200+ GB); run `scripts/sweep-target.sh [days] [--dry-run]` (needs `cargo install cargo-sweep`) now and then to drop build files unused for 7 days.
- Release build (thin LTO) takes 12-19 min; run it in the background. Dev profile is much slower at runtime.
- `slint-tr-extractor` 1.18.1 and GNU gettext are needed for translations.

## Verify before saying "done"
1. `cargo fmt --all --check`
2. `cargo clippy --workspace --all-targets -- -D warnings`
3. `bash scripts/check-ui-message-catalog.sh`
4. `bash scripts/check-translations.sh`
5. `cargo test --workspace` (about 2100 tests, 0 failures expected)
See the `verify` skill. Report failures with output; never claim untested things work.
Optional, when you touch file-format code (`metadata_strip.rs`), the local mail backends, message building, the send path or the database schema: `bash scripts/check-with-real-tools.sh` checks them against other programs (ffmpeg, Pillow, tar, Python's `mailbox`, `email` and `smtpd`, the `sqlite3` tool). It needs those tools and is not part of the gate. Unit tests written by the same author passed three file-format bugs that it found.

## Conventions and gotchas
- `UiMessage::plain/detail/arguments/three_arguments` keys must be string literals AND exist as `ui-message-*` callbacks in `ui/app.slint`.
- Any change to a `@tr(...)` string means regenerating `lang/rustmail.pot` and merging the `.po` files (see `update-translations` skill).
- Slint layout: give nested boxes explicit `x`/`y`/height; avoid `alignment: start` on a ScrollView inner box; buttons `width: max(120px, self.content-width + 28px)`; keep labels short, because the `text_fit` test checks desktop window size and font sizes (phone widths are no longer tested; the responsive layouts stay).
- Mail list rows: `MailMessage.id` is the thread id; `message_id` is the real message id.
- Mutations go through `Core::perform_action(PerformActionArgs{kind: ActionKind, thread_ids, params})`.
- Non-IMAP backends (Gmail, JMAP, Local, News) plug into `sync::engine::spawn_account`; local/news accounts are stored with protocol `imap` plus a settings marker. See the `add-backend` skill.
- New DB schema = new numbered migration; update the schema test. Every new foreign-key column needs an index starting with it (the test `every_foreign_key_column_has_an_index_except_the_known_small_tables` fails otherwise): without one, deleting the parent rows scans the child table for each row (15 s for 10,000 POP3 messages).
- Security: no plaintext fallback after a failed STARTTLS; never follow symlinks or escape account roots in local backends; bound all reads from servers/files; shell commands come only from the user's own settings.
- Credentials live in `crates/rustmail-core/src/accounts/secrets.rs` + `system.rs` (keychain slots). Touch only when the task requires it. If a permission rule denies access, stop and ask; do not work around it.
- Do not make commits unless asked. Never send data to external services.

## Running the app safely
Always use a throwaway profile so real mail data is untouched (see `run-app` skill). Do not point tests or manual runs at real accounts.
