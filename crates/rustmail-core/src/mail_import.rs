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
    /// Thunderbird tag keys of the messages filed, by Message-ID (for the
    /// profile import, which turns them into labels).
    pub(crate) pending_tags: Vec<(String, Vec<String>)>,
    /// Messages Thunderbird had marked as deleted (it keeps them in the file
    /// until the folder is compacted); they are not imported.
    pub expunged: usize,
    /// Messages looked at in this call, after the ones skipped at the start
    /// (the next call of a long mailbox starts after them).
    pub consumed: usize,
    /// Attachments written to the attachments folder.
    pub attachments_saved: usize,
}

/// Where the attachments of imported messages are also written as files: a
/// folder per message below `root`.
pub(crate) struct AttachmentSink {
    pub root: PathBuf,
}

/// What a call may take: files and messages.
#[derive(Clone, Copy)]
pub(crate) struct Limits {
    pub files: usize,
    pub messages: usize,
}

impl Limits {
    pub(crate) const fn interactive() -> Self {
        Self {
            files: MAX_FILES,
            messages: MAX_MESSAGES,
        }
    }
}

/// The marks Thunderbird keeps in `X-Mozilla-Status`: a hex number with 1 =
/// read, 2 = answered, 4 = starred and 8 = deleted (not yet compacted away).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct MozillaMarks {
    pub seen: bool,
    pub flagged: bool,
    pub deleted: bool,
}

fn header_end(raw: &[u8]) -> usize {
    raw.windows(2)
        .position(|pair| pair == b"\n\n")
        .map(|at| at + 1)
        .or_else(|| {
            raw.windows(4)
                .position(|quad| quad == b"\r\n\r\n")
                .map(|at| at + 2)
        })
        .unwrap_or(raw.len())
}

/// The `X-Mozilla-Status` of a message, if it has one.
pub(crate) fn mozilla_marks(raw: &[u8]) -> Option<MozillaMarks> {
    let head = String::from_utf8_lossy(&raw[..header_end(raw).min(raw.len())]).into_owned();
    head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("x-mozilla-status")
            .then(|| u32::from_str_radix(value.trim(), 16).ok())
            .flatten()
            .map(|bits| MozillaMarks {
                seen: bits & 0x1 != 0,
                flagged: bits & 0x4 != 0,
                deleted: bits & 0x8 != 0,
            })
    })
}

