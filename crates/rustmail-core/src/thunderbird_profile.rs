//! Importing the mail of a whole Thunderbird profile into a Local folders
//! account, keeping the folder tree.
//!
//! A profile keeps its mail in `Mail/<account>/` (local folders and POP3
//! accounts) and `ImapMail/<account>/` (the offline copy of IMAP accounts):
//! one mbox file per folder (`Inbox`), the folders below it in `Inbox.sbd/`,
//! and a `.msf` summary file beside each mbox that is only an index and is
//! left alone. Thunderbird can also store a folder as a Maildir (a directory
//! with `cur` and `new`), which is read too. Folder names of IMAP accounts
//! are written in IMAP's modified UTF-7 (`Entw&APw-rfe`) and are decoded.
//!
//! Nothing in the profile is changed or followed through a link; the files are
//! only read. Messages Thunderbird marked deleted are not brought over; read
//! and starred marks are kept (see `mail_import::mozilla_marks`). Tags
//! (`X-Mozilla-Keys`) become labels with the tag's name and colour, and the
//! address books (`abook.sqlite`) become saved contacts (`thunderbird_contacts`). What is not
//! imported: accounts and passwords (the account form's "Import from
//! Thunderbird…" reads `prefs.js`), filters, and mail
//! that an IMAP account never stored offline.

use crate::Core;
use crate::error::{CoreError, Result};
use crate::mail_import::{AttachmentSink, Limits};
use crate::models::MailProtocol;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Folders one profile may have, and how deep they may nest.
const MAX_FOLDERS: usize = 5_000;
const MAX_DEPTH: usize = 12;
/// Messages one pass takes from an mbox (larger mailboxes take several).
const PASS_MESSAGES: usize = 5_000;
/// Files one pass takes from a Maildir folder.
const MAILDIR_CHUNK: usize = 500;
/// Entries of `skipped` kept in a report.
const MAX_REPORTED: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FolderSource {
    Mbox(PathBuf),
    Maildir(PathBuf),
}

/// One folder of a Thunderbird account store. `source` is `None` for a folder
/// that only holds other folders (or is empty).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileFolder {
    pub path: Vec<String>,
    pub source: Option<FolderSource>,
}

/// One account store of a profile (`Mail/<name>` or `ImapMail/<name>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileStore {
    pub name: String,
    pub folders: Vec<ProfileFolder>,
}

