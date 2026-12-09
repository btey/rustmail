//! One-time import of mail files into a folder of a Local account: single
//! messages (`.eml`) and mailbox files (`.mbox`, as written by Thunderbird,
//! K-9 Mail exports and most other programs).
//!
//! Every message is staged in the app's own staging folder and filed by the
//! account's worker, the same way a copy from another account is, so the
//! folder formats (Maildir, MH, mbox) stay the worker's business. The files
//! the person picks are only read. A message already in the folder (same
//! Message-ID) is not filed twice, so importing the same file again changes
//! nothing.

use crate::Core;
use crate::db::repo;
use crate::error::{CoreError, Result};
use crate::local;
use crate::local::mbox;
use crate::local_transfer::shorten;
use crate::models::MailProtocol;
use rusqlite::params;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Files and messages one import may carry.
pub const MAX_FILES: usize = 100;
pub const MAX_MESSAGES: usize = 20_000;
/// The largest single mail file read (an mbox of a whole mailbox can be big).
const MAX_FILE_BYTES: usize = 1024 * 1024 * 1024;
/// The largest single message filed.
const MAX_MESSAGE_BYTES: usize = 128 * 1024 * 1024;

/// What an import did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportReport {
    /// Messages filed in the folder.
    pub imported: usize,
    /// Messages that were already in the folder.
    pub already_there: usize,
    /// Files or messages that were not imported, each with the reason.
    pub skipped: Vec<String>,
    /// Messages still queued when the wait ended (the account is busy); they
    /// are filed later.
    pub waiting: usize,
    /// More messages than one import takes were found; the rest were left.
    pub over_limit: bool,
}

struct Candidate {
    label: String,
    raw: Vec<u8>,
    seen: bool,
    flagged: bool,
    message_id: Option<String>,
}

fn name_of(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into())
}

/// Whether the bytes are an mbox: the first line is a `From ` line.
fn is_mbox(bytes: &[u8], path: &Path) -> bool {
    let extension = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "eml" => false,
        "mbox" | "mbx" => true,
        _ => bytes.starts_with(b"From "),
    }
}

/// `(label, Message-ID)` when the bytes look like a message at all: a header
/// block with at least a sender, recipient, subject or date.
fn inspect(raw: &[u8]) -> Option<(String, Option<String>)> {
    let message = mail_parser::MessageParser::default().parse(raw)?;
    if message.from().is_none()
        && message.to().is_none()
        && message.subject().is_none()
        && message.date().is_none()
    {
        return None;
    }
    let id = message
        .message_id()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    let subject = message.subject().unwrap_or("(no subject)").to_owned();
    Some((shorten(&subject), id))
}

