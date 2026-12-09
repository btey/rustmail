//! Exchange ActiveSync (EAS) accounts: mail, calendar and contacts for
//! servers that offer the protocol (on-premises Exchange, Zimbra, Kerio,
//! IceWarp, Z-Push, SOGo and similar). Microsoft 365 uses Graph (`exchange`).
//! See `ROADMAP.md`, Phase 13.
//!
//! - `codepages`, `wbxml`: the WBXML encoder/decoder and the tag tables.
//! - `settings`: the saved configuration and the server address rules.
//! - `client`: HTTP (`OPTIONS`, version negotiation, one command per `POST`).
//! - `autodiscover`: find the server from an e-mail address.
//! - `policy`: provisioning; what the server asks and what Rustmail refuses.
//! - `store`: the per-account state in the database (migration 031).
//! - `session`: client + saved state; connect, provision, `FolderSync`.
//! - `folders`: the mail folders of the hierarchy, shown as the account's folders.
//! - `mail`: `Sync` of each folder (headers, flags, bodies, deletions).
//! - `mail_actions`: queued changes, single-item fetches and the body fetcher.
//! - `ping`: `Ping` push (long poll) with an adaptive heartbeat.
//! - `send`: `SendMail`, `SmartReply`, `SmartForward` and drafts.
//! - `rebuild`: a message made from `Sync` fields for servers without MIME.
//! - `errors`: plain texts for statuses and failures shown in the sync status.
//! - `quirks`: what a server offers (from `OPTIONS`) and how Rustmail adapts.
//! - `tasks`: optional task sync, an opt-in provider of `tasks::remote_sync`.
//! - `sync`: the account's sync actor.
//! - `calendar`: the account's calendars (round 7).
//! - `contacts`, `contacts_sync`: contact folders as address books.
//! - `directory`: GAL `Search` and `ResolveRecipients`.
//! - `api`: the `Core` calls that check, add and edit an account.

pub mod api;
pub mod autodiscover;
pub mod calendar;
pub mod client;
pub mod codepages;
pub mod contacts;
pub(crate) mod contacts_sync;
pub mod directory;
pub mod errors;
pub mod folders;
pub(crate) mod mail;
pub(crate) mod mail_actions;
pub(crate) mod ping;
pub mod policy;
pub mod quirks;
pub mod rebuild;
pub(crate) mod send;
pub mod session;
pub mod settings;
pub mod store;
pub(crate) mod sync;
pub mod tasks;
pub mod wbxml;

pub use api::{ActiveSyncCheck, ActiveSyncProxy, AddActiveSyncAccountArgs};
pub use settings::ActiveSyncSettings;
