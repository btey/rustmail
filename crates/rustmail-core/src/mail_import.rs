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
    /// The import was stopped before it was through; what was filed stays.
    pub cancelled: bool,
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

/// An Apple Mail `.emlx` file: the first line is the length of the message in
/// bytes, then the message itself, then an XML property list. The marks are
/// the `flags` integer of that list, from the lowest bit up: read, deleted,
/// answered, encrypted, flagged, recent, draft, initial, forwarded,
/// redirected (the order the `emlx` package decodes it in; I did not see
/// Apple's own description). Only read, deleted and flagged are used.
pub(crate) fn parse_emlx(bytes: &[u8]) -> std::result::Result<(Vec<u8>, MozillaMarks), String> {
    let newline = bytes
        .iter()
        .take(32)
        .position(|b| *b == b'\n')
        .ok_or("not an Apple Mail file: no length on the first line")?;
    let length: usize = std::str::from_utf8(&bytes[..newline])
        .ok()
        .and_then(|line| line.trim().parse().ok())
        .ok_or("not an Apple Mail file: the first line is not a length")?;
    let start = newline + 1;
    let end = start
        .checked_add(length)
        .filter(|end| *end <= bytes.len())
        .ok_or("the length on the first line is longer than the file")?;
    let message = bytes[start..end].to_vec();
    // The list after the message; a file without one has no marks to read.
    let plist = String::from_utf8_lossy(&bytes[end..]);
    let flags = plist
        .split_once("<key>flags</key>")
        .and_then(|(_, rest)| rest.split_once("<integer>"))
        .and_then(|(_, rest)| rest.split_once("</integer>"))
        .and_then(|(number, _)| number.trim().parse::<u64>().ok());
    let marks = match flags {
        Some(flags) => MozillaMarks {
            seen: flags & 1 != 0,
            deleted: flags & (1 << 1) != 0,
            flagged: flags & (1 << 4) != 0,
        },
        None => MozillaMarks {
            seen: true,
            deleted: false,
            flagged: false,
        },
    };
    Ok((message, marks))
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

/// Messages read before they are filed; a long mailbox is filed in steps of
/// this many, so memory holds this many messages and not the whole file.
const BATCH: usize = 500;
/// Most entries one zip archive is scanned for, and the most bytes read from
/// all of its mail entries together (a zip can inflate a thousand-fold).
const MAX_ZIP_ENTRIES: usize = 200_000;
const MAX_ZIP_TOTAL_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// Mail entries are taken out of the archive in groups of about this size.
const ZIP_GROUP_BYTES: usize = 64 * 1024 * 1024;

type ProgressCallback = std::sync::Arc<dyn Fn(&ImportReport) + Send + Sync>;

/// Lets the caller stop an import and watch it. Clones share the same switch.
#[derive(Clone, Default)]
pub struct ImportControl {
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    progress: Option<ProgressCallback>,
    batch: Option<usize>,
}

impl ImportControl {
    pub fn new() -> Self {
        Self::default()
    }

    /// Call `progress` with the totals so far after each group of messages is
    /// filed.
    #[must_use]
    pub fn with_progress(
        mut self,
        progress: impl Fn(&ImportReport) + Send + Sync + 'static,
    ) -> Self {
        self.progress = Some(std::sync::Arc::new(progress));
        self
    }

    /// File this many messages at a time instead of the usual number.
    #[must_use]
    pub fn with_batch(mut self, messages: usize) -> Self {
        self.batch = Some(messages.max(1));
        self
    }

    fn batch(&self) -> usize {
        self.batch.unwrap_or(BATCH)
    }

    /// Stop after the messages already read are filed. What was filed stays.
    pub fn cancel(&self) {
        self.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// The state of one import call.
struct Run<'a> {
    report: ImportReport,
    candidates: Vec<Candidate>,
    seen_ids: HashSet<String>,
    piece_index: usize,
    accepted: usize,
    skip: usize,
    limits: Limits,
    control: &'a ImportControl,
    target_folder_id: i64,
    account_id: i64,
    imap: Option<(crate::models::AccountConfig, String)>,
    /// A JMAP account: its configuration and the mailbox's id.
    jmap: Option<(crate::models::AccountConfig, String)>,
    /// A Gmail account: its configuration and the label of the folder (none
    /// for Archive and All Mail).
    gmail: Option<(crate::models::AccountConfig, Option<String>)>,
    sink: Option<&'a AttachmentSink>,
    stop: bool,
}

/// What was taken out of one entry: a message in memory, or an mbox spooled to
/// a temporary file (read from there one message at a time, deleted after).
enum ZipBody {
    Bytes(Vec<u8>),
    Spooled(tempfile::NamedTempFile),
}

fn is_mbox_entry(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".mbox") || lower.ends_with(".mbx")
}

/// A group of mail entries taken out of a zip archive.
struct ZipGroup {
    entries: Vec<(String, ZipBody)>,
    problems: Vec<String>,
    next: usize,
    budget: u64,
    done: bool,
}

/// Entries that can hold mail: `.eml`, `.mbox`, `.mbx`, and the files of a
/// Maildir (inside a `cur` or `new` folder).
fn is_mail_entry(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".eml")
        || lower.ends_with(".emlx")
        || lower.ends_with(".mbox")
        || lower.ends_with(".mbx")
    {
        return true;
    }
    let mut parts = lower.rsplit('/');
    parts.next();
    parts.next().is_some_and(|dir| dir == "cur" || dir == "new")
}