/// IMAP modified UTF-7 (`&AOk-` is "é", `&-` is "&"); a name that is not
/// valid modified UTF-7 is returned as it is.
pub fn decode_folder_name(name: &str) -> String {
    if !name.contains('&') {
        return name.to_owned();
    }
    let mut out = String::new();
    let mut rest = name;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let Some(end) = after.find('-') else {
            return name.to_owned();
        };
        let chunk = &after[..end];
        if chunk.is_empty() {
            out.push('&');
        } else if let Some(text) = decode_utf7_chunk(chunk) {
            out.push_str(&text);
        } else {
            return name.to_owned();
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

fn decode_utf7_chunk(chunk: &str) -> Option<String> {
    use base64::Engine;
    let standard = chunk.replace(',', "/");
    let bytes = base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(standard.trim_end_matches('='))
        .ok()?;
    if bytes.len() % 2 != 0 {
        return None;
    }
    let units: Vec<u16> = bytes
        .chunks(2)
        .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
        .collect();
    String::from_utf16(&units).ok()
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

fn lossy_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn sorted_entries(dir: &Path) -> Vec<(String, PathBuf)> {
    let mut entries: Vec<(String, PathBuf)> = std::fs::read_dir(dir)
        .map(|read| {
            read.filter_map(|entry| entry.ok())
                .map(|entry| {
                    (
                        entry.file_name().to_string_lossy().into_owned(),
                        entry.path(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    entries.sort();
    entries
}

/// Whether the file starts like an mbox (`From `).
fn starts_like_mbox(path: &Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; 5];
    std::fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut head))
        .is_ok()
        && &head == b"From "
}

/// The account stores of a profile and the folders of each. `profile` may be
/// the profile folder (with `Mail` and `ImapMail` inside), one of those two,
/// or a single account store. Links are never followed.
pub fn scan_profile(profile: &Path) -> Vec<ProfileStore> {
    let mut budget = MAX_FOLDERS;
    let mut roots: Vec<PathBuf> = ["Mail", "ImapMail"]
        .iter()
        .map(|name| profile.join(name))
        .filter(|path| is_real_dir(path))
        .collect();
    let mut stores = Vec::new();
    if roots.is_empty() {
        let name = lossy_name(profile);
        if name == "Mail" || name == "ImapMail" {
            roots.push(profile.to_path_buf());
        } else if is_real_dir(profile) {
            // The person chose one account store itself.
            let store = scan_store(profile, &mut budget);
            if !store.folders.is_empty() {
                stores.push(store);
            }
            return stores;
        }
    }
    for root in roots {
        for (_, path) in sorted_entries(&root) {
            if is_real_dir(&path) {
                let store = scan_store(&path, &mut budget);
                if !store.folders.is_empty() {
                    stores.push(store);
                }
            }
        }
    }
    stores
}

fn scan_store(dir: &Path, budget: &mut usize) -> ProfileStore {
    let mut folders = Vec::new();
    scan_dir(dir, &[], 0, &mut folders, budget);
    ProfileStore {
        name: decode_folder_name(&lossy_name(dir)),
        folders,
    }
}

fn scan_dir(
    dir: &Path,
    prefix: &[String],
    depth: usize,
    out: &mut Vec<ProfileFolder>,
    budget: &mut usize,
) {
    if depth > MAX_DEPTH {
        return;
    }
    let entries = sorted_entries(dir);
    let mut named: HashSet<String> = HashSet::new();
    for (name, path) in &entries {
        if *budget == 0 {
            return;
        }
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            continue;
        };
        if meta.file_type().is_symlink() || name.starts_with('.') || name.ends_with(".sbd") {
            continue;
        }
        let source = if meta.is_file() {
            if starts_like_mbox(path) {
                Some(FolderSource::Mbox(path.clone()))
            } else if meta.len() == 0 && !name.contains('.') {
                None
            } else {
                continue;
            }
        } else if meta.is_dir()
            && (is_real_dir(&path.join("cur")) || is_real_dir(&path.join("new")))
        {
            Some(FolderSource::Maildir(path.clone()))
        } else {
            continue;
        };
        *budget -= 1;
        let mut folder_path = prefix.to_vec();
        folder_path.push(decode_folder_name(name));
        out.push(ProfileFolder {
            path: folder_path.clone(),
            source,
        });
        named.insert(name.clone());
        let below = dir.join(format!("{name}.sbd"));
        if is_real_dir(&below) {
            scan_dir(&below, &folder_path, depth + 1, out, budget);
        }
    }
    // A `.sbd` folder with no mbox of its own: a folder that only holds others.
    for (name, path) in &entries {
        let Some(stem) = name.strip_suffix(".sbd") else {
            continue;
        };
        if named.contains(stem) || !is_real_dir(path) || *budget == 0 {
            continue;
        }
        *budget -= 1;
        let mut folder_path = prefix.to_vec();
        folder_path.push(decode_folder_name(stem));
        out.push(ProfileFolder {
            path: folder_path.clone(),
            source: None,
        });
        scan_dir(path, &folder_path, depth + 1, out, budget);
    }
}

/// A folder name that is one safe path component.
fn clean_name(name: &str, dots_ok: bool) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if (!dots_ok && c == '.')
                || matches!(
                    c,
                    '/' | '\\' | '\0' | ':' | '<' | '>' | '"' | '|' | '?' | '*'
                )
                || c.is_control()
            {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim().chars().take(200).collect::<String>();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "_".into()
    } else {
        trimmed
    }
}

/// What the person asked for besides the mail.
#[derive(Debug, Clone, Default)]
pub struct ProfileImportOptions {
    /// Also write every attachment as a file below this folder, in
    /// `<account>/<folder>/<date> <subject> [<id>]/<file name>`.
    pub attachments_dir: Option<PathBuf>,
    /// Set to true to stop: the import ends after the folder or chunk it is
    /// filing, and what was filed stays (a repeat import continues).
    pub cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
}

impl ProfileImportOptions {
    fn cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
    }
}

/// What a profile import did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProfileImportReport {
    pub stores: usize,
    pub folders: usize,
    pub imported: usize,
    pub already_there: usize,
    /// Messages Thunderbird had marked deleted.
    pub expunged: usize,
    pub attachments_saved: usize,
    /// Contacts added from the profile's address books.
    pub contacts: usize,
    /// Filter rules added from the profile's `msgFilterRules.dat` files.
    pub filters: usize,
    /// Saved searches added from the profile's `virtualFolders.dat`.
    pub searches: usize,
    /// Messages that got Thunderbird tags as labels.
    pub tagged: usize,
    /// Tag keys waiting to become labels (filled per folder, then emptied).
    pub(crate) pending_tags: Vec<(String, Vec<String>)>,
    /// The person stopped the import before it ended.
    pub cancelled: bool,
    /// Messages still being filed when the wait ended.
    pub waiting: usize,
    /// Folders or messages that could not be imported (the first ones).
    pub skipped: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ProfileProgress {
    /// The folder being read, `Account/Folder`.
    pub folder: String,
    pub done: usize,
    pub total: usize,
}

pub type ProgressFn = Arc<dyn Fn(ProfileProgress) + Send + Sync>;

fn note(report: &mut ProfileImportReport, text: String) {
    if report.skipped.len() < MAX_REPORTED {
        report.skipped.push(text);
    }
}

fn maildir_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for sub in ["cur", "new"] {
        let folder = dir.join(sub);
        if !is_real_dir(&folder) {
            continue;
        }
        for (_, path) in sorted_entries(&folder) {
            if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file()) {
                files.push(path);
            }
        }
    }
    files
}

impl Core {
    /// Import the mail of a Thunderbird profile into the Local folders
    /// account `account_id`: one folder per Thunderbird account, with its
    /// folders below it. Repeating the import files nothing twice.
    pub async fn import_thunderbird_profile(
        &self,
        profile: PathBuf,
        account_id: i64,
        options: ProfileImportOptions,
        progress: Option<ProgressFn>,
    ) -> Result<ProfileImportReport> {
        let config = self
            .db
            .read(move |conn| crate::db::repo::accounts::get_config(conn, account_id))
            .await?
            .ok_or_else(|| CoreError::NotFound("account".into()))?;
        if config.mail_protocol != MailProtocol::Local {
            return Err(CoreError::Other(
                "a Thunderbird profile can only be imported into a Local folders account".into(),
            ));
        }
        let prefs_path = profile.join("prefs.js");
        let book_profile = profile.clone();
        let filter_profile = profile.clone();
        let search_profile = profile.clone();
        let stores = tokio::task::spawn_blocking(move || scan_profile(&profile))
            .await
            .map_err(|error| CoreError::Other(error.to_string()))?;
        if stores.is_empty() {
            return Err(CoreError::Other(
                "no Thunderbird mail folders were found there; choose the profile folder (it holds \
                 Mail and ImapMail)"
                    .into(),
            ));
        }

        // Every folder with its full, cleaned path (`Account/Folder/Sub`).
        // A Maildir keeps a folder's path in a directory name with dots, so a
        // dot in a name cannot be kept there.
        let dots_ok =
            config.settings.connection.local_format != crate::models::LocalFormat::Maildir;
        let mut wanted: Vec<(Vec<String>, Option<FolderSource>)> = Vec::new();
        for store in &stores {
            let account = clean_name(&store.name, dots_ok);
            wanted.push((vec![account.clone()], None));
            for folder in &store.folders {
                let mut path = vec![account.clone()];
                path.extend(folder.path.iter().map(|part| clean_name(part, dots_ok)));
                wanted.push((path, folder.source.clone()));
            }
        }
        let mut report = ProfileImportReport {
            stores: stores.len(),
            folders: wanted.len(),
            ..Default::default()
        };

        // A Maildir root has to be a Maildir before folders can be made in it.
        if !dots_ok {
            let root = PathBuf::from(config.settings.connection.local_path.trim());
            tokio::task::spawn_blocking(move || crate::local::maildir::ensure_maildir(&root))
                .await
                .map_err(|error| CoreError::Other(error.to_string()))?
                .map_err(|error| {
                    CoreError::Other(format!("the mail folder cannot be prepared: {error}"))
                })?;
        }
        // A new account's root becomes a mail store at its first check.
        for _ in 0..2 {
            let _ = self.sync_now(Some(account_id)).await;
        }
        let mut ids = self.local_folder_ids(account_id).await?;
        let deepest = wanted.iter().map(|(path, _)| path.len()).max().unwrap_or(0);
        for depth in 1..=deepest {
            let mut created = false;
            let mut seen: HashSet<String> = HashSet::new();
            for (path, _) in &wanted {
                // Every level of a path, so a folder that only holds others
                // exists too.
                if path.len() < depth {
                    continue;
                }
                let level = &path[..depth];
                let key = level.join("/");
                if ids.contains_key(&key) || !seen.insert(key.clone()) {
                    continue;
                }
                let parent = if depth == 1 {
                    None
                } else {
                    match ids.get(&level[..depth - 1].join("/")) {
                        Some(id) => Some(*id),
                        None => continue,
                    }
                };
                match self
                    .create_folder(account_id, parent, level[depth - 1].clone())
                    .await
                {
                    Ok(()) => created = true,
                    Err(error) => note(&mut report, format!("{key}: {error}")),
                }
            }
            if created {
                for _ in 0..2 {
                    let _ = self.sync_now(Some(account_id)).await;
                }
                ids = self.local_folder_ids(account_id).await?;
            }
        }

        // The profile's tag names; the default ones are there without it.
        let tag_defs = {
            let text = crate::file_io::read(&prefs_path, 4 * 1024 * 1024, "prefs.js")
                .await
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_default();
            crate::thunderbird::tag_definitions(&text)
        };
        let mut label_ids: HashMap<String, i64> = HashMap::new();
        let total = wanted.iter().filter(|(_, source)| source.is_some()).count();
        let mut done = 0usize;
        for (path, source) in &wanted {
            let Some(source) = source else {
                continue;
            };
            if options.cancelled() {
                report.cancelled = true;
                break;
            }
            done += 1;
            let name = path.join("/");
            if let Some(progress) = &progress {
                progress(ProfileProgress {
                    folder: name.clone(),
                    done,
                    total,
                });
            }
            let Some(folder_id) = ids.get(&name).copied() else {
                note(
                    &mut report,
                    format!("{name}: the folder could not be created"),
                );
                continue;
            };
            let sink = options.attachments_dir.as_ref().map(|dir| {
                let mut root = dir.clone();
                root.extend(path.iter());
                AttachmentSink { root }
            });
            self.import_one_folder(
                folder_id,
                &name,
                source,
                sink.as_ref(),
                &options,
                &mut report,
            )
            .await;
            let pending = std::mem::take(&mut report.pending_tags);
            if !pending.is_empty() {
                match self
                    .apply_tags(folder_id, pending, &tag_defs, &mut label_ids)
                    .await
                {
                    Ok(count) => report.tagged += count,
                    Err(error) => note(&mut report, format!("{name}: tags: {error}")),
                }
            }
        }
        if !report.cancelled {
            // The address books of the profile become saved contacts.
            match self.import_thunderbird_contacts(book_profile).await {
                Ok(summary) => report.contacts = summary.added,
                Err(error) => note(&mut report, format!("address book: {error}")),
            }
            // Its message filters, as far as they can be expressed.
            match self.import_thunderbird_filters(filter_profile).await {
                Ok((added, left_out)) => {
                    report.filters = added;
                    for why in left_out {
                        note(&mut report, format!("filter {why}"));
                    }
                }
                Err(error) => note(&mut report, format!("filters: {error}")),
            }
            // Its saved searches ("smart folders"), as far as they can be said here.
            match self.import_thunderbird_searches(search_profile).await {
                Ok((added, left_out)) => {
                    report.searches = added;
                    for why in left_out {
                        note(&mut report, format!("saved search {why}"));
                    }
                }
                Err(error) => note(&mut report, format!("saved searches: {error}")),
            }
        }
        Ok(report)
    }

    /// Gives the filed messages their Thunderbird tags as labels: a label of
    /// the same name is reused, otherwise a local one is made. Keys the
    /// profile does not name (Thunderbird's own bookkeeping such as
    /// `$forwarded` or `junk`) are left out. Returns the messages tagged.
    async fn apply_tags(
        &self,
        folder_id: i64,
        pending: Vec<(String, Vec<String>)>,
        defs: &HashMap<String, (String, String)>,
        label_ids: &mut HashMap<String, i64>,
    ) -> Result<usize> {
        let mut by_label: HashMap<i64, Vec<i64>> = HashMap::new();
        let mut tagged: HashSet<i64> = HashSet::new();
        for (message_id, keys) in pending {
            let wanted: Vec<&(String, String)> =
                keys.iter().filter_map(|key| defs.get(key)).collect();
            if wanted.is_empty() {
                continue;
            }
            let lookup = message_id.clone();
            let Some(row) = self
                .db
                .read(move |conn| {
                    Ok(conn
                        .query_row(
                            "SELECT id FROM messages WHERE folder_id = ?1 AND message_id = ?2 LIMIT 1",
                            rusqlite::params![folder_id, lookup],
                            |row| row.get::<_, i64>(0),
                        )
                        .ok())
                })
                .await?
            else {
                continue;
            };
            for (name, color) in wanted {
                let key = name.to_lowercase();
                let label = match label_ids.get(&key) {
                    Some(id) => *id,
                    None => {
                        let existing = self.list_labels().await?;
                        let id = match existing.iter().find(|l| {
                            l.owner_account_id.is_none()
                                && !l.is_auto
                                && l.name.to_lowercase() == key
                        }) {
                            Some(label) => label.id,
                            None => {
                                self.save_label(
                                    None,
                                    name.clone(),
                                    color.clone(),
                                    existing.len() as i64,
                                    None,
                                )
                                .await?
                                .id
                            }
                        };
                        label_ids.insert(key, id);
                        id
                    }
                };
                by_label.entry(label).or_default().push(row);
                tagged.insert(row);
            }
        }
        for (label_id, ids) in by_label {
            self.perform_message_action(
                crate::models::ActionKind::AddLabel,
                ids,
                Some(crate::models::ActionParams {
                    wake_at: None,
                    target_folder_id: None,
                    label_id: Some(label_id),
                }),
            )
            .await?;
        }
        Ok(tagged.len())
    }

    /// `Account/Folder` paths of the account's folders and their ids.
    async fn local_folder_ids(&self, account_id: i64) -> Result<HashMap<String, i64>> {
        self.db
            .read(move |conn| {
                let mut statement =
                    conn.prepare("SELECT imap_name, id FROM folders WHERE account_id = ?1")?;
                let rows = statement
                    .query_map([account_id], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows.into_iter().collect())
            })
            .await
    }

    async fn import_one_folder(
        &self,
        folder_id: i64,
        name: &str,
        source: &FolderSource,
        sink: Option<&AttachmentSink>,
        options: &ProfileImportOptions,
        report: &mut ProfileImportReport,
    ) {
        let add = |part: crate::mail_import::ImportReport, report: &mut ProfileImportReport| {
            report.imported += part.imported;
            report.already_there += part.already_there;
            report.expunged += part.expunged;
            report.attachments_saved += part.attachments_saved;
            report.waiting += part.waiting;
            report.pending_tags.extend(part.pending_tags);
            for line in part.skipped {
                note(report, format!("{name}: {line}"));
            }
        };
        match source {
            FolderSource::Mbox(file) => {
                if std::fs::metadata(file).is_ok_and(|meta| meta.len() == 0) {
                    return;
                }
                let mut skip = 0usize;
                loop {
                    if options.cancelled() {
                        report.cancelled = true;
                        break;
                    }
                    let limits = Limits {
                        files: 1,
                        messages: PASS_MESSAGES,
                    };
                    match self
                        .import_files_with(folder_id, vec![file.clone()], limits, skip, sink)
                        .await
                    {
                        Ok(part) => {
                            let more = part.over_limit && part.consumed > 0;
                            skip += part.consumed;
                            add(part, report);
                            if !more {
                                break;
                            }
                        }
                        Err(error) => {
                            note(report, format!("{name}: {error}"));
                            break;
                        }
                    }
                }
            }
            FolderSource::Maildir(dir) => {
                let files = maildir_files(dir);
                for chunk in files.chunks(MAILDIR_CHUNK) {
                    if options.cancelled() {
                        report.cancelled = true;
                        break;
                    }
                    let limits = Limits {
                        files: MAILDIR_CHUNK,
                        messages: MAILDIR_CHUNK,
                    };
                    match self
                        .import_files_with(folder_id, chunk.to_vec(), limits, 0, sink)
                        .await
                    {
                        Ok(part) => add(part, report),
                        Err(error) => {
                            note(report, format!("{name}: {error}"));
                            break;
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imap_folder_names_are_decoded_from_modified_utf7() {
        assert_eq!(decode_folder_name("Entw&APw-rfe"), "Entwürfe");
        assert_eq!(decode_folder_name("R&AOk-sum&AOk-"), "Résumé");
        assert_eq!(decode_folder_name("Tom &- Jerry"), "Tom & Jerry");
        assert_eq!(decode_folder_name("Plain"), "Plain");
        // Not valid: left as it is.
        assert_eq!(decode_folder_name("Broken&"), "Broken&");
        assert_eq!(decode_folder_name("Bad&!!!-x"), "Bad&!!!-x");
    }

    #[test]
    fn folder_names_become_one_safe_path_component() {
        assert_eq!(clean_name("a/b\\c", true), "a_b_c");
        assert_eq!(clean_name("imap.example.com", false), "imap_example_com");
        assert_eq!(clean_name("imap.example.com", true), "imap.example.com");
        assert_eq!(clean_name("..", true), "_");
        assert_eq!(clean_name("  ", true), "_");
        assert_eq!(clean_name("Inbox", true), "Inbox");
        assert!(clean_name(&"x".repeat(500), true).chars().count() <= 200);
    }
}
