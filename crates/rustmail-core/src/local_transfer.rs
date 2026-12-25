//! Keeping mail in a local account: copying or moving messages from any
//! account into a folder of a Local account, and backing a local account up
//! to (or restoring it from) a folder that can be carried to another computer.
//!
//! A copy takes the complete original message (every part and attachment) that
//! Rustmail already holds for the source message, stages it in a file inside
//! the app's temp folder and queues one `import_raw` action for the target
//! account. That account's own worker writes the message into the Maildir, MH
//! folder or mbox file and the normal scan imports it. A move is the same copy
//! followed by the normal Trash action on the source, queued only once every
//! message of the conversation has been filed.
//!
//! A backup is a folder holding `mail/` (a plain copy of the account's mail
//! files in their own format, readable by any mail program) and
//! `rustmail-local-backup.json` (the account's settings without credentials,
//! plus the labels and snoozes that only Rustmail knows about, keyed by
//! Message-ID). Restoring copies `mail/` to a new empty folder, adds the
//! account and hands the labels and snoozes to the first scan.

use crate::Core;
use crate::db::repo;
use crate::error::{CoreError, Result};
use crate::local;
use crate::models::{
    ActionKind, AddPasswordAccountArgs, MailProtocol, PerformActionArgs, PortableAccountConfig,
    now_ms,
};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Conversations a single copy may carry, and messages in them.
const MAX_COPY_THREADS: usize = 500;
const MAX_COPY_MESSAGES: usize = 2000;
/// How long a copy waits for the target account to file its messages.
const FILING_TIMEOUT: Duration = Duration::from_secs(90);
/// How long a copy waits for a message that is not downloaded yet.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(40);
const MAX_RAW_BYTES: usize = 128 * 1024 * 1024;

static STAGED: AtomicU64 = AtomicU64::new(0);

/// What a copy or move did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CopyReport {
    /// Messages written into the target folder.
    pub copied: usize,
    /// Messages that were already in the target folder (a copy an earlier,
    /// interrupted attempt made); not copied a second time.
    pub already_there: usize,
    /// Messages that were not copied, each with its subject and the reason.
    pub skipped: Vec<String>,
    /// Subjects of messages that were copied as a *rebuilt* message: an
    /// ActiveSync server without MIME gave only fields, so the copy has a
    /// made-up Message-ID and none of the original headers or layout. In a
    /// move the original of such a message is kept, not trashed.
    pub rebuilt: Vec<String>,
    /// Messages still queued when the wait ended (the target account is busy
    /// or offline); they are filed later and the source is kept.
    pub waiting: usize,
    /// The source conversations were moved to Trash (a move that copied
    /// everything).
    pub source_removed: bool,
    /// What `Core::undo_move` needs to put a finished move back.
    pub undo: Option<MoveUndo>,
}

/// What an undo of a move across accounts needs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MoveUndo {
    /// Each conversation that went to Trash and the folder most of its
    /// messages were in before: `(thread id, folder id)`.
    pub restore: Vec<(i64, i64)>,
    /// Message-IDs of the copies this move filed (not copies that were
    /// already there), and the folder they went to.
    pub copies: Vec<String>,
    pub target_folder_id: i64,
}

impl CopyReport {
    /// One line saying what went wrong, or `None` when everything was copied.
    pub fn problem(&self) -> Option<String> {
        if self.skipped.is_empty() && self.waiting == 0 && self.rebuilt.is_empty() {
            return None;
        }
        let mut text = format!("Copied {}", self.copied);
        if !self.rebuilt.is_empty() {
            text.push_str(&format!(
                "; {} copied as a rebuilt message because the server gave no original ({}), so its original headers and layout are not kept{}",
                self.rebuilt.len(),
                self.rebuilt[0],
                if self.source_removed || self.undo.is_some() {
                    ""
                } else {
                    "; the original stays in the mail account"
                }
            ));
        }
        if !self.skipped.is_empty() {
            text.push_str(&format!(
                "; {} could not be copied ({})",
                self.skipped.len(),
                self.skipped[0]
            ));
        }
        if self.waiting > 0 {
            text.push_str(&format!(
                "; {} are still waiting for the local account",
                self.waiting
            ));
        }
        if !self.source_removed {
            text.push_str("; the originals were kept");
        }
        Some(text)
    }
}

/// A folder that can receive copies of mail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalCopyTarget {
    pub folder_id: i64,
    pub account_id: i64,
    /// `address / folder`, for a list.
    pub label: String,
}

/// What a backup wrote.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalBackupReport {
    pub files: u64,
    pub bytes: u64,
    /// Messages whose labels were saved with the backup.
    pub labelled_messages: usize,
    /// Conversations whose snooze was saved with the backup.
    pub snoozed_threads: usize,
    /// Tasks linked to this account's mail that were saved with the backup.
    pub tasks: usize,
    /// Saved contacts (the address book) and drafts of the account saved with it.
    pub contacts: usize,
    pub drafts: usize,
    /// Events of the local calendar (the ones that belong to no account).
    pub events: usize,
}