/// Take the mail entries from `from` on out of the archive, about
/// [`ZIP_GROUP_BYTES`] at a time. Only an mbox is written anywhere: to a
/// temporary file.
fn read_zip_group(
    path: &Path,
    from: usize,
    mut budget: u64,
) -> std::result::Result<ZipGroup, String> {
    use std::io::Read;
    let file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    let mut archive = zip::ZipArchive::new(std::io::BufReader::new(file))
        .map_err(|error| format!("not a readable zip archive ({error})"))?;
    let total = archive.len().min(MAX_ZIP_ENTRIES);
    let mut group = ZipGroup {
        entries: Vec::new(),
        problems: Vec::new(),
        next: from,
        budget,
        done: false,
    };
    let mut bytes_in_group = 0usize;
    while group.next < total {
        if bytes_in_group >= ZIP_GROUP_BYTES || group.entries.len() >= BATCH {
            return Ok(group);
        }
        let index = group.next;
        group.next += 1;
        let mut entry = match archive.by_index(index) {
            Ok(entry) => entry,
            Err(error) => {
                group
                    .problems
                    .push(format!("an entry cannot be read ({error})"));
                continue;
            }
        };
        let Ok(name) = entry.name().map(|name| name.into_owned()) else {
            continue;
        };
        if entry.is_dir() || !is_mail_entry(&name) {
            continue;
        }
        let mbox = is_mbox_entry(&name);
        // A message or loose file is read into memory; an mbox goes to a
        // temporary file, so it may be as large as the whole budget.
        if !mbox && entry.size() > MAX_FILE_BYTES as u64 {
            group.problems.push(format!("{name}: it is too large"));
            continue;
        }
        if entry.size() > budget {
            group.problems.push(
                "the archive holds more mail than one import reads; the rest was left".into(),
            );
            break;
        }
        if mbox {
            let spooled = tempfile::NamedTempFile::new().and_then(|mut file| {
                // The size in the header can be a lie: copy at most the budget.
                let copied = std::io::copy(&mut entry.by_ref().take(budget + 1), &mut file)?;
                Ok((file, copied))
            });
            match spooled {
                Ok((file, copied)) if copied <= budget => {
                    budget -= copied;
                    group.budget = budget;
                    group.entries.push((name, ZipBody::Spooled(file)));
                    // One spooled mbox per group: its file is read and removed
                    // before the next one is made.
                    return Ok(group);
                }
                Ok(_) => {
                    group
                        .problems
                        .push(format!("{name}: more mail than one import reads"));
                    group.budget = 0;
                    break;
                }
                Err(error) => {
                    group.problems.push(format!("{name}: {error}"));
                    continue;
                }
            }
        }
        let mut bytes = Vec::with_capacity((entry.size() as usize).min(ZIP_GROUP_BYTES));
        // The size in the header can be a lie: read at most the limit.
        let read = entry
            .by_ref()
            .take(MAX_FILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes);
        if let Err(error) = read {
            group.problems.push(format!("{name}: {error}"));
            continue;
        }
        if bytes.len() > MAX_FILE_BYTES {
            group.problems.push(format!("{name}: it is too large"));
            continue;
        }
        budget = budget.saturating_sub(bytes.len() as u64);
        group.budget = budget;
        bytes_in_group += bytes.len();
        group.entries.push((name, ZipBody::Bytes(bytes)));
    }
    group.done = true;
    Ok(group)
}