/// The tag keys in `X-Mozilla-Keys` (space separated, the header may be
/// folded): `$label1`, `$label4` or a custom key. At most 32 are read.
pub(crate) fn mozilla_keys(raw: &[u8]) -> Vec<String> {
    let head = String::from_utf8_lossy(&raw[..header_end(raw).min(raw.len())]).into_owned();
    let mut value = String::new();
    let mut inside = false;
    for line in head.lines() {
        if line.starts_with([' ', '\t']) {
            if inside {
                value.push(' ');
                value.push_str(line.trim());
            }
            continue;
        }
        if inside {
            break;
        }
        if let Some((name, rest)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("x-mozilla-keys")
        {
            inside = true;
            value.push_str(rest.trim());
        }
    }
    value
        .split_whitespace()
        .filter(|key| key.len() <= 64)
        .take(32)
        .map(str::to_owned)
        .collect()
}

/// `raw` without Thunderbird's own bookkeeping headers (`X-Mozilla-Status`,
/// `X-Mozilla-Status2`, `X-Mozilla-Keys`); they would go stale in the new
/// store, where the read and starred marks are kept another way.
pub(crate) fn without_mozilla_headers(raw: &[u8]) -> Vec<u8> {
    let end = header_end(raw).min(raw.len());
    let mut out = Vec::with_capacity(raw.len());
    let mut skipping = false;
    let head = &raw[..end];
    let mut start = 0;
    while start < head.len() {
        let line_end = head[start..]
            .iter()
            .position(|b| *b == b'\n')
            .map_or(head.len(), |at| start + at + 1);
        let line = &head[start..line_end];
        let continuation = line.first().is_some_and(|b| *b == b' ' || *b == b'\t');
        if !continuation {
            let lower = String::from_utf8_lossy(line).to_ascii_lowercase();
            skipping = lower.starts_with("x-mozilla-status:")
                || lower.starts_with("x-mozilla-status2:")
                || lower.starts_with("x-mozilla-keys:");
        }
        if !skipping {
            out.extend_from_slice(line);
        }
        start = line_end;
    }
    out.extend_from_slice(&raw[end..]);
    out
}

struct Candidate {
    label: String,
    raw: Vec<u8>,
    seen: bool,
    flagged: bool,
    message_id: Option<String>,
    /// What tells a message without a Message-ID from another one: its date
    /// (milliseconds), first sender and subject.
    fields: Option<(i64, String, String)>,
    tags: Vec<String>,
}

/// The marks in the name of a Maildir file such as `1700000000.M1.host:2,FS`
/// (`S` seen, `F` flagged, `T` trashed). Windows tools write `!` or `;`
/// instead of the colon.
pub(crate) fn maildir_name_marks(name: &str) -> Option<MozillaMarks> {
    let (_, flags) = [":2,", "!2,", ";2,"]
        .into_iter()
        .find_map(|separator| name.rsplit_once(separator))?;
    Some(MozillaMarks {
        seen: flags.contains('S'),
        flagged: flags.contains('F'),
        deleted: flags.contains('T'),
    })
}

/// Google Takeout lists a message's Gmail labels in `X-Gmail-Labels`:
/// "Unread" means not read, "Starred" means starred.
pub(crate) fn gmail_label_marks(raw: &[u8]) -> Option<MozillaMarks> {
    let head = String::from_utf8_lossy(&raw[..header_end(raw).min(raw.len())]).into_owned();
    let mut value = String::new();
    let mut inside = false;
    for line in head.lines() {
        if line.starts_with([' ', '\t']) {
            if inside {
                value.push_str(line.trim());
            }
            continue;
        }
        inside = false;
        if let Some((name, rest)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("x-gmail-labels")
        {
            inside = true;
            value = rest.trim().to_owned();
        }
    }
    if value.is_empty() {
        return None;
    }
    let has = |wanted: &str| {
        value
            .split(',')
            .any(|label| label.trim().eq_ignore_ascii_case(wanted))
    };
    Some(MozillaMarks {
        seen: !has("Unread"),
        flagged: has("Starred"),
        deleted: false,
    })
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
#[allow(clippy::type_complexity)]
fn inspect(raw: &[u8]) -> Option<(String, Option<String>, Option<(i64, String, String)>)> {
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
    let fields = message.date().and_then(|date| {
        let sender = message.from()?.first()?.address()?.to_owned();
        Some((date.to_timestamp() * 1000, sender, subject.clone()))
    });
    Some((shorten(&subject), id, fields))
}

/// Most attachments written for one message, and the largest one.
const MAX_ATTACHMENTS_PER_MESSAGE: usize = 200;
const MAX_ATTACHMENT_BYTES: usize = 256 * 1024 * 1024;

/// Write the attachments of `raw` as files in a folder of their own below
/// `sink.root`: `<date> <subject> [<id>]`. The folder name is the same for the
/// same message, and a file that is already there is left alone, so repeating
/// an import writes nothing twice. Returns how many files were written.
async fn save_attachments(sink: &AttachmentSink, raw: &[u8], label: &str) -> usize {
    let (root, raw, label) = (sink.root.clone(), raw.to_vec(), label.to_owned());
    tokio::task::spawn_blocking(move || save_attachments_blocking(&root, &raw, &label))
        .await
        .unwrap_or(0)
}

fn save_attachments_blocking(root: &Path, raw: &[u8], label: &str) -> usize {
    use mail_parser::MimeHeaders;
    use sha2::{Digest, Sha256};
    let Some(message) = mail_parser::MessageParser::default().parse(raw) else {
        return 0;
    };
    let parts: Vec<_> = message
        .attachments()
        .take(MAX_ATTACHMENTS_PER_MESSAGE)
        .collect();
    if parts.is_empty() {
        return 0;
    }
    let date = message
        .date()
        .map(|d| format!("{:04}-{:02}-{:02}", d.year, d.month, d.day))
        .unwrap_or_else(|| "undated".into());
    let identity = message
        .message_id()
        .map(|id| id.as_bytes().to_vec())
        .unwrap_or_else(|| raw.to_vec());
    let hash = format!("{:x}", Sha256::digest(&identity));
    let folder = root.join(format!(
        "{date} {} [{}]",
        crate::safe_filename(label),
        &hash[..8]
    ));
    if std::fs::create_dir_all(&folder).is_err() {
        return 0;
    }
    // The tree is ours, but a link left there must not lead out of it.
    let inside = match (std::fs::canonicalize(&folder), std::fs::canonicalize(root)) {
        (Ok(folder), Ok(root)) => folder.starts_with(root),
        _ => false,
    };
    if !inside {
        return 0;
    }
    let mut written = 0;
    for (index, part) in parts.iter().enumerate() {
        let contents = part.contents();
        if contents.len() > MAX_ATTACHMENT_BYTES {
            continue;
        }
        let name = part
            .attachment_name()
            .map(crate::safe_filename)
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| format!("attachment-{}", index + 1));
        let mut path = folder.join(&name);
        if std::fs::symlink_metadata(&path).is_ok() {
            // Same name: the same file again (nothing to do), or another one.
            if std::fs::metadata(&path).is_ok_and(|meta| meta.len() == contents.len() as u64) {
                continue;
            }
            path = folder.join(format!("{}-{name}", index + 1));
            if std::fs::symlink_metadata(&path).is_ok() {
                continue;
            }
        }
        if std::fs::write(&path, contents).is_ok() {
            written += 1;
        }
    }
    written
}

impl Core {
    /// Import the messages in `paths` (`.eml` files and mbox files) into a
    /// folder of a Local account. Nothing is deleted or changed in the files.
    pub async fn import_mail_files(
        &self,
        target_folder_id: i64,
        paths: Vec<PathBuf>,
    ) -> Result<ImportReport> {
        self.import_files_with(target_folder_id, paths, Limits::interactive(), 0, None)
            .await
    }

    /// The import behind [`Core::import_mail_files`], with its limits, a count
    /// of messages to skip at the start (for a mailbox larger than one call
    /// takes) and an optional folder where attachments are also written.
    pub(crate) async fn import_files_with(
        &self,
        target_folder_id: i64,
        paths: Vec<PathBuf>,
        limits: Limits,
        skip: usize,
        sink: Option<&AttachmentSink>,
    ) -> Result<ImportReport> {
        if paths.is_empty() {
            return Ok(ImportReport::default());
        }
        if paths.len() > limits.files {
            return Err(CoreError::Other(format!(
                "choose at most {} files at a time",
                limits.files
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
        let mut piece_index = 0usize;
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
                // A message that mutt or Dovecot marked deleted (`X-Status: D`)
                // is still in the file until it is compacted: not brought along.
                let (gone, kept): (Vec<_>, Vec<_>) = mbox::parse(&bytes)
                    .into_iter()
                    .partition(|m| m.flags.deleted);
                report.expunged += gone.len();
                kept.into_iter()
                    .map(|m| (m.raw, m.flags.seen, m.flags.flagged))
                    .collect()
            } else {
                // A file named like a Maildir file carries its marks in the name.
                let marks = maildir_name_marks(&file);
                if marks.as_ref().is_some_and(|m| m.deleted) {
                    report.expunged += 1;
                    continue;
                }
                vec![(
                    bytes,
                    marks.as_ref().is_none_or(|m| m.seen),
                    marks.is_some_and(|m| m.flagged),
                )]
            };
            if pieces.is_empty() {
                report.skipped.push(format!("{file}: it holds no messages"));
                continue;
            }
            for (raw, mut seen, mut flagged) in pieces {
                if piece_index < skip {
                    piece_index += 1;
                    continue;
                }
                if candidates.len() >= limits.messages {
                    report.over_limit = true;
                    break 'files;
                }
                piece_index += 1;
                report.consumed += 1;
                if raw.len() > MAX_MESSAGE_BYTES {
                    report
                        .skipped
                        .push(format!("{file}: a message is too large"));
                    continue;
                }
                // Thunderbird's own marks win over the generic ones, and a
                // message it marked deleted is not brought along.
                let tags = mozilla_keys(&raw);
                let raw = match mozilla_marks(&raw) {
                    Some(marks) => {
                        if marks.deleted {
                            report.expunged += 1;
                            continue;
                        }
                        seen = marks.seen;
                        flagged = marks.flagged;
                        without_mozilla_headers(&raw)
                    }
                    None => {
                        if let Some(marks) = gmail_label_marks(&raw) {
                            seen = marks.seen;
                            flagged = marks.flagged;
                        }
                        raw
                    }
                };
                match inspect(&raw) {
                    Some((label, message_id, fields)) => candidates.push(Candidate {
                        label,
                        raw,
                        seen,
                        flagged,
                        message_id,
                        fields,
                        tags,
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
            let there_already = match (&candidate.message_id, &candidate.fields) {
                (Some(_), _) => {
                    self.is_in_folder(target_folder_id, candidate.message_id.clone())
                        .await
                }
                // Without a Message-ID a repeat import recognises the message
                // by its date, sender and subject.
                (None, Some((date, sender, subject))) => {
                    self.is_in_folder_by_fields(target_folder_id, *date, sender, subject)
                        .await
                }
                (None, None) => false,
            };
            if !seen_ids.insert(key) || there_already {
                report.already_there += 1;
                continue;
            }
            if let Some(sink) = sink {
                report.attachments_saved +=
                    save_attachments(sink, &candidate.raw, &candidate.label).await;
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
                Some((state, _)) if state == "done" => {
                    report.imported += 1;
                    if let (Some(message_id), false) =
                        (&candidate.message_id, candidate.tags.is_empty())
                    {
                        report
                            .pending_tags
                            .push((message_id.clone(), candidate.tags.clone()));
                    }
                }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_keys_are_read_from_a_folded_header() {
        let raw = b"X-Mozilla-Status: 0001\r\nX-Mozilla-Keys: $label1 family\r\n  $label4\r\nSubject: a\r\nX-Mozilla-Keys: body\r\n\r\nX-Mozilla-Keys: nope\r\n";
        assert_eq!(mozilla_keys(raw), ["$label1", "family", "$label4"]);
        assert!(mozilla_keys(b"Subject: a\n\nbody").is_empty());
        let many = format!("X-Mozilla-Keys: {}\n\n", "k ".repeat(100));
        assert_eq!(mozilla_keys(many.as_bytes()).len(), 32);
    }

    #[test]
    fn thunderbirds_marks_are_read_from_its_hex_status() {
        let read = b"X-Mozilla-Status: 0001\nSubject: a\n\nbody";
        let starred = b"Subject: a\nX-Mozilla-Status: 0005\n\nbody";
        let deleted = b"X-Mozilla-Status: 0009\nSubject: a\n\nbody";
        let unread = b"X-Mozilla-Status: 0000\nSubject: a\n\nbody";
        let none = b"Subject: a\n\nbody";
        assert_eq!(
            mozilla_marks(read),
            Some(MozillaMarks {
                seen: true,
                flagged: false,
                deleted: false
            })
        );
        assert_eq!(
            mozilla_marks(starred),
            Some(MozillaMarks {
                seen: true,
                flagged: true,
                deleted: false
            })
        );
        assert!(mozilla_marks(deleted).unwrap().deleted);
        assert!(!mozilla_marks(unread).unwrap().seen);
        assert_eq!(mozilla_marks(none), None);
        // A header in the body is not a mark.
        assert_eq!(
            mozilla_marks(b"Subject: a\n\nX-Mozilla-Status: 0001\n"),
            None
        );
        assert_eq!(mozilla_marks(b"X-Mozilla-Status: zz\n\n"), None);
    }

    #[test]
    fn thunderbirds_bookkeeping_headers_are_removed_and_nothing_else() {
        let raw = b"X-Mozilla-Status: 0001\r\nX-Mozilla-Status2: 00000000\r\nX-Mozilla-Keys: $label1\r\n  folded\r\nSubject: keep me\r\nX-Other: yes\r\n\r\nX-Mozilla-Status: 0001 in the body\r\n";
        let cleaned = String::from_utf8(without_mozilla_headers(raw)).unwrap();
        assert_eq!(
            cleaned,
            "Subject: keep me\r\nX-Other: yes\r\n\r\nX-Mozilla-Status: 0001 in the body\r\n"
        );
        // A message without them is returned as it is.
        let plain = b"Subject: a\n\nbody\n";
        assert_eq!(without_mozilla_headers(plain), plain);
    }
}