impl Core {
    /// Import the messages in `paths` (`.eml` files and mbox files) into a
    /// folder of a Local account. Nothing is deleted or changed in the files.
    pub async fn import_mail_files(
        &self,
        target_folder_id: i64,
        paths: Vec<PathBuf>,
    ) -> Result<ImportReport> {
        if paths.is_empty() {
            return Ok(ImportReport::default());
        }
        if paths.len() > MAX_FILES {
            return Err(CoreError::Other(format!(
                "choose at most {MAX_FILES} files at a time"
            )));
        }
        let (account_id, is_local, has_folder, imap) = self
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
                // A plain IMAP account takes mail by APPEND into a folder
                // that can be selected and is not an Inbox (an import there
                // would be filtered like new mail).
                let imap = (config.mail_protocol == MailProtocol::Imap
                    && config.provider == crate::models::Provider::Imap
                    && !config.settings.connection.is_local()
                    && folder.selectable
                    && folder.role.as_deref() != Some("inbox"))
                .then(|| (config.clone(), folder.imap_name.clone()));
                Ok((
                    config.id,
                    config.mail_protocol == MailProtocol::Local,
                    has_folder,
                    imap,
                ))
            })
            .await?;
        if !is_local && imap.is_none() {
            return Err(CoreError::Other(
                "mail can be imported into the folders of a Local folders account, or into \
                 a folder of an IMAP account other than its Inbox"
                    .into(),
            ));
        }
        if is_local && !has_folder {
            return Err(CoreError::Other(
                "that folder cannot receive mail (it only holds other folders)".into(),
            ));
        }

        let mut report = ImportReport::default();
        let mut candidates: Vec<Candidate> = Vec::new();
        'files: for path in &paths {
            let file = name_of(path);
            let bytes = match crate::file_io::read(path, MAX_FILE_BYTES, "mail file").await {
                Ok(bytes) => bytes,
                Err(error) => {
                    report.skipped.push(format!("{file}: {error}"));
                    continue;
                }
            };
            let pieces: Vec<(Vec<u8>, bool, bool)> = if is_mbox(&bytes, path) {
                mbox::parse(&bytes)
                    .into_iter()
                    .map(|m| (m.raw, m.flags.seen, m.flags.flagged))
                    .collect()
            } else {
                vec![(bytes, true, false)]
            };
            if pieces.is_empty() {
                report.skipped.push(format!("{file}: it holds no messages"));
                continue;
            }
            for (raw, seen, flagged) in pieces {
                if candidates.len() >= MAX_MESSAGES {
                    report.over_limit = true;
                    break 'files;
                }
                if raw.len() > MAX_MESSAGE_BYTES {
                    report
                        .skipped
                        .push(format!("{file}: a message is too large"));
                    continue;
                }
                match inspect(&raw) {
                    Some((label, message_id)) => candidates.push(Candidate {
                        label,
                        raw,
                        seen,
                        flagged,
                        message_id,
                    }),
                    None => report.skipped.push(format!("{file}: not a mail message")),
                }
            }
        }

        // Stage what is new; the same Message-ID twice (in one file or two,
        // or already in the folder) is filed once.
        let mut seen_ids: HashSet<String> = HashSet::new();
        let mut staged: Vec<(Candidate, PathBuf)> = Vec::new();
        let mut to_append: Vec<Candidate> = Vec::new();
        for candidate in candidates {
            // A message without a Message-ID is told apart by its content, so
            // the same one in two files is filed once (a repeat import of it
            // is not recognised: nothing in the folder says what it was).
            let key = candidate.message_id.clone().unwrap_or_else(|| {
                use sha2::{Digest, Sha256};
                format!("sha256:{:x}", Sha256::digest(&candidate.raw))
            });
            if !seen_ids.insert(key)
                || (candidate.message_id.is_some()
                    && self
                        .is_in_folder(target_folder_id, candidate.message_id.clone())
                        .await)
            {
                report.already_there += 1;
                continue;
            }
            if imap.is_some() {
                to_append.push(candidate);
                continue;
            }
            match self.stage_message(&candidate.raw).await {
                Ok(path) => staged.push((candidate, path)),
                Err(error) => report.skipped.push(format!("{}: {error}", candidate.label)),
            }
        }
        if let Some((config, folder_name)) = imap {
            if to_append.is_empty() {
                return Ok(report);
            }
            // One connection for the whole import; a message is on the server
            // when APPEND is answered, and shows in the list after the next
            // check for mail.
            let mut session = self.connect_folder_imap(&config).await?;
            for candidate in to_append {
                match crate::imap::append_marked(
                    &mut session,
                    &folder_name,
                    &candidate.raw,
                    candidate.seen,
                    candidate.flagged,
                )
                .await
                {
                    Ok(()) => report.imported += 1,
                    Err(error) => report.skipped.push(format!("{}: {error}", candidate.label)),
                }
            }
            crate::imap::logout(session).await;
            return Ok(report);
        }
        if staged.is_empty() {
            return Ok(report);
        }

        let jobs: Vec<(String, bool, bool, PathBuf)> = staged
            .iter()
            .map(|(c, path)| (c.label.clone(), c.seen, c.flagged, path.clone()))
            .collect();
        let action_ids: Vec<i64> = self
            .db
            .write(move |conn| {
                let tx = conn.transaction()?;
                let mut ids = Vec::new();
                for (label, seen, flagged, path) in &jobs {
                    ids.push(repo::actions::enqueue(
                        &tx,
                        account_id,
                        local::IMPORT_RAW,
                        None,
                        None,
                        &serde_json::json!({
                            "folderId": target_folder_id,
                            "path": path.to_string_lossy(),
                            "seen": seen,
                            "flagged": flagged,
                            "subject": label,
                        }),
                        None,
                    )?);
                }
                tx.commit()?;
                Ok(ids)
            })
            .await?;
        for _ in 0..2 {
            let _ = self.sync_now(Some(account_id)).await;
        }
        let outcome = self.wait_for_actions(&action_ids).await?;
        for ((candidate, _), id) in staged.iter().zip(&action_ids) {
            match outcome.get(id) {
                Some((state, _)) if state == "done" => report.imported += 1,
                Some((state, error)) if state == "failed" || state == "cancelled" => {
                    report.skipped.push(format!(
                        "{}: {}",
                        candidate.label,
                        error
                            .clone()
                            .unwrap_or_else(|| "it could not be filed".into())
                    ));
                }
                _ => report.waiting += 1,
            }
        }
        Ok(report)
    }
}