/// What the thread reading a tar archive hands over.
enum TarItem {
    Entry(String, ZipBody),
    Problem(String),
}

fn tar_text(field: &[u8]) -> String {
    let end = field.iter().position(|b| *b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

/// A tar number: octal text, or (for sizes over 8 GiB) base 256 with the high
/// bit set.
fn tar_number(field: &[u8]) -> Option<u64> {
    if field.first().is_some_and(|b| b & 0x80 != 0) {
        let mut value = u64::from(field[0] & 0x7f);
        for byte in &field[1..] {
            value = value.checked_mul(256)?.checked_add(u64::from(*byte))?;
        }
        return Some(value);
    }
    let text = tar_text(field);
    let text = text.trim();
    if text.is_empty() {
        return Some(0);
    }
    u64::from_str_radix(text, 8).ok()
}

/// Read a tar archive front to back and send its mail entries.
fn read_tar_blocking(
    path: &Path,
    tx: &tokio::sync::mpsc::Sender<TarItem>,
) -> std::result::Result<(), String> {
    use std::io::Read;
    fn skip(reader: &mut dyn Read, count: u64) -> std::result::Result<(), String> {
        let copied = std::io::copy(&mut reader.take(count), &mut std::io::sink())
            .map_err(|error| error.to_string())?;
        if copied == count {
            Ok(())
        } else {
            Err("the archive ends in the middle of a file".into())
        }
    }
    fn read_small(
        reader: &mut dyn Read,
        size: u64,
        limit: u64,
    ) -> std::result::Result<Vec<u8>, String> {
        let mut data = Vec::new();
        reader
            .take(size.min(limit))
            .read_to_end(&mut data)
            .map_err(|error| error.to_string())?;
        if size > limit {
            skip(reader, size - limit)?;
        }
        Ok(data)
    }

    let file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    let lower = path
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let buffered = std::io::BufReader::new(file);
    let mut reader: Box<dyn Read> = if lower.ends_with(".gz") || lower.ends_with(".tgz") {
        Box::new(flate2::read::MultiGzDecoder::new(buffered))
    } else {
        Box::new(buffered)
    };
    let reader = reader.as_mut();
    let mut budget = MAX_ZIP_TOTAL_BYTES;
    let mut entries = 0usize;
    let mut long_name: Option<String> = None;
    let mut pax_path: Option<String> = None;
    loop {
        let mut header = [0u8; 512];
        let mut filled = 0;
        while filled < 512 {
            let read = reader
                .read(&mut header[filled..])
                .map_err(|error| error.to_string())?;
            if read == 0 {
                break;
            }
            filled += read;
        }
        if filled == 0 || header.iter().all(|b| *b == 0) {
            return Ok(());
        }
        if filled < 512 {
            return Err("the archive ends in the middle of a header".into());
        }
        entries += 1;
        if entries > MAX_ZIP_ENTRIES {
            let _ = tx.blocking_send(TarItem::Problem(
                "more entries than one import reads; the rest was left".into(),
            ));
            return Ok(());
        }
        let size = tar_number(&header[124..136]).ok_or("an entry has an unreadable size")?;
        let padding = (512 - size % 512) % 512;
        let kind = header[156];
        let mut name = tar_text(&header[0..100]);
        if &header[257..262] == b"ustar" {
            let prefix = tar_text(&header[345..500]);
            if !prefix.is_empty() {
                name = format!("{prefix}/{name}");
            }
        }
        match kind {
            b'L' => {
                long_name = Some(tar_text(&read_small(reader, size, 8192)?));
                skip(reader, padding)?;
                continue;
            }
            b'x' => {
                let data = read_small(reader, size, 65_536)?;
                for record in String::from_utf8_lossy(&data).split('\n') {
                    if let Some((_, rest)) = record.split_once(' ')
                        && let Some(value) = rest.strip_prefix("path=")
                    {
                        pax_path = Some(value.to_owned());
                    }
                }
                skip(reader, padding)?;
                continue;
            }
            b'0' | 0 => {}
            _ => {
                skip(reader, size + padding)?;
                long_name = None;
                pax_path = None;
                continue;
            }
        }
        if let Some(long) = long_name.take() {
            name = long;
        }
        if let Some(pax) = pax_path.take() {
            name = pax;
        }
        if !is_mail_entry(&name) {
            skip(reader, size + padding)?;
            continue;
        }
        let mbox = is_mbox_entry(&name);
        if size > budget || (!mbox && size > MAX_FILE_BYTES as u64) {
            let _ = tx.blocking_send(TarItem::Problem(format!("{name}: it is too large")));
            skip(reader, size + padding)?;
            continue;
        }
        budget -= size;
        let body = if mbox {
            let mut spool = tempfile::NamedTempFile::new().map_err(|error| error.to_string())?;
            let copied = std::io::copy(&mut reader.take(size), &mut spool)
                .map_err(|error| error.to_string())?;
            if copied != size {
                return Err("the archive ends in the middle of a file".into());
            }
            ZipBody::Spooled(spool)
        } else {
            let data = read_small(reader, size, MAX_FILE_BYTES as u64)?;
            if data.len() as u64 != size {
                return Err("the archive ends in the middle of a file".into());
            }
            ZipBody::Bytes(data)
        };
        skip(reader, padding)?;
        if tx.blocking_send(TarItem::Entry(name, body)).is_err() {
            return Ok(());
        }
    }
}

impl Core {
    /// Import the messages in `paths` (`.eml` files, mbox files and zip
    /// archives of them) into a folder of a Local account or an IMAP account.
    /// Nothing is deleted or changed in the files.
    pub async fn import_mail_files(
        &self,
        target_folder_id: i64,
        paths: Vec<PathBuf>,
    ) -> Result<ImportReport> {
        self.import_mail_files_controlled(target_folder_id, paths, &ImportControl::default())
            .await
    }

    /// [`Core::import_mail_files`] that can be watched and stopped.
    pub async fn import_mail_files_controlled(
        &self,
        target_folder_id: i64,
        paths: Vec<PathBuf>,
        control: &ImportControl,
    ) -> Result<ImportReport> {
        self.import_files_controlled(
            target_folder_id,
            paths,
            Limits::interactive(),
            0,
            None,
            control,
        )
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
        self.import_files_controlled(
            target_folder_id,
            paths,
            limits,
            skip,
            sink,
            &ImportControl::default(),
        )
        .await
    }

    pub(crate) async fn import_files_controlled(
        &self,
        target_folder_id: i64,
        paths: Vec<PathBuf>,
        limits: Limits,
        skip: usize,
        sink: Option<&AttachmentSink>,
        control: &ImportControl,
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
        let (account_id, is_local, has_folder, imap, jmap, gmail) = self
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
                // A JMAP account takes mail by upload and `Email/import` into
                // a mailbox that can be selected, other than the Inbox.
                let jmap = (config.mail_protocol == MailProtocol::Jmap
                    && folder.selectable
                    && folder.role.as_deref() != Some("inbox"))
                .then(|| folder.jmap_id.clone())
                .flatten()
                .map(|id| (config.clone(), id));
                // A Gmail account takes mail through `messages.import`, into
                // the label of the folder (Archive and All Mail have none).
                let gmail = (config.provider == crate::models::Provider::Gmail
                    && folder.selectable
                    && folder.role.as_deref() != Some("inbox"))
                .then(|| {
                    let label: Option<String> = conn
                        .query_row(
                            "SELECT provider_id FROM gmail_labels
                             WHERE account_id = ?1 AND folder_id = ?2",
                            params![config.id, folder.id],
                            |row| row.get(0),
                        )
                        .ok();
                    (config.clone(), label)
                });
                Ok((
                    config.id,
                    config.mail_protocol == MailProtocol::Local,
                    has_folder,
                    imap,
                    jmap,
                    gmail,
                ))
            })
            .await?;
        if !is_local && imap.is_none() && jmap.is_none() && gmail.is_none() {
            return Err(CoreError::Other(
                "mail can be imported into the folders of a Local folders account, or into \
                 a folder of an IMAP, JMAP or Gmail account other than its Inbox"
                    .into(),
            ));
        }
        if is_local && !has_folder {
            return Err(CoreError::Other(
                "that folder cannot receive mail (it only holds other folders)".into(),
            ));
        }

        let mut run = Run {
            report: ImportReport::default(),
            candidates: Vec::new(),
            seen_ids: HashSet::new(),
            piece_index: 0,
            accepted: 0,
            skip,
            limits,
            control,
            target_folder_id,
            account_id,
            imap,
            jmap,
            gmail,
            sink,
            stop: false,
        };
        for path in &paths {
            if run.stop {
                break;
            }
            self.read_import_path(&mut run, path).await?;
        }
        self.flush_import(&mut run).await?;
        Ok(run.report)
    }

    /// Read one file the person picked and feed its messages to the import.
    async fn read_import_path(&self, run: &mut Run<'_>, path: &Path) -> Result<()> {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt};
        let file = name_of(path);
        // Apple Mail's "Export Mailbox…" writes a folder named `Name.mbox`
        // with the mailbox in a file called `mbox` inside it (a Mac shows it as
        // one file, so it can be picked as one). Only that file is read, and
        // never through a link.
        if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("mbox"))
            && tokio::fs::symlink_metadata(path)
                .await
                .is_ok_and(|meta| meta.is_dir())
        {
            let inner = path.join("mbox");
            let is_file = tokio::fs::symlink_metadata(&inner)
                .await
                .is_ok_and(|meta| meta.is_file());
            if !is_file {
                run.report
                    .skipped
                    .push(format!("{file}: a folder without an `mbox` file inside"));
                return Ok(());
            }
            return Box::pin(self.read_import_path(run, &inner)).await;
        }
        let extension = path
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if extension == "zip" {
            return self.read_import_zip(run, path, &file).await;
        }
        let lower_name = file.to_ascii_lowercase();
        if lower_name.ends_with(".tar")
            || lower_name.ends_with(".tar.gz")
            || lower_name.ends_with(".tgz")
        {
            return self.read_import_tar(run, path, &file).await;
        }
        let opened = match tokio::fs::File::open(path).await {
            Ok(opened) => opened,
            Err(error) => {
                run.report
                    .skipped
                    .push(format!("{file}: mail file: {error}"));
                return Ok(());
            }
        };
        let size = opened.metadata().await.map(|m| m.len()).unwrap_or(0);
        let mut reader = tokio::io::BufReader::new(opened);
        let head_is_from = match reader.fill_buf().await {
            Ok(head) => head.starts_with(b"From "),
            Err(error) => {
                run.report
                    .skipped
                    .push(format!("{file}: mail file: {error}"));
                return Ok(());
            }
        };
        let mbox = match extension.as_str() {
            "eml" => false,
            "mbox" | "mbx" => true,
            _ => head_is_from,
        };
        if mbox {
            return self.read_import_mbox(run, reader, &file).await;
        }
        // A single message. A file named like a Maildir file carries its marks
        // in the name.
        if size > MAX_MESSAGE_BYTES as u64 {
            run.report
                .skipped
                .push(format!("{file}: a message is too large"));
            return Ok(());
        }
        let mut bytes = Vec::with_capacity(size as usize);
        if let Err(error) = reader
            .take(MAX_MESSAGE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .await
        {
            run.report
                .skipped
                .push(format!("{file}: mail file: {error}"));
            return Ok(());
        }
        self.take_single(run, &file, &file, bytes).await
    }

    /// One message of a file named `name` (the name may carry Maildir marks).
    async fn take_single(
        &self,
        run: &mut Run<'_>,
        file: &str,
        name: &str,
        bytes: Vec<u8>,
    ) -> Result<()> {
        let base = name.rsplit('/').next().unwrap_or(name);
        // An Apple Mail file: the message is inside it, with its marks.
        if base.to_ascii_lowercase().ends_with(".emlx") {
            if base.to_ascii_lowercase().ends_with(".partial.emlx") {
                run.report.skipped.push(format!(
                    "{file}: Apple Mail kept only the headers of this message in this file"
                ));
                return Ok(());
            }
            return match parse_emlx(&bytes) {
                Ok((message, marks)) => {
                    if marks.deleted {
                        run.report.expunged += 1;
                        return Ok(());
                    }
                    self.take_piece(run, file, message, marks.seen, marks.flagged)
                        .await
                }
                Err(why) => {
                    run.report.skipped.push(format!("{file}: {why}"));
                    Ok(())
                }
            };
        }
        let marks = maildir_name_marks(base);
        if marks.as_ref().is_some_and(|m| m.deleted) {
            run.report.expunged += 1;
            return Ok(());
        }
        let seen = marks.as_ref().is_none_or(|m| m.seen);
        let flagged = marks.is_some_and(|m| m.flagged);
        self.take_piece(run, file, bytes, seen, flagged).await
    }

    /// Read the messages of an mbox one at a time.
    async fn read_import_mbox<R: tokio::io::AsyncBufRead + Unpin>(
        &self,
        run: &mut Run<'_>,
        reader: R,
        file: &str,
    ) -> Result<()> {
        let mut splitter = mbox::Splitter::new(reader);
        let mut found = 0usize;
        loop {
            if run.stop {
                return Ok(());
            }
            match splitter.next().await {
                Err(error) => {
                    run.report.skipped.push(format!("{file}: {error}"));
                    return Ok(());
                }
                Ok(None) => break,
                Ok(Some(streamed)) => {
                    if streamed.too_large {
                        found += 1;
                        run.report
                            .skipped
                            .push(format!("{file}: a message is too large"));
                        continue;
                    }
                    let Some(message) = streamed.message else {
                        continue;
                    };
                    // A message that mutt or Dovecot marked deleted
                    // (`X-Status: D`) is still in the file until it is
                    // compacted: not brought along.
                    if message.flags.deleted {
                        run.report.expunged += 1;
                        continue;
                    }
                    found += 1;
                    self.take_piece(
                        run,
                        file,
                        message.raw,
                        message.flags.seen,
                        message.flags.flagged,
                    )
                    .await?;
                }
            }
        }
        if found == 0 {
            run.report
                .skipped
                .push(format!("{file}: it holds no messages"));
        }
        Ok(())
    }

    /// Read the mail files inside a zip archive (a Google Takeout download, a
    /// zipped Maildir or a folder of `.eml` files).
    async fn read_import_zip(&self, run: &mut Run<'_>, path: &Path, zip_name: &str) -> Result<()> {
        let mut next = 0usize;
        let mut budget = MAX_ZIP_TOTAL_BYTES;
        let mut any = false;
        loop {
            if run.stop {
                return Ok(());
            }
            let from = next;
            let owned = path.to_owned();
            let group = tokio::task::spawn_blocking(move || read_zip_group(&owned, from, budget))
                .await
                .map_err(|error| CoreError::Other(format!("{zip_name}: {error}")))?;
            let group = match group {
                Ok(group) => group,
                Err(error) => {
                    run.report.skipped.push(format!("{zip_name}: {error}"));
                    return Ok(());
                }
            };
            for problem in group.problems {
                run.report.skipped.push(format!("{zip_name}: {problem}"));
            }
            next = group.next;
            budget = group.budget;
            for (name, body) in group.entries {
                if run.stop {
                    return Ok(());
                }
                any = true;
                self.take_archive_entry(run, zip_name, &name, body).await?;
            }
            if group.done {
                break;
            }
        }
        if !any {
            run.report
                .skipped
                .push(format!("{zip_name}: it holds no mail files"));
        }
        Ok(())
    }

    /// One mail entry taken out of an archive.
    async fn take_archive_entry(
        &self,
        run: &mut Run<'_>,
        archive: &str,
        name: &str,
        body: ZipBody,
    ) -> Result<()> {
        let label = format!("{archive}: {name}");
        match body {
            ZipBody::Spooled(file) => {
                match tokio::fs::File::open(file.path()).await {
                    Ok(opened) => {
                        self.read_import_mbox(run, tokio::io::BufReader::new(opened), &label)
                            .await?;
                    }
                    Err(error) => run.report.skipped.push(format!("{label}: {error}")),
                }
                // `file` is deleted here.
            }
            ZipBody::Bytes(bytes) => self.take_single(run, &label, name, bytes).await?,
        }
        Ok(())
    }

    /// Read the mail files inside a tar archive (`.tar`, `.tar.gz`, `.tgz`:
    /// Google Takeout also comes as `.tgz`). The archive is read once, front
    /// to back, on a thread of its own; an mbox is spooled to a temporary file.
    async fn read_import_tar(&self, run: &mut Run<'_>, path: &Path, tar_name: &str) -> Result<()> {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<TarItem>(1);
        let owned = path.to_owned();
        let worker = tokio::task::spawn_blocking(move || read_tar_blocking(&owned, &tx));
        let mut any = false;
        while let Some(item) = rx.recv().await {
            if run.stop {
                break;
            }
            match item {
                TarItem::Problem(problem) => {
                    run.report.skipped.push(format!("{tar_name}: {problem}"));
                }
                TarItem::Entry(name, body) => {
                    any = true;
                    self.take_archive_entry(run, tar_name, &name, body).await?;
                }
            }
        }
        // The sender stops when nobody receives any more.
        drop(rx);
        if let Ok(Err(error)) = worker.await {
            run.report.skipped.push(format!("{tar_name}: {error}"));
        }
        if !any && !run.stop {
            run.report
                .skipped
                .push(format!("{tar_name}: it holds no mail files"));
        }
        Ok(())
    }

    /// One message: its marks, whether it is a message at all, and a place in
    /// the batch that is filed when it is full.
    async fn take_piece(
        &self,
        run: &mut Run<'_>,
        file: &str,
        raw: Vec<u8>,
        mut seen: bool,
        mut flagged: bool,
    ) -> Result<()> {
        if run.control.cancelled() {
            run.report.cancelled = true;
            run.stop = true;
            return Ok(());
        }
        if run.piece_index < run.skip {
            run.piece_index += 1;
            return Ok(());
        }
        if run.accepted >= run.limits.messages {
            run.report.over_limit = true;
            run.stop = true;
            return Ok(());
        }
        run.piece_index += 1;
        run.report.consumed += 1;
        if raw.len() > MAX_MESSAGE_BYTES {
            run.report
                .skipped
                .push(format!("{file}: a message is too large"));
            return Ok(());
        }
        // Thunderbird's own marks win over the generic ones, and a message it
        // marked deleted is not brought along.
        let tags = mozilla_keys(&raw);
        let raw = match mozilla_marks(&raw) {
            Some(marks) => {
                if marks.deleted {
                    run.report.expunged += 1;
                    return Ok(());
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
            Some((label, message_id, fields)) => {
                run.accepted += 1;
                run.candidates.push(Candidate {
                    label,
                    raw,
                    seen,
                    flagged,
                    message_id,
                    fields,
                    tags,
                });
            }
            None => {
                run.report
                    .skipped
                    .push(format!("{file}: not a mail message"));
                return Ok(());
            }
        }
        if run.candidates.len() >= run.control.batch() {
            self.flush_import(run).await?;
        }
        Ok(())
    }

    /// File the messages read so far: stage what is new, queue it for the
    /// account's worker (or append it to the IMAP folder) and wait for it.
    async fn flush_import(&self, run: &mut Run<'_>) -> Result<()> {
        let candidates = std::mem::take(&mut run.candidates);
        if candidates.is_empty() {
            return Ok(());
        }
        let target_folder_id = run.target_folder_id;
        let account_id = run.account_id;
        // The same Message-ID twice (in one file or two, or already in the
        // folder) is filed once.
        let mut staged: Vec<(Candidate, PathBuf)> = Vec::new();
        let mut to_append: Vec<Candidate> = Vec::new();
        for candidate in candidates {
            // A message without a Message-ID is told apart by its content, so
            // the same one in two files is filed once.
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
            if !run.seen_ids.insert(key) || there_already {
                run.report.already_there += 1;
                continue;
            }
            if let Some(sink) = run.sink {
                run.report.attachments_saved +=
                    save_attachments(sink, &candidate.raw, &candidate.label).await;
            }
            if run.imap.is_some() || run.jmap.is_some() || run.gmail.is_some() {
                to_append.push(candidate);
                continue;
            }
            match self.stage_message(&candidate.raw).await {
                Ok(path) => staged.push((candidate, path)),
                Err(error) => run
                    .report
                    .skipped
                    .push(format!("{}: {error}", candidate.label)),
            }
        }
        if let Some((config, folder_name)) = run.imap.clone() {
            if !to_append.is_empty() {
                // One connection for the group; a message is on the server
                // when APPEND is answered, and shows in the list after the
                // next check for mail.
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
                        Ok(()) => run.report.imported += 1,
                        Err(error) => run
                            .report
                            .skipped
                            .push(format!("{}: {error}", candidate.label)),
                    }
                }
                crate::imap::logout(session).await;
            }
            self.report_import_progress(run);
            return Ok(());
        }
        if let Some((config, label)) = run.gmail.clone() {
            let ctx = self.sync_ctx();
            for candidate in to_append {
                match crate::sync::gmail::import_message(
                    &ctx,
                    &config,
                    label.as_deref(),
                    &candidate.raw,
                    candidate.seen,
                    candidate.flagged,
                )
                .await
                {
                    Ok(()) => run.report.imported += 1,
                    Err(error) => run
                        .report
                        .skipped
                        .push(format!("{}: {error}", candidate.label)),
                }
            }
            let _ = self.sync_now(Some(account_id)).await;
            self.report_import_progress(run);
            return Ok(());
        }
        if let Some((config, mailbox_id)) = run.jmap.clone() {
            if !to_append.is_empty() {
                let secret = crate::accounts::secrets::load_async(
                    self.credentials.clone(),
                    config.id,
                    crate::accounts::secrets::Slot::Password,
                )
                .await?;
                let connected = crate::jmap::client::connect(&config, &secret).await?;
                for candidate in to_append {
                    match crate::jmap::import::import_raw(
                        &connected,
                        &mailbox_id,
                        candidate.raw.clone(),
                        candidate.seen,
                        candidate.flagged,
                    )
                    .await
                    {
                        Ok(()) => run.report.imported += 1,
                        Err(error) => run
                            .report
                            .skipped
                            .push(format!("{}: {error}", candidate.label)),
                    }
                }
                let _ = self.sync_now(Some(account_id)).await;
            }
            self.report_import_progress(run);
            return Ok(());
        }
        if staged.is_empty() {
            self.report_import_progress(run);
            return Ok(());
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
                    run.report.imported += 1;
                    if let (Some(message_id), false) =
                        (&candidate.message_id, candidate.tags.is_empty())
                    {
                        run.report
                            .pending_tags
                            .push((message_id.clone(), candidate.tags.clone()));
                    }
                }
                Some((state, error)) if state == "failed" || state == "cancelled" => {
                    run.report.skipped.push(format!(
                        "{}: {}",
                        candidate.label,
                        error
                            .clone()
                            .unwrap_or_else(|| "it could not be filed".into())
                    ));
                }
                _ => run.report.waiting += 1,
            }
        }
        self.report_import_progress(run);
        Ok(())
    }

    fn report_import_progress(&self, run: &Run<'_>) {
        if let Some(progress) = &run.control.progress {
            progress(&run.report);
        }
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

#[cfg(test)]
mod emlx_tests {
    use super::*;

    fn file(message: &str, flags: Option<u64>) -> Vec<u8> {
        let mut out = format!("{}\n{message}", message.len()).into_bytes();
        if let Some(flags) = flags {
            out.extend_from_slice(
                format!("<?xml version=\"1.0\"?>\n<plist><dict><key>flags</key><integer>{flags}</integer></dict></plist>\n").as_bytes(),
            );
        }
        out
    }

    #[test]
    fn the_message_and_its_marks_come_out_of_an_emlx_file() {
        let (message, marks) =
            parse_emlx(&file("Subject: hi\r\n\r\nbody\r\n", Some(1 | 16))).unwrap();
        assert_eq!(message, b"Subject: hi\r\n\r\nbody\r\n");
        assert!(marks.seen && marks.flagged && !marks.deleted);
        let (_, marks) = parse_emlx(&file("Subject: x\r\n\r\n", Some(2))).unwrap();
        assert!(marks.deleted && !marks.seen);
        // Unread: no read bit. No list at all: read, as an .eml is.
        assert!(!parse_emlx(&file("a: b\r\n\r\n", Some(0))).unwrap().1.seen);
        assert!(parse_emlx(&file("a: b\r\n\r\n", None)).unwrap().1.seen);
    }

    #[test]
    fn a_bad_length_or_a_foreign_file_is_refused_and_never_panics() {
        for bytes in [
            &b""[..],
            b"hello",
            b"12\nshort",
            b"99999999999999999999\nx",
            b"-1\nx",
            b"\n",
            b"3\nabc",
        ] {
            let _ = parse_emlx(bytes);
        }
        assert!(parse_emlx(b"hello").is_err());
        assert!(parse_emlx(b"12\nshort").is_err());
        assert_eq!(parse_emlx(b"3\nabc").unwrap().0, b"abc");
    }
}