const BACKUP_FORMAT: &str = "rustmail-local-backup";
const BACKUP_VERSION: u32 = 1;
const BACKUP_FILE: &str = "rustmail-local-backup.json";
/// The tasks linked to the account's mail (the task export format), beside the
/// sidecar; absent when there are none.
const BACKUP_TASKS_FILE: &str = "rustmail-local-tasks.json";
/// Saved contacts and the account's drafts, beside the sidecar; absent when
/// there are none. Draft attachments are files in `rustmail-local-drafts/<n>/<i>`.
const BACKUP_EXTRAS_FILE: &str = "rustmail-local-extras.json";
const BACKUP_DRAFTS_DIR: &str = "rustmail-local-drafts";
const MAX_EXTRA_CONTACTS: i64 = 20_000;
const MAX_EXTRA_DRAFTS: i64 = 500;
const MAX_EXTRA_EVENTS: i64 = 20_000;
const MAX_DRAFT_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_DRAFT_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
const BACKUP_MAIL_DIR: &str = "mail";
const MAX_BACKUP_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_BACKUP_ENTRIES: usize = 500_000;
const MAX_TREE_DEPTH: usize = 40;
const MAX_TREE_FILES: u64 = 5_000_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BackupContact {
    record: crate::models::ContactRecord,
    /// The photo, base64.
    #[serde(default)]
    photo: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BackupDraftFile {
    /// The name the attachment had.
    name: String,
    /// `<draft number>/<attachment number>` below the drafts folder.
    file: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BackupDraft {
    to: Vec<crate::models::Address>,
    cc: Vec<crate::models::Address>,
    bcc: Vec<crate::models::Address>,
    subject: String,
    body_text: String,
    #[serde(default)]
    body_html: Option<String>,
    mode: String,
    #[serde(default)]
    attachments: Vec<BackupDraftFile>,
}

/// An event made on this device that belongs to no account (it has no
/// attendees, because inviting needs a mail account).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BackupEvent {
    summary: String,
    #[serde(default)]
    location: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    join_url: Option<String>,
    starts_at: i64,
    ends_at: i64,
    #[serde(default)]
    all_day: bool,
    #[serde(default)]
    rrule: Option<String>,
    #[serde(default)]
    reminder_minutes: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BackupExtras {
    #[serde(default)]
    contacts: Vec<BackupContact>,
    #[serde(default)]
    drafts: Vec<BackupDraft>,
    /// The events of the local calendar (no account). They belong to the
    /// profile rather than to the account, so every local backup carries them.
    #[serde(default)]
    events: Vec<BackupEvent>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BackupLabel {
    name: String,
    color: String,
    /// A label of every account rather than of this one.
    global: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BackupMessage {
    /// The Message-ID header (the key Rustmail uses to find the message again).
    message_id: String,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    snooze_wake_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LocalBackupFile {
    format: String,
    version: u32,
    created_at: String,
    core_version: String,
    account: PortableAccountConfig,
    /// The account is one mbox file rather than a folder tree; its name.
    #[serde(default)]
    single_file: Option<String>,
    #[serde(default)]
    labels: Vec<BackupLabel>,
    #[serde(default)]
    messages: Vec<BackupMessage>,
}

/// One message of a conversation that is to be copied.
#[derive(Debug, Clone)]
struct SourceMessage {
    id: i64,
    account_id: i64,
    thread_id: i64,
    subject: String,
    /// The Message-ID header, used to see that a copy is already in the target.
    header_id: Option<String>,
    is_read: bool,
    is_starred: bool,
}

/// An ActiveSync message made from the server's fields (a server without
/// MIME) carries the synthetic Message-ID of `activesync::mail`; a message whose
/// MIME the server gave has its own.
fn is_rebuilt_activesync(header_id: Option<&str>) -> bool {
    header_id.is_some_and(|id| {
        id.trim()
            .trim_end_matches('>')
            .ends_with("@activesync.invalid")
    })
}

fn partial_reason(
    account_is_exchange: bool,
    text: Option<&str>,
    html: Option<&str>,
) -> Option<&'static str> {
    if account_is_exchange {
        match crate::exchange::sync::stub_kind(text, html) {
            Some("rebuilt") => return Some("only a rebuilt copy of this message is available"),
            Some(_) => return Some("only the headers of this message are downloaded"),
            None => {}
        }
    }
    let head: String = text.unwrap_or_default().chars().take(200).collect();
    if head.trim_start().starts_with("[This message is large (") {
        return Some("only the headers of this message were downloaded");
    }
    None
}

impl Core {
    /// The folders of Local accounts that can hold mail, for a "copy to" list.
    pub async fn local_copy_targets(&self) -> Result<Vec<LocalCopyTarget>> {
        self.db
            .read(|conn| {
                let mut statement = conn.prepare(
                    "SELECT f.id, f.account_id, a.email, f.imap_name
                     FROM local_folders lf
                     JOIN folders f ON f.id = lf.folder_id
                     JOIN accounts a ON a.id = f.account_id
                     ORDER BY a.email, f.imap_name",
                )?;
                let rows = statement.query_map([], |row| {
                    let email: String = row.get(2)?;
                    let name: String = row.get(3)?;
                    Ok(LocalCopyTarget {
                        folder_id: row.get(0)?,
                        account_id: row.get(1)?,
                        label: format!("{email} / {name}"),
                    })
                })?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
            })
            .await
    }

    /// Copy (or, with `remove_source`, move) whole conversations into a folder
    /// of a Local account. Every message is copied with all its parts; a
    /// message that cannot be read in full is skipped and named in the report.
    /// A move trashes the source conversations only when every message in
    /// them was filed, so nothing is ever lost.
    pub async fn copy_threads_to_folder(
        &self,
        thread_ids: Vec<i64>,
        target_folder_id: i64,
        remove_source: bool,
    ) -> Result<CopyReport> {
        if thread_ids.is_empty() {
            return Ok(CopyReport::default());
        }
        if thread_ids.len() > MAX_COPY_THREADS {
            return Err(CoreError::Other(format!(
                "choose at most {MAX_COPY_THREADS} conversations at a time"
            )));
        }
        let (target_account, is_local, has_folder) = self
            .db
            .read(move |conn| {
                let folder = repo::folders::get(conn, target_folder_id)?
                    .ok_or_else(|| CoreError::NotFound("target folder".into()))?;
                let config = repo::accounts::get_config(conn, folder.account_id)?
                    .ok_or_else(|| CoreError::NotFound("target account".into()))?;
                let has_folder: bool = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM local_folders WHERE folder_id = ?1)",
                    params![target_folder_id],
                    |row| row.get(0),
                )?;
                Ok((
                    config.id,
                    config.mail_protocol == MailProtocol::Local,
                    has_folder,
                ))
            })
            .await?;
        if !is_local {
            return Err(CoreError::Other(
                "mail can only be copied into the folders of a Local folders account".into(),
            ));
        }
        if !has_folder {
            return Err(CoreError::Other(
                "that folder cannot receive mail (it only holds other folders)".into(),
            ));
        }

        let ids = thread_ids.clone();
        let messages: Vec<SourceMessage> = self
            .db
            .read(move |conn| {
                let mut out = Vec::new();
                for thread_id in ids {
                    let mut statement = conn.prepare(
                        "SELECT id, account_id, COALESCE(subject, ''), is_read, is_starred, message_id
                         FROM messages WHERE thread_id = ?1 ORDER BY date, id",
                    )?;
                    let rows = statement.query_map(params![thread_id], |row| {
                        Ok(SourceMessage {
                            id: row.get(0)?,
                            account_id: row.get(1)?,
                            thread_id,
                            subject: row.get(2)?,
                            header_id: row.get(5)?,
                            is_read: row.get::<_, i64>(3)? != 0,
                            is_starred: row.get::<_, i64>(4)? != 0,
                        })
                    })?;
                    for row in rows {
                        out.push(row?);
                    }
                }
                Ok(out)
            })
            .await?;
        if messages.len() > MAX_COPY_MESSAGES {
            return Err(CoreError::Other(format!(
                "that is more than {MAX_COPY_MESSAGES} messages; choose fewer conversations"
            )));
        }

        let mut report = CopyReport::default();
        // Per conversation: the queued actions, and whether anything stopped it
        // from being complete.
        let mut staged: Vec<(SourceMessage, PathBuf)> = Vec::new();
        let mut incomplete: std::collections::HashSet<i64> = std::collections::HashSet::new();
        // Conversations with a message that is already in the target folder.
        let mut already_in_target: Vec<i64> = Vec::new();
        for message in messages {
            if remove_source && message.account_id == target_account {
                report.skipped.push(format!(
                    "{}: it is already in this account, use Move",
                    shorten(&message.subject)
                ));
                incomplete.insert(message.thread_id);
                continue;
            }
            // A copy an interrupted earlier attempt already filed is not made
            // again; the move still finishes below.
            if self
                .is_in_folder(target_folder_id, message.header_id.clone())
                .await
            {
                report.already_there += 1;
                if !already_in_target.contains(&message.thread_id) {
                    already_in_target.push(message.thread_id);
                }
                continue;
            }
            match self.read_original(&message).await {
                Ok(raw) => match self.stage_message(&raw).await {
                    Ok(path) => {
                        if is_rebuilt_activesync(message.header_id.as_deref()) {
                            report.rebuilt.push(shorten(&message.subject));
                            if remove_source {
                                incomplete.insert(message.thread_id);
                            }
                        }
                        staged.push((message, path));
                    }
                    Err(error) => {
                        report
                            .skipped
                            .push(format!("{}: {error}", shorten(&message.subject)));
                        incomplete.insert(message.thread_id);
                    }
                },
                Err(reason) => {
                    report
                        .skipped
                        .push(format!("{}: {reason}", shorten(&message.subject)));
                    incomplete.insert(message.thread_id);
                }
            }
        }

        // One transaction queues every staged message for the target account.
        let jobs: Vec<(SourceMessage, PathBuf)> = staged.clone();
        let action_ids: Vec<i64> = if jobs.is_empty() {
            Vec::new()
        } else {
            self.db
                .write(move |conn| {
                    let tx = conn.transaction()?;
                    let mut ids = Vec::new();
                    for (message, path) in &jobs {
                        ids.push(repo::actions::enqueue(
                            &tx,
                            target_account,
                            local::IMPORT_RAW,
                            None,
                            None,
                            &serde_json::json!({
                                "folderId": target_folder_id,
                                "path": path.to_string_lossy(),
                                "seen": message.is_read,
                                "flagged": message.is_starred,
                                "subject": shorten(&message.subject),
                            }),
                            None,
                        )?);
                    }
                    tx.commit()?;
                    Ok(ids)
                })
                .await?
        };
        if action_ids.is_empty() {
            if remove_source {
                self.trash_finished(
                    &already_in_target,
                    &incomplete,
                    &mut report,
                    target_folder_id,
                    Vec::new(),
                )
                .await?;
            }
            return Ok(report);
        }

        // The target account files them in its next cycle; ask for one now. A
        // second request waits for a cycle that began after the first rows were
        // queued.
        for _ in 0..2 {
            let _ = self.sync_now(Some(target_account)).await;
        }
        let outcome = self.wait_for_actions(&action_ids).await?;
        let mut filed: Vec<String> = Vec::new();
        for ((message, _), action_id) in staged.iter().zip(&action_ids) {
            match outcome.get(action_id) {
                Some((state, _)) if state == "done" => {
                    report.copied += 1;
                    if let Some(id) = message.header_id.clone().filter(|id| !id.trim().is_empty()) {
                        filed.push(id);
                    }
                }
                Some((state, error)) if state == "failed" || state == "cancelled" => {
                    report.skipped.push(format!(
                        "{}: {}",
                        shorten(&message.subject),
                        error
                            .clone()
                            .unwrap_or_else(|| "it could not be filed".into())
                    ));
                    incomplete.insert(message.thread_id);
                }
                _ => {
                    report.waiting += 1;
                    incomplete.insert(message.thread_id);
                }
            }
        }

        if remove_source {
            let mut finished: Vec<i64> = staged.iter().map(|(m, _)| m.thread_id).collect();
            finished.extend(already_in_target.iter().copied());
            self.trash_finished(&finished, &incomplete, &mut report, target_folder_id, filed)
                .await?;
        }
        Ok(report)
    }

    /// Move the conversations whose messages are all in the target to Trash.
    async fn trash_finished(
        &self,
        threads: &[i64],
        incomplete: &std::collections::HashSet<i64>,
        report: &mut CopyReport,
        target_folder_id: i64,
        copies: Vec<String>,
    ) -> Result<()> {
        let mut done: Vec<i64> = Vec::new();
        for thread in threads {
            if !incomplete.contains(thread) && !done.contains(thread) {
                done.push(*thread);
            }
        }
        if done.is_empty() {
            return Ok(());
        }
        // Remember where each conversation was, so an undo can put it back.
        let list = serde_json::to_string(&done)?;
        let restore: Vec<(i64, i64)> = self
            .db
            .read(move |conn| {
                let mut statement = conn.prepare(
                    "SELECT thread_id, folder_id FROM messages
                     WHERE thread_id IN (SELECT value FROM json_each(?1))
                       AND folder_id IS NOT NULL
                     GROUP BY thread_id, folder_id
                     ORDER BY thread_id, COUNT(*) DESC",
                )?;
                let rows = statement.query_map(params![list], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
                })?;
                let mut out: Vec<(i64, i64)> = Vec::new();
                for row in rows {
                    let (thread, folder) = row?;
                    if !out.iter().any(|(t, _)| *t == thread) {
                        out.push((thread, folder));
                    }
                }
                Ok(out)
            })
            .await?;
        self.perform_action(PerformActionArgs {
            kind: ActionKind::Trash,
            thread_ids: done,
            params: None,
        })
        .await?;
        report.source_removed = true;
        report.undo = Some(MoveUndo {
            restore,
            copies,
            target_folder_id,
        });
        Ok(())
    }

    /// Put a move across accounts back: the originals return to the folders
    /// they were taken from, then the copies the move filed go to the target
    /// account's Trash. Nothing is deleted. Copies are found by Message-ID in
    /// the target folder; a copy the user already moved elsewhere stays.
    pub async fn undo_move(&self, undo: MoveUndo) -> Result<()> {
        let mut by_folder: Vec<(i64, Vec<i64>)> = Vec::new();
        for (thread, folder) in &undo.restore {
            match by_folder.iter_mut().find(|(f, _)| f == folder) {
                Some((_, threads)) => threads.push(*thread),
                None => by_folder.push((*folder, vec![*thread])),
            }
        }
        let mut problems: Vec<String> = Vec::new();
        for (folder, threads) in by_folder {
            let result = self
                .perform_action(PerformActionArgs {
                    kind: ActionKind::Move,
                    thread_ids: threads,
                    params: Some(crate::models::ActionParams {
                        wake_at: None,
                        target_folder_id: Some(folder),
                        label_id: None,
                    }),
                })
                .await;
            if let Err(error) = result {
                problems.push(error.to_string());
            }
        }
        if !problems.is_empty() {
            // The originals are not all back: leave the copies alone.
            return Err(CoreError::Other(format!(
                "the originals could not all be put back ({}); the copies were kept",
                problems[0]
            )));
        }
        if undo.copies.is_empty() {
            return Ok(());
        }
        let folder_id = undo.target_folder_id;
        let list = serde_json::to_string(&undo.copies)?;
        let threads: Vec<i64> = self
            .db
            .read(move |conn| {
                let mut statement = conn.prepare(
                    "SELECT DISTINCT thread_id FROM messages
                     WHERE folder_id = ?1
                       AND message_id IN (SELECT value FROM json_each(?2))",
                )?;
                let rows =
                    statement.query_map(params![folder_id, list], |row| row.get::<_, i64>(0))?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
            })
            .await?;
        if !threads.is_empty() {
            self.perform_action(PerformActionArgs {
                kind: ActionKind::Trash,
                thread_ids: threads,
                params: None,
            })
            .await?;
        }
        Ok(())
    }

    /// Whether a message with this Message-ID is already in the folder.
    /// Whether the folder holds a message without a Message-ID with this
    /// date (milliseconds), first sender and subject: how a repeat import
    /// recognises mail that has no id.
    pub(crate) async fn is_in_folder_by_fields(
        &self,
        folder_id: i64,
        date_ms: i64,
        sender: &str,
        subject: &str,
    ) -> bool {
        let (sender, subject) = (sender.to_owned(), subject.to_owned());
        self.db
            .read(move |conn| {
                Ok(conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM messages
                     WHERE folder_id = ?1 AND date = ?2 AND from_addr = ?3 COLLATE NOCASE
                       AND subject = ?4 AND (message_id IS NULL OR message_id = ''))",
                    params![folder_id, date_ms, sender, subject],
                    |row| row.get::<_, bool>(0),
                )?)
            })
            .await
            .unwrap_or(false)
    }

    pub(crate) async fn is_in_folder(&self, folder_id: i64, header_id: Option<String>) -> bool {
        let Some(header_id) = header_id.filter(|id| !id.trim().is_empty()) else {
            return false;
        };
        self.db
            .read(move |conn| {
                Ok(conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM messages
                     WHERE folder_id = ?1 AND message_id = ?2)",
                    params![folder_id, header_id],
                    |row| row.get::<_, bool>(0),
                )?)
            })
            .await
            .unwrap_or(false)
    }

    /// The complete original of one message, for "Forward as attachment": what
    /// this app keeps, or a download from the mail server (IMAP, Gmail,
    /// Microsoft 365, POP3). Refuses one larger than 25 MB.
    pub async fn forwardable_original(&self, message_id: i64) -> Result<Vec<u8>> {
        const MAX_FORWARD_BYTES: usize = 25 * 1024 * 1024;
        let bytes = match self.original_message(message_id).await {
            Ok(bytes) => bytes,
            Err(first) => {
                let message = self
                    .db
                    .read(move |conn| {
                        Ok(conn
                            .query_row(
                                "SELECT account_id, thread_id, subject, message_id, is_read, is_starred
                                 FROM messages WHERE id = ?1",
                                params![message_id],
                                |row| {
                                    Ok(SourceMessage {
                                        id: message_id,
                                        account_id: row.get(0)?,
                                        thread_id: row.get::<_, Option<i64>>(1)?.unwrap_or_default(),
                                        subject: row.get(2)?,
                                        header_id: row.get(3)?,
                                        is_read: row.get::<_, i64>(4)? != 0,
                                        is_starred: row.get::<_, i64>(5)? != 0,
                                    })
                                },
                            )
                            .optional()?)
                    })
                    .await?
                    .ok_or(first)?;
                self.read_original(&message)
                    .await
                    .map_err(CoreError::Other)?
            }
        };
        if bytes.len() > MAX_FORWARD_BYTES {
            return Err(CoreError::Other(
                "The message is larger than 25 MB and cannot be attached".into(),
            ));
        }
        Ok(bytes)
    }

    /// The complete original of a message, downloading it first when needed.
    async fn read_original(&self, message: &SourceMessage) -> std::result::Result<Vec<u8>, String> {
        let message_id = message.id;
        let load = |core: &Core| {
            let core = core.db.clone();
            async move {
                core.read(move |conn| {
                    Ok(conn.query_row(
                        "SELECT m.body_state, m.raw_path, b.text_body, b.html_body,
                                (SELECT mail_protocol FROM accounts WHERE id = m.account_id)
                         FROM messages m LEFT JOIN message_bodies b ON b.message_id = m.id
                         WHERE m.id = ?1",
                        params![message_id],
                        |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, Option<String>>(1)?,
                                row.get::<_, Option<String>>(2)?,
                                row.get::<_, Option<String>>(3)?,
                                row.get::<_, Option<String>>(4)?,
                            ))
                        },
                    )?)
                })
                .await
                .map_err(|error| error.to_string())
            }
        };
        let mut state = load(self).await?;
        // IMAP and Gmail keep only the parts that were opened, not the whole
        // message: their account downloads the original. Other accounts answer
        // "cannot" at once and the stored copy is used below.
        if state.1.is_none() {
            let handle = self.handles.read().await.get(&message.account_id).cloned();
            if let Some(handle) = handle
                && let Ok(bytes) = handle.fetch_original(message_id).await
                && bytes.len() <= MAX_RAW_BYTES
            {
                return Ok(bytes);
            }
        }
        if state.0 != "cached" {
            self.request_body(message.account_id, message_id).await;
            let deadline = tokio::time::Instant::now() + DOWNLOAD_TIMEOUT;
            while state.0 != "cached" && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(250)).await;
                state = load(self).await?;
            }
            if state.0 != "cached" {
                return Err("the message could not be downloaded".into());
            }
        }
        let is_exchange = state.4.as_deref() == Some("exchange");
        if let Some(reason) = partial_reason(is_exchange, state.2.as_deref(), state.3.as_deref()) {
            // A message cached as headers only, or rebuilt because Microsoft 365
            // could not make its MIME at the time, is asked for again; if the
            // server still cannot, it is refused rather than copied short.
            if is_exchange {
                if let Err(error) = self.exchange_download_message(message_id).await {
                    return Err(format!(
                        "{reason} ({error}); the original stays in your Microsoft 365 mailbox, export it from Outlook to keep it"
                    ));
                }
                state = load(self).await?;
                if partial_reason(is_exchange, state.2.as_deref(), state.3.as_deref()).is_some() {
                    return Err(reason.into());
                }
            } else if state.4.as_deref() == Some("pop3") {
                // A POP3 message over the receive limit stayed on the server:
                // read it from there now, without storing it in the mailbox.
                let handle = self.handles.read().await.get(&message.account_id).cloned();
                let Some(handle) = handle else {
                    return Err(reason.into());
                };
                return match handle.fetch_original(message_id).await {
                    Ok(bytes) if bytes.len() <= MAX_RAW_BYTES => Ok(bytes),
                    Ok(_) => Err("the message is too large to copy".into()),
                    Err(error) => Err(format!(
                        "{reason}; it could not be read from the mail server ({error})"
                    )),
                };
            } else {
                return Err(reason.into());
            }
        }
        let path = state
            .1
            .ok_or_else(|| "no stored original of this message".to_owned())?;
        crate::file_io::read(&path, MAX_RAW_BYTES, "stored message")
            .await
            .map_err(|_| "the stored original of this message is missing".to_owned())
    }

    /// Write a message into the staging folder of the local import queue.
    pub(crate) async fn stage_message(&self, raw: &[u8]) -> std::result::Result<PathBuf, String> {
        use tokio::io::AsyncWriteExt;
        let dir = local::staging_dir(&self.paths);
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|error| error.to_string())?;
        let name = format!(
            "{}-{}.eml",
            now_ms(),
            STAGED.fetch_add(1, Ordering::Relaxed)
        );
        let path = dir.join(name);
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .await
            .map_err(|error| error.to_string())?;
        file.write_all(raw)
            .await
            .map_err(|error| error.to_string())?;
        file.sync_all().await.map_err(|error| error.to_string())?;
        Ok(path)
    }

    /// Wait until every queued action is done, failed or cancelled, or the
    /// timeout passes. Returns each action's last state and error.
    pub(crate) async fn wait_for_actions(
        &self,
        ids: &[i64],
    ) -> Result<HashMap<i64, (String, Option<String>)>> {
        let list = serde_json::to_string(ids)?;
        // The wait ends when nothing has been filed for the whole timeout, not
        // when the timeout has passed since the start: a long batch that keeps
        // moving is waited for.
        let mut deadline = tokio::time::Instant::now() + FILING_TIMEOUT;
        let mut finished_before = 0usize;
        loop {
            let list = list.clone();
            let states: HashMap<i64, (String, Option<String>)> = self
                .db
                .read(move |conn| {
                    let mut statement = conn.prepare(
                        "SELECT id, state, last_error FROM pending_actions
                         WHERE id IN (SELECT value FROM json_each(?1))",
                    )?;
                    let rows = statement.query_map(params![list], |row| {
                        Ok((row.get(0)?, (row.get(1)?, row.get(2)?)))
                    })?;
                    Ok(rows.collect::<std::result::Result<_, _>>()?)
                })
                .await?;
            let is_finished = |id: &i64| {
                states
                    .get(id)
                    // A row garbage collected after it finished counts as done.
                    .is_none_or(|(state, _)| {
                        matches!(state.as_str(), "done" | "failed" | "cancelled")
                    })
            };
            let finished_now = ids.iter().filter(|id| is_finished(id)).count();
            if finished_now > finished_before {
                finished_before = finished_now;
                deadline = tokio::time::Instant::now() + FILING_TIMEOUT;
            }
            let finished = finished_now == ids.len();
            if finished || tokio::time::Instant::now() >= deadline {
                let mut out = states;
                for id in ids {
                    out.entry(*id).or_insert_with(|| ("done".to_owned(), None));
                }
                return Ok(out);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// Back a local account up into `destination` (a new or empty folder).
    /// See the module notes for what the folder holds.
    pub async fn backup_local_account(
        &self,
        account_id: i64,
        destination: PathBuf,
    ) -> Result<LocalBackupReport> {
        let config = self
            .db
            .read(move |conn| repo::accounts::get_config(conn, account_id))
            .await?
            .ok_or_else(|| CoreError::NotFound("account".into()))?;
        if config.mail_protocol != MailProtocol::Local {
            return Err(CoreError::Other(
                "only a Local folders account can be backed up this way".into(),
            ));
        }
        let root = local::scan::root_of(&config)?;

        let (labels, messages, labelled_messages, snoozed_threads) = self
            .db
            .read(move |conn| collect_meta(conn, account_id))
            .await?;

        // Tasks that link to this account's mail travel too (by Message-ID).
        let tasks_json = self
            .task_export_json_for_account(config.email.clone())
            .await?;
        let (tasks_json, task_count) =
            match serde_json::from_str::<crate::tasks::transfer::TaskExport>(&tasks_json) {
                Ok(export) => {
                    let count: usize = export.projects.iter().map(|p| p.tasks.len()).sum();
                    ((count > 0).then_some(tasks_json), count)
                }
                Err(_) => (None, 0),
            };

        let (extras, draft_files) = self.collect_backup_extras(account_id).await?;
        let (contact_count, draft_count, event_count) = (
            extras.contacts.len(),
            extras.drafts.len(),
            extras.events.len(),
        );
        let extras_json = if contact_count + draft_count + event_count > 0 {
            Some(serde_json::to_vec_pretty(&extras)?)
        } else {
            None
        };

        let mut portable = PortableAccountConfig {
            email: config.email.clone(),
            display_name: config.display_name.clone(),
            provider: config.provider,
            auth_kind: config.auth_kind,
            mail_protocol: config.mail_protocol,
            username: config.username.clone(),
            jmap_url: String::new(),
            imap_host: String::new(),
            imap_port: 0,
            smtp_host: config.smtp_host.clone(),
            smtp_port: config.smtp_port,
            settings: config.settings.clone(),
        };
        // The new computer has its own folder, and no secret travels.
        portable.settings.connection.local_path = String::new();
        portable.settings.connection.client_key_pem = Default::default();
        portable.settings.connection.proxy_password = Default::default();

        let single_file = if std::fs::symlink_metadata(&root)
            .map(|meta| meta.is_file())
            .unwrap_or(false)
        {
            root.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        } else {
            None
        };
        let file = LocalBackupFile {
            format: BACKUP_FORMAT.into(),
            version: BACKUP_VERSION,
            created_at: chrono::Utc::now().to_rfc3339(),
            core_version: env!("CARGO_PKG_VERSION").into(),
            account: portable,
            single_file: single_file.clone(),
            labels,
            messages,
        };
        let json = serde_json::to_vec_pretty(&file)?;

        let (files, bytes) = tokio::task::spawn_blocking(move || -> Result<(u64, u64)> {
            prepare_destination(&destination, &root)?;
            let mail = destination.join(BACKUP_MAIL_DIR);
            std::fs::create_dir(&mail).map_err(io)?;
            let counts = match &single_file {
                Some(name) => copy_file(&root, &mail.join(name)).map(|size| (1, size)),
                None => copy_tree(&root, &mail),
            }
            .map_err(io)?;
            if let Some(tasks) = &tasks_json {
                std::fs::write(destination.join(BACKUP_TASKS_FILE), tasks).map_err(io)?;
            }
            for (source, relative) in &draft_files {
                let target = destination.join(BACKUP_DRAFTS_DIR).join(relative);
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent).map_err(io)?;
                }
                // A backup must be restorable without this profile's key.
                if crate::vault::seals(source) {
                    std::fs::write(&target, crate::vault::read(source).map_err(io)?).map_err(io)?;
                } else {
                    copy_file(source, &target).map_err(io)?;
                }
            }
            if let Some(extras) = &extras_json {
                std::fs::write(destination.join(BACKUP_EXTRAS_FILE), extras).map_err(io)?;
            }
            // The sidecar goes last: a backup without it is plainly unfinished.
            std::fs::write(destination.join(BACKUP_FILE), json).map_err(io)?;
            Ok(counts)
        })
        .await
        .map_err(|error| CoreError::Other(error.to_string()))??;
        Ok(LocalBackupReport {
            files,
            bytes,
            labelled_messages,
            snoozed_threads,
            tasks: task_count,
            contacts: contact_count,
            drafts: draft_count,
            events: event_count,
        })
    }

    /// The saved contacts (the address book) and the drafts of an account, and
    /// the draft attachment files to copy (`source`, path below the drafts
    /// folder). Contacts that only exist because mail was seen are left out:
    /// they are learned again from the restored mail.
    async fn collect_backup_extras(
        &self,
        account_id: i64,
    ) -> Result<(BackupExtras, Vec<(PathBuf, String)>)> {
        use base64::Engine;
        let mut extras = BackupExtras::default();
        let records = self
            .db
            .read(move |conn| {
                let mut statement = conn.prepare(
                    "SELECT id FROM contacts WHERE is_managed = 1 OR is_favorite = 1
                     ORDER BY id LIMIT ?1",
                )?;
                let ids = statement
                    .query_map(params![MAX_EXTRA_CONTACTS], |row| row.get::<_, i64>(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                let mut out = Vec::new();
                for id in ids {
                    if let Some(record) = repo::contacts::get_record(conn, id)? {
                        out.push(record);
                    }
                }
                Ok(out)
            })
            .await?;
        for mut record in records {
            let photo = record
                .extras
                .photo
                .take()
                .map(|bytes| base64::engine::general_purpose::STANDARD.encode(bytes));
            extras.contacts.push(BackupContact { record, photo });
        }

        let draft_ids: Vec<i64> = self
            .db
            .read(move |conn| {
                let mut statement = conn.prepare(
                    "SELECT id FROM messages WHERE account_id = ?1 AND is_draft = 1
                     ORDER BY id LIMIT ?2",
                )?;
                Ok(statement
                    .query_map(params![account_id, MAX_EXTRA_DRAFTS], |row| row.get(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?)
            })
            .await?;
        let mut files: Vec<(PathBuf, String)> = Vec::new();
        let mut total = 0_u64;
        for draft_id in draft_ids {
            let Ok(draft) = self.get_draft(draft_id).await else {
                continue;
            };
            let number = extras.drafts.len();
            let mut attachments = Vec::new();
            let mut complete = true;
            for (index, attachment) in draft.attachments.iter().enumerate() {
                let path = PathBuf::from(&attachment.file_path);
                let size = match std::fs::symlink_metadata(&path) {
                    Ok(meta) if meta.is_file() && meta.len() <= MAX_DRAFT_FILE_BYTES => meta.len(),
                    _ => {
                        complete = false;
                        break;
                    }
                };
                total += size;
                if total > MAX_DRAFT_TOTAL_BYTES {
                    complete = false;
                    break;
                }
                let relative = format!("{number}/{index}");
                attachments.push(BackupDraftFile {
                    name: attachment.filename.clone(),
                    file: relative.clone(),
                });
                files.push((path, relative));
            }
            if !complete {
                // A draft is kept whole or not at all; one with a missing or
                // oversized attachment is left out of the backup.
                files.retain(|(_, relative)| !relative.starts_with(&format!("{number}/")));
                continue;
            }
            extras.drafts.push(BackupDraft {
                to: draft.to,
                cc: draft.cc,
                bcc: draft.bcc,
                subject: draft.subject,
                body_text: draft.body_text,
                body_html: draft.body_html,
                mode: draft.mode,
                attachments,
            });
        }
        extras.events = self
            .calendar_db
            .read(move |conn| {
                let mut statement = conn.prepare(
                    "SELECT summary, location, description, join_url, starts_at, ends_at,
                            all_day, rrule, reminder_minutes
                     FROM calendar_events
                     WHERE account_id = 0 AND calendar_id IS NULL AND is_local = 1
                       AND deleted = 0 AND summary IS NOT NULL
                     ORDER BY starts_at, id LIMIT ?1",
                )?;
                let rows = statement
                    .query_map(params![MAX_EXTRA_EVENTS], |row| {
                        let starts_at: i64 = row.get(4)?;
                        let ends_at: Option<i64> = row.get(5)?;
                        Ok(BackupEvent {
                            summary: row.get(0)?,
                            location: row.get(1)?,
                            description: row.get(2)?,
                            join_url: row.get(3)?,
                            starts_at,
                            ends_at: ends_at.unwrap_or(starts_at + 1_800_000),
                            all_day: row.get::<_, i64>(6)? != 0,
                            rrule: row.get(7)?,
                            reminder_minutes: row.get(8)?,
                        })
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await?;
        Ok((extras, files))
    }

    /// Put back what `collect_backup_extras` saved. A contact that already
    /// exists here is kept as it is. Anything damaged is skipped.
    async fn restore_backup_extras(&self, backup: &Path, account_id: i64) {
        use base64::Engine;
        let path = backup.join(BACKUP_EXTRAS_FILE);
        let text = tokio::task::spawn_blocking(move || -> Option<Vec<u8>> {
            let meta = std::fs::symlink_metadata(&path).ok()?;
            if !meta.is_file() || meta.len() > MAX_BACKUP_FILE_BYTES {
                return None;
            }
            std::fs::read(&path).ok()
        })
        .await
        .ok()
        .flatten();
        let Some(extras) =
            text.and_then(|bytes| serde_json::from_slice::<BackupExtras>(&bytes).ok())
        else {
            return;
        };
        let now = now_ms();
        for contact in extras
            .contacts
            .into_iter()
            .take(MAX_EXTRA_CONTACTS as usize)
        {
            let mut record = contact.record;
            record.id = 0;
            record.is_managed = true;
            record.has_photo = false;
            record.account_ids.clear();
            let photo = contact
                .photo
                .and_then(|text| base64::engine::general_purpose::STANDARD.decode(text).ok())
                .filter(|bytes| {
                    !bytes.is_empty() && bytes.len() <= crate::models::MAX_CONTACT_PHOTO_BYTES
                });
            let _ = self
                .db
                .write(move |conn| {
                    let email = record.email.trim().to_lowercase();
                    let exists: bool = conn.query_row(
                        "SELECT EXISTS(SELECT 1 FROM contacts WHERE email = ?1 COLLATE NOCASE)",
                        params![email],
                        |row| row.get(0),
                    )?;
                    if exists {
                        return Ok(());
                    }
                    let saved = repo::contacts::save_record(conn, &record, now)?;
                    if let Some(photo) = photo {
                        repo::contacts::set_photo(conn, saved.id, Some(&photo))?;
                    }
                    Ok(())
                })
                .await;
        }
        for event in extras.events.into_iter().take(MAX_EXTRA_EVENTS as usize) {
            // Damaged values are skipped; an event that is already in the
            // local calendar (same title and times) is kept as it is.
            if event.summary.trim().is_empty() || event.ends_at <= event.starts_at {
                continue;
            }
            let reminder = event
                .reminder_minutes
                .filter(|minutes| (0..=40_320).contains(minutes));
            let rrule = event
                .rrule
                .as_deref()
                .map(|text| text.trim().trim_start_matches("RRULE:").to_owned())
                .filter(|text| !text.is_empty() && text.len() <= 500);
            let uid = format!("{}-{}@rustmail", now_ms(), crate::mime::rand_token());
            let _ = self
                .calendar_db
                .write(move |conn| {
                    let exists: bool = conn.query_row(
                        "SELECT EXISTS(SELECT 1 FROM calendar_events
                         WHERE account_id = 0 AND calendar_id IS NULL AND deleted = 0
                           AND summary = ?1 AND starts_at = ?2 AND ends_at = ?3)",
                        params![event.summary.trim(), event.starts_at, event.ends_at],
                        |row| row.get(0),
                    )?;
                    if exists {
                        return Ok(());
                    }
                    let id = repo::calendar::insert_local(
                        conn,
                        0,
                        None,
                        &uid,
                        event.summary.trim(),
                        event.location.as_deref(),
                        event.description.as_deref(),
                        event.join_url.as_deref(),
                        "",
                        &[],
                        event.starts_at,
                        event.ends_at,
                        event.all_day,
                    )?;
                    if reminder.is_some() {
                        repo::calendar::set_reminder(conn, id, reminder)?;
                    }
                    if rrule.is_some() {
                        repo::calendar::set_rrule(conn, id, rrule.as_deref())?;
                    }
                    Ok(())
                })
                .await;
        }
        for (number, draft) in extras
            .drafts
            .into_iter()
            .take(MAX_EXTRA_DRAFTS as usize)
            .enumerate()
        {
            let mut attachments = Vec::new();
            let mut usable = true;
            for file in &draft.attachments {
                // Only `<number>/<number>` below the drafts folder is read.
                let well_formed = file
                    .file
                    .split('/')
                    .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
                    && file.file.split('/').count() == 2;
                let path = backup.join(BACKUP_DRAFTS_DIR).join(&file.file);
                let regular = well_formed
                    && std::fs::symlink_metadata(&path)
                        .map(|meta| meta.is_file() && meta.len() <= MAX_DRAFT_FILE_BYTES)
                        .unwrap_or(false);
                if !regular {
                    usable = false;
                    break;
                }
                attachments.push(crate::models::DraftAttachmentIn {
                    file_path: path.to_string_lossy().into_owned(),
                    filename: file.name.clone(),
                });
            }
            if !usable {
                tracing::warn!(draft = number, "a draft in the backup is damaged; skipped");
                continue;
            }
            let mode = match draft.mode.as_str() {
                "reply" | "reply_all" | "forward" => draft.mode.clone(),
                _ => "new".to_owned(),
            };
            let result = self
                .save_draft(crate::models::SaveDraftArgs {
                    draft_id: None,
                    account_id,
                    from: None,
                    to: draft.to,
                    cc: draft.cc,
                    bcc: draft.bcc,
                    subject: draft.subject,
                    body_text: draft.body_text,
                    body_html: draft.body_html,
                    mode,
                    in_reply_to_message_id: None,
                    attachments,
                })
                .await;
            if let Err(error) = result {
                tracing::warn!(draft = number, %error, "a draft in the backup could not be restored");
            }
        }
    }

    /// Restore a backup made by `backup_local_account` into `target` (a new or
    /// empty folder) and add the account. Refused when an account with the
    /// same address already exists here.
    pub async fn restore_local_account(
        &self,
        backup: PathBuf,
        target: PathBuf,
    ) -> Result<crate::models::Account> {
        let read_from = backup.clone();
        let file = tokio::task::spawn_blocking(move || read_backup_file(&read_from))
            .await
            .map_err(|error| CoreError::Other(error.to_string()))??;
        let email = file.account.email.clone();
        let existing = self
            .db
            .read({
                let email = email.clone();
                move |conn| repo::accounts::find_by_email(conn, &email)
            })
            .await?;
        if existing.is_some() {
            return Err(CoreError::Other(format!(
                "an account for {email} already exists here; remove it first"
            )));
        }
        let single_file = file.single_file.clone();
        let source = backup.join(BACKUP_MAIL_DIR);
        let target_for_copy = target.clone();
        let (root, local_path) =
            tokio::task::spawn_blocking(move || -> Result<(PathBuf, PathBuf)> {
                let root = prepare_restore_target(&target_for_copy, &source)?;
                let outcome = match &single_file {
                    Some(name) => {
                        if !valid_file_name(name) {
                            return Err(CoreError::Other(
                                "the backup names an invalid file".into(),
                            ));
                        }
                        copy_file(&source.join(name), &root.join(name)).map(|_| root.join(name))
                    }
                    None => copy_tree(&source, &root).map(|_| root.clone()),
                };
                match outcome {
                    Ok(path) => Ok((root, path)),
                    Err(error) => {
                        // Nothing was there before, so remove what was copied.
                        let _ = clear_dir(&root);
                        Err(io(error))
                    }
                }
            })
            .await
            .map_err(|error| CoreError::Other(error.to_string()))??;

        let mut connection = file.account.settings.connection.clone();
        connection.local_path = local_path.to_string_lossy().into_owned();
        let args = AddPasswordAccountArgs {
            email: email.clone(),
            display_name: file.account.display_name.clone(),
            username: file.account.username.clone(),
            password: String::new(),
            mail_protocol: MailProtocol::Local,
            jmap_url: String::new(),
            imap_host: String::new(),
            imap_port: 0,
            smtp_host: file.account.smtp_host.clone(),
            smtp_port: file.account.smtp_port,
            connection,
            smtp_password: None,
            client_key_pem: None,
        };
        let account = match self.add_account_password(args).await {
            Ok(account) => account,
            Err(error) => {
                let clean = root.clone();
                let _ = tokio::task::spawn_blocking(move || clear_dir(&clean)).await;
                return Err(error);
            }
        };

        let account_id = account.id;
        let labels = file.labels.clone();
        let messages = file.messages.clone();
        self.db
            .write(move |conn| {
                let tx = conn.transaction()?;
                apply_meta(&tx, account_id, &labels, &messages)?;
                tx.commit()?;
                Ok(())
            })
            .await?;
        // The tasks that were linked to this account's mail.
        let tasks_path = backup.join(BACKUP_TASKS_FILE);
        let tasks_text = tokio::task::spawn_blocking(move || -> Option<String> {
            let meta = std::fs::symlink_metadata(&tasks_path).ok()?;
            if !meta.is_file() || meta.len() > crate::tasks::transfer::MAX_IMPORT_BYTES as u64 {
                return None;
            }
            std::fs::read_to_string(&tasks_path).ok()
        })
        .await
        .ok()
        .flatten();
        if let Some(text) = tasks_text {
            // A damaged task file must not undo a restored account.
            let _ = self.task_import_json(&text).await;
        }
        self.restore_backup_extras(&backup, account_id).await;
        // Show the restored labels at once.
        let _ = self.sync_now(Some(account_id)).await;
        Ok(account)
    }
}

fn io(error: std::io::Error) -> CoreError {
    CoreError::Other(format!("backup: {error}"))
}

pub(crate) fn shorten(subject: &str) -> String {
    let line = subject.split_whitespace().collect::<Vec<_>>().join(" ");
    let line = if line.is_empty() {
        "(no subject)".to_owned()
    } else {
        line
    };
    line.chars().take(60).collect()
}

fn valid_file_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', '\0'])
}

/// The labels and snoozes of a local account's messages, keyed by Message-ID.
#[allow(clippy::type_complexity)]
fn collect_meta(
    conn: &rusqlite::Connection,
    account_id: i64,
) -> Result<(Vec<BackupLabel>, Vec<BackupMessage>, usize, usize)> {
    let mut labels: Vec<BackupLabel> = Vec::new();
    let mut by_header: HashMap<String, BackupMessage> = HashMap::new();
    {
        let mut statement = conn.prepare(
            "SELECT m.message_id, l.name, l.color, l.owner_account_id IS NULL
             FROM messages m
             JOIN message_labels ml ON ml.message_id = m.id
             JOIN labels l ON l.id = ml.label_id
             WHERE m.account_id = ?1 AND m.message_id <> '' AND l.is_auto = 0
             ORDER BY m.id, l.name",
        )?;
        let rows = statement.query_map(params![account_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, bool>(3)?,
            ))
        })?;
        for row in rows {
            let (header, name, color, global) = row?;
            if !labels.iter().any(|label| label.name == name) {
                labels.push(BackupLabel {
                    name: name.clone(),
                    color,
                    global,
                });
            }
            let entry = by_header
                .entry(header.clone())
                .or_insert_with(|| BackupMessage {
                    message_id: header,
                    labels: Vec::new(),
                    snooze_wake_at: None,
                });
            if !entry.labels.contains(&name) {
                entry.labels.push(name);
            }
        }
    }
    let labelled_messages = by_header.len();
    let mut snoozed_threads = 0;
    {
        let mut statement = conn.prepare(
            "SELECT m.message_id, s.wake_at FROM snoozes s
             JOIN messages m ON m.id = (SELECT MIN(id) FROM messages
                                         WHERE thread_id = s.thread_id AND message_id <> '')
             WHERE s.account_id = ?1",
        )?;
        let rows = statement.query_map(params![account_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (header, wake_at) = row?;
            by_header
                .entry(header.clone())
                .or_insert_with(|| BackupMessage {
                    message_id: header,
                    labels: Vec::new(),
                    snooze_wake_at: None,
                })
                .snooze_wake_at = Some(wake_at);
            snoozed_threads += 1;
        }
    }
    let mut messages: Vec<BackupMessage> = by_header.into_values().collect();
    messages.sort_by(|a, b| a.message_id.cmp(&b.message_id));
    Ok((labels, messages, labelled_messages, snoozed_threads))
}

/// Create the labels of a backup for the restored account and park its labels
/// and snoozes under their Message-IDs for the scan to apply.
fn apply_meta(
    tx: &rusqlite::Transaction,
    account_id: i64,
    labels: &[BackupLabel],
    messages: &[BackupMessage],
) -> Result<()> {
    let mut ids: HashMap<String, i64> = HashMap::new();
    for label in labels {
        let name = label.name.trim();
        if name.is_empty() || name.len() > 200 {
            continue;
        }
        let existing: Option<i64> = tx
            .query_row(
                "SELECT id FROM labels
                 WHERE name = ?1 COLLATE NOCASE
                   AND ((scope = 'global') OR (scope = 'account' AND owner_account_id = ?2))
                 ORDER BY scope = 'account' DESC LIMIT 1",
                params![name, account_id],
                |row| row.get(0),
            )
            .ok();
        let id = match existing {
            Some(id) => id,
            None => {
                let color = if label.color.len() <= 16 && label.color.starts_with('#') {
                    label.color.as_str()
                } else {
                    "#6b7280"
                };
                repo::labels::save(tx, None, name, color, 0, Some(account_id))?.id
            }
        };
        ids.insert(label.name.clone(), id);
    }
    let now = now_ms();
    for message in messages {
        let header = message.message_id.trim();
        if header.is_empty() || header.len() > 998 {
            continue;
        }
        for name in &message.labels {
            if let Some(label_id) = ids.get(name) {
                tx.execute(
                    "INSERT OR IGNORE INTO local_kept_labels(account_id, header_id, label_id, kept_at)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![account_id, header, label_id, now],
                )?;
            }
        }
        if let Some(wake_at) = message.snooze_wake_at {
            tx.execute(
                "INSERT OR REPLACE INTO local_kept_snoozes(account_id, header_id, wake_at, kept_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![account_id, header, wake_at, now],
            )?;
        }
    }
    // The first scan may already have imported the messages.
    local::scan::restore_all_kept(tx, account_id)?;
    Ok(())
}

fn read_backup_file(dir: &Path) -> Result<LocalBackupFile> {
    use std::io::Read;
    let meta = std::fs::symlink_metadata(dir)
        .map_err(|error| CoreError::Other(format!("cannot open the backup folder: {error}")))?;
    if !meta.is_dir() {
        return Err(CoreError::Other("choose the backup folder".into()));
    }
    let mail = dir.join(BACKUP_MAIL_DIR);
    let mail_ok = std::fs::symlink_metadata(&mail)
        .map(|meta| meta.is_dir())
        .unwrap_or(false);
    let path = dir.join(BACKUP_FILE);
    let regular = std::fs::symlink_metadata(&path)
        .map(|meta| meta.is_file())
        .unwrap_or(false);
    if !mail_ok || !regular {
        return Err(CoreError::Other(
            "this folder is not a finished Rustmail local backup".into(),
        ));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(&path)
        .map_err(io)?
        .take(MAX_BACKUP_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(io)?;
    if bytes.len() as u64 > MAX_BACKUP_FILE_BYTES {
        return Err(CoreError::Other(
            "the backup description is too large".into(),
        ));
    }
    let file: LocalBackupFile = serde_json::from_slice(&bytes)
        .map_err(|error| CoreError::Other(format!("the backup description is damaged: {error}")))?;
    if file.format != BACKUP_FORMAT {
        return Err(CoreError::Other(
            "this is not a Rustmail local backup".into(),
        ));
    }
    if file.version != BACKUP_VERSION {
        return Err(CoreError::Other(
            "this backup was made by a newer Rustmail".into(),
        ));
    }
    if file.account.mail_protocol != MailProtocol::Local {
        return Err(CoreError::Other(
            "this backup is not of a local account".into(),
        ));
    }
    if file.messages.len() > MAX_BACKUP_ENTRIES || file.labels.len() > 10_000 {
        return Err(CoreError::Other(
            "the backup description is too large".into(),
        ));
    }
    let email = file.account.email.trim();
    if email.len() > 320 || !email.contains('@') {
        return Err(CoreError::Other(
            "the backup has an invalid email address".into(),
        ));
    }
    Ok(file)
}

/// The destination must be new or empty and must not lie inside the mail
/// folder being copied (nor contain it).
fn prepare_destination(destination: &Path, root: &Path) -> Result<()> {
    if std::fs::symlink_metadata(destination).is_ok() {
        if !local::is_empty_dir(destination) {
            return Err(CoreError::Other(
                "choose a new or empty folder for the backup".into(),
            ));
        }
    } else {
        std::fs::create_dir_all(destination).map_err(io)?;
    }
    let destination = std::fs::canonicalize(destination).map_err(io)?;
    let root = std::fs::canonicalize(root).map_err(io)?;
    if destination.starts_with(&root) || root.starts_with(&destination) {
        return Err(CoreError::Other(
            "the backup folder cannot be inside the mail folder (or contain it)".into(),
        ));
    }
    Ok(())
}

/// A restore target must be new or empty and outside the backup.
fn prepare_restore_target(target: &Path, source: &Path) -> Result<PathBuf> {
    if std::fs::symlink_metadata(target).is_ok() {
        if !local::is_empty_dir(target) {
            return Err(CoreError::Other(
                "choose a new or empty folder to restore into".into(),
            ));
        }
    } else {
        std::fs::create_dir_all(target).map_err(io)?;
    }
    let target = std::fs::canonicalize(target).map_err(io)?;
    let source = std::fs::canonicalize(source).map_err(io)?;
    if target.starts_with(&source) || source.starts_with(&target) {
        return Err(CoreError::Other(
            "restore into a folder outside the backup".into(),
        ));
    }
    Ok(target)
}

fn clear_dir(dir: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let kind = std::fs::symlink_metadata(&path)?;
        if kind.is_dir() {
            std::fs::remove_dir_all(&path)?;
        } else {
            std::fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// Copy one regular file, keeping its modification time. Returns its size.
fn copy_file(from: &Path, to: &Path) -> std::io::Result<u64> {
    let meta = std::fs::symlink_metadata(from)?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let size = std::fs::copy(from, to)?;
    if let Ok(modified) = meta.modified()
        && let Ok(file) = std::fs::OpenOptions::new().write(true).open(to)
    {
        let _ = file.set_modified(modified);
    }
    Ok(size)
}

/// Copy a directory tree: regular files and folders only (links and special
/// files are left out), bounded in depth and size, modification times kept.
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<(u64, u64)> {
    let mut files = 0_u64;
    let mut bytes = 0_u64;
    copy_dir(from, to, 0, &mut files, &mut bytes)?;
    Ok((files, bytes))
}

fn copy_dir(
    from: &Path,
    to: &Path,
    depth: usize,
    files: &mut u64,
    bytes: &mut u64,
) -> std::io::Result<()> {
    if depth > MAX_TREE_DEPTH {
        return Err(std::io::Error::other("the folders are nested too deeply"));
    }
    std::fs::create_dir_all(to)?;
    let source_meta = std::fs::symlink_metadata(from)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let target = to.join(entry.file_name());
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            copy_dir(&entry.path(), &target, depth + 1, files, bytes)?;
        } else if kind.is_file() {
            *files += 1;
            if *files > MAX_TREE_FILES {
                return Err(std::io::Error::other("there are too many files to copy"));
            }
            *bytes += copy_file(&entry.path(), &target)?;
        }
    }
    // Directory times last, because filing files into them changed them: a
    // Maildir's cur/ and new/ times are what a rescan compares.
    if let Ok(modified) = source_meta.modified()
        && let Ok(dir) = std::fs::File::open(to)
    {
        let _ = dir.set_modified(modified);
    }
    Ok(())
}
