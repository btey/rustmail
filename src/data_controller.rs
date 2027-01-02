//! Account configuration transfer, verified database export, and local-data
//! reset callback wiring.
//!
//! These operations share the same sensitive-data boundary and platform file
//! picker constraints. Keeping them out of the composition root makes the
//! credential-exclusion and destructive-reset behavior reviewable together.

use super::*;
use chrono::Utc;
use rustmail_core::models::{
    MIN_WORKSPACE_LIST_PANE_WIDTH, PortableAccountConfig, Settings,
    normalized_workspace_list_pane_width,
};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const MAX_ACCOUNT_BACKUP_BYTES: u64 = 1024 * 1024;
const STORAGE_CATEGORY_COUNT: usize = 5;
const STORAGE_MAIL: usize = 0;
const STORAGE_ATTACHMENTS: usize = 1;
const STORAGE_FILES: usize = 2;
const STORAGE_DATABASES: usize = 3;
const STORAGE_OTHER: usize = 4;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PortableMailProfile {
    name: String,
    color: String,
    #[serde(default)]
    account_emails: Vec<String>,
}

fn portable_account_colors(
    backup: &serde_json::Value,
    imported_emails: &HashSet<String>,
) -> Result<Option<HashMap<String, String>>, String> {
    let Some(value) = backup
        .get("preferences")
        .and_then(|preferences| preferences.get("accountColors"))
    else {
        return Ok(None);
    };
    let colors = serde_json::from_value::<HashMap<String, String>>(value.clone())
        .map_err(|error| format!("invalid account color data: {error}"))?;
    if colors.len() > 100 {
        return Err("backup contains more than 100 account colors".into());
    }
    let mut normalized = HashMap::new();
    for (email, color) in colors {
        let email = email.trim().to_ascii_lowercase();
        if !imported_emails.contains(&email) {
            return Err(format!(
                "account color references an account outside the backup: {email:?}"
            ));
        }
        let valid_color = color.len() == 7
            && color.starts_with('#')
            && color[1..].bytes().all(|byte| byte.is_ascii_hexdigit());
        if !valid_color {
            return Err(format!("account {email:?} has an invalid color"));
        }
        if normalized.insert(email.clone(), color).is_some() {
            return Err(format!("backup contains duplicate account color {email:?}"));
        }
    }
    Ok(Some(normalized))
}

fn portable_mail_profiles(
    backup: &serde_json::Value,
    imported_emails: &HashSet<String>,
) -> Result<Option<Vec<PortableMailProfile>>, String> {
    let Some(value) = backup
        .get("preferences")
        .and_then(|preferences| preferences.get("mailProfiles"))
    else {
        return Ok(None);
    };
    let profiles = serde_json::from_value::<Vec<PortableMailProfile>>(value.clone())
        .map_err(|error| format!("invalid profile data: {error}"))?;
    if profiles.len() > 50 {
        return Err("backup contains more than 50 profiles".into());
    }
    let mut assigned_emails = HashSet::new();
    let mut profile_names = HashSet::new();
    for profile in &profiles {
        let profile_name = profile.name.trim();
        if profile_name.is_empty()
            || profile_name.chars().count() > 48
            || profile_name.chars().any(char::is_control)
        {
            return Err("backup contains an invalid profile name".into());
        }
        let valid_color = profile.color.len() == 7
            && profile.color.starts_with('#')
            && profile.color[1..]
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit());
        if !valid_color {
            return Err(format!("profile {profile_name:?} has an invalid color"));
        }
        if !profile_names.insert(profile_name.to_ascii_lowercase()) {
            return Err(format!(
                "backup contains more than one profile named {:?}",
                profile.name
            ));
        }
        if profile.account_emails.len() > 100 {
            return Err(format!(
                "profile {:?} contains more than 100 accounts",
                profile.name
            ));
        }
        for email in &profile.account_emails {
            let email = email.trim().to_ascii_lowercase();
            if !imported_emails.contains(&email) {
                return Err(format!(
                    "profile {:?} references an account outside the backup",
                    profile.name
                ));
            }
            if !assigned_emails.insert(email.clone()) {
                return Err(format!(
                    "account {email:?} is assigned to more than one profile"
                ));
            }
        }
    }
    Ok(Some(profiles))
}

#[derive(Debug, Default, PartialEq, Eq)]
struct StorageScan {
    bytes: [u64; STORAGE_CATEGORY_COUNT],
    unreadable_entries: usize,
}

#[derive(Clone, Copy)]
enum StorageRoot {
    Data,
    Cache,
}

fn storage_category(root: StorageRoot, relative: &std::path::Path) -> usize {
    use std::path::Component;

    let first = relative.components().find_map(|component| match component {
        Component::Normal(value) => value.to_str(),
        _ => None,
    });
    match first {
        Some("mail") => STORAGE_MAIL,
        Some("attachments" | "draft_attachments") => STORAGE_ATTACHMENTS,
        Some("files" | "file_transfers") => STORAGE_FILES,
        _ if matches!(root, StorageRoot::Data)
            && relative
                .parent()
                .is_some_and(|parent| parent.as_os_str().is_empty())
            && relative
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    ["rustmail.db", "rustmail-calendar.db", "rustmail-files.db"]
                        .iter()
                        .any(|database| {
                            name == *database
                                || name.strip_prefix(database).is_some_and(|suffix| {
                                    matches!(suffix, "-wal" | "-shm" | "-journal")
                                })
                        })
                }) =>
        {
            STORAGE_DATABASES
        }
        _ => STORAGE_OTHER,
    }
}

fn scan_storage_tree(
    root: &std::path::Path,
    kind: StorageRoot,
    skipped_root: Option<&std::path::Path>,
    generation: &AtomicU64,
    ticket: u64,
    scan: &mut StorageScan,
) -> bool {
    let mut directories = vec![root.to_path_buf()];
    let mut visited = 0usize;
    while let Some(directory) = directories.pop() {
        if generation.load(Ordering::Acquire) != ticket {
            return false;
        }
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                scan.unreadable_entries += 1;
                continue;
            }
        };
        for entry in entries {
            visited += 1;
            if visited.is_multiple_of(256) {
                if generation.load(Ordering::Acquire) != ticket {
                    return false;
                }
                std::thread::yield_now();
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => {
                    scan.unreadable_entries += 1;
                    continue;
                }
            };
            let path = entry.path();
            if skipped_root.is_some_and(|skipped| path == skipped) {
                continue;
            }
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(_) => {
                    scan.unreadable_entries += 1;
                    continue;
                }
            };
            if file_type.is_dir() {
                directories.push(path);
            } else if file_type.is_file() {
                match entry.metadata() {
                    Ok(metadata) => {
                        let relative = path.strip_prefix(root).unwrap_or(&path);
                        let category = storage_category(kind, relative);
                        scan.bytes[category] = scan.bytes[category].saturating_add(metadata.len());
                    }
                    Err(_) => scan.unreadable_entries += 1,
                }
            }
        }
    }
    generation.load(Ordering::Acquire) == ticket
}

fn scan_storage(paths: &Paths, generation: &AtomicU64, ticket: u64) -> Option<StorageScan> {
    let mut scan = StorageScan::default();
    let nested_cache = (paths.cache_dir != paths.data_dir
        && paths.cache_dir.starts_with(&paths.data_dir))
    .then_some(paths.cache_dir.as_path());
    if !scan_storage_tree(
        &paths.data_dir,
        StorageRoot::Data,
        nested_cache,
        generation,
        ticket,
        &mut scan,
    ) {
        return None;
    }
    if paths.cache_dir != paths.data_dir
        && !scan_storage_tree(
            &paths.cache_dir,
            StorageRoot::Cache,
            paths
                .data_dir
                .starts_with(&paths.cache_dir)
                .then_some(paths.data_dir.as_path()),
            generation,
            ticket,
            &mut scan,
        )
    {
        return None;
    }
    Some(scan)
}

fn format_storage_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    const TB: f64 = GB * 1024.0;
    let bytes = bytes as f64;
    if bytes < KB {
        format!("{} B", bytes as u64)
    } else if bytes < MB {
        format!("{:.1} KB", bytes / KB)
    } else if bytes < GB {
        format!("{:.1} MB", bytes / MB)
    } else if bytes < TB {
        format!("{:.2} GB", bytes / GB)
    } else {
        format!("{:.2} TB", bytes / TB)
    }
}

fn storage_rows(scan: &StorageScan) -> Vec<StorageUsageRow> {
    let total = scan.bytes.iter().copied().sum::<u64>();
    let colors = [
        slint::Color::from_rgb_u8(0x3b, 0x82, 0xf6),
        slint::Color::from_rgb_u8(0xf5, 0x9e, 0x0b),
        slint::Color::from_rgb_u8(0x22, 0xc5, 0x5e),
        slint::Color::from_rgb_u8(0xa8, 0x55, 0xf7),
        slint::Color::from_rgb_u8(0x94, 0xa3, 0xb8),
    ];
    let kinds = ["mail", "attachments", "files", "databases", "other"];
    let mut offset = 0.0f32;
    scan.bytes
        .iter()
        .enumerate()
        .map(|(index, bytes)| {
            let fraction = if total == 0 {
                0.0
            } else {
                *bytes as f32 / total as f32
            };
            let row = StorageUsageRow {
                kind: kinds[index].into(),
                size: format_storage_size(*bytes).into(),
                fraction,
                offset,
                color: colors[index],
            };
            offset += fraction;
            row
        })
        .collect()
}

fn read_account_backup(path: &std::path::Path) -> Result<Vec<u8>, String> {
    use std::io::Read;

    let file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    let mut bytes = Vec::with_capacity(MAX_ACCOUNT_BACKUP_BYTES as usize);
    file.take(MAX_ACCOUNT_BACKUP_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_ACCOUNT_BACKUP_BYTES {
        return Err("backup is larger than the 1 MB safety limit".into());
    }
    Ok(bytes)
}

/// Reads a task export, refusing files above the importer's limit.
fn read_task_file(path: &std::path::Path) -> Result<String, String> {
    use std::io::Read;

    let limit = rustmail_core::tasks::transfer::MAX_IMPORT_BYTES as u64;
    let file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > limit {
        return Err("the task file is larger than the 16 MB limit".into());
    }
    String::from_utf8(bytes).map_err(|_| "the task file is not UTF-8 text".into())
}

/// The snapshot folder being restored, with the secret that opens it.
type SnapshotChoice = std::sync::Arc<
    std::sync::Mutex<Option<(PathBuf, Option<zeroize::Zeroizing<String>>)>>,
>;

/// Check a picked snapshot and ask for confirmation.
async fn check_snapshot(
    core: CoreMailSource,
    folder: PathBuf,
    secret: Option<zeroize::Zeroizing<String>>,
    picked: SnapshotChoice,
    weak: slint::Weak<AppWindow>,
) {
    match core
        .inspect_database_snapshot(folder.clone(), secret.clone())
        .await
    {
        Ok(summary) => {
            if let Ok(mut slot) = picked.lock() {
                *slot = Some((folder, secret));
            }
            let _ = weak.upgrade_in_event_loop(move |app| {
                let text = translated(
                    &app,
                    &UiMessage::three_arguments(
                        "Snapshot of {} with {} accounts, made by Rustmail {}",
                        snapshot_time(&summary.created_at),
                        summary.accounts,
                        summary.core_version,
                    ),
                );
                app.set_restore_snapshot_summary(text);
                app.set_restore_snapshot_confirmation(true);
                app.set_sync_status(UiMessage::EMPTY);
            });
        }
        Err(error) => {
            let _ = weak.upgrade_in_event_loop(move |app| {
                app.set_sync_status(UiMessage::detail(
                    "Could not restore database snapshot: {}",
                    error,
                ));
            });
        }
    }
}

/// Applies the (decrypted) contents of an account backup.
fn import_account_backup_bytes(
    app: &AppWindow,
    bytes: Vec<u8>,
    core: &CoreMailSource,
    state: &Rc<RefCell<InboxState>>,
    runtime: &Rc<tokio::runtime::Runtime>,
) {
    let result = (|| -> Result<(usize, Settings, Vec<Account>, Vec<AccountConfig>), String> {
        let backup: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|error| format!("invalid JSON: {error}"))?;
        if backup.get("format").and_then(|value| value.as_str())
            != Some("rustmail-account-backup")
        {
            return Err("this is not a Rustmail account backup".into());
        }
        if backup.get("version").and_then(|value| value.as_u64()) != Some(1) {
            return Err("this backup version is not supported".into());
        }
        if backup
            .get("includesCredentials")
            .and_then(|value| value.as_bool())
            == Some(true)
        {
            return Err("backups containing credentials are not accepted".into());
        }
        let configs = serde_json::from_value::<Vec<PortableAccountConfig>>(
            backup
                .get("accounts")
                .cloned()
                .ok_or_else(|| "backup has no accounts list".to_owned())?,
        )
        .map_err(|error| format!("invalid account data: {error}"))?;
        if configs.len() > 100 {
            return Err("backup contains more than 100 accounts".into());
        }
        let imported_emails = configs
            .iter()
            .map(|config| config.email.trim().to_ascii_lowercase())
            .collect::<HashSet<_>>();
        let portable_profiles = portable_mail_profiles(&backup, &imported_emails)?;
        let has_portable_profiles = portable_profiles.is_some();
        let portable_profiles = portable_profiles.unwrap_or_default();
        let portable_colors = portable_account_colors(&backup, &imported_emails)?;
        let has_portable_colors = portable_colors.is_some();
        let portable_colors = portable_colors.unwrap_or_default();

        let mut settings = runtime.block_on(core.load_settings())?;
        if let Some(preferences) = backup.get("preferences") {
            if let Some(theme) = preferences.get("theme").and_then(|value| value.as_str())
                && matches!(theme, "system" | "carbon" | "snow" | "dark" | "light")
            {
                settings.theme = theme.to_owned();
            }
            if let Some(enabled) = preferences
                .get("monochromeSidebarIcons")
                .and_then(|value| value.as_bool())
            {
                settings.monochrome_sidebar_icons = enabled;
            }
            if let Some(order) = preferences
                .get("dateOrder")
                .and_then(|value| value.as_str())
                .filter(|value| ["system", "mdy", "dmy", "ymd"].contains(value))
            {
                settings.date_order = order.to_owned();
            }
            if let Some(enabled) = preferences
                .get("clock12h")
                .and_then(|value| value.as_bool())
            {
                settings.clock_12h = enabled;
            }
            if let Some(format) = preferences
                .get("clockFormat")
                .and_then(|value| value.as_str())
                .filter(|value| ["system", "24h", "12h"].contains(value))
            {
                settings.clock_format = format.to_owned();
            }
            if let Some(size) = preferences
                .get("textSize")
                .and_then(|value| value.as_str())
                .filter(|value| ["system", "pt8", "pt9", "medium", "large", "pt13", "pt14"].contains(value))
            {
                settings.text_size = size.to_owned();
            }
            if let Some(enabled) = preferences
                .get("conversationView")
                .and_then(|value| value.as_bool())
            {
                settings.conversation_view = enabled;
            }
            if let Some(enabled) = preferences
                .get("spellingEnabled")
                .and_then(|value| value.as_bool())
            {
                settings.spelling_enabled = enabled;
            }
            if let Some(languages) = preferences
                .get("spellingLanguages")
                .and_then(|value| value.as_str())
            {
                settings.spelling_languages = languages.chars().take(200).collect();
            }
            if let Some(enabled) = preferences
                .get("sendPlainText")
                .and_then(|value| value.as_bool())
            {
                settings.send_plain_text = enabled;
            }
            if let Some(enabled) = preferences
                .get("emptyTrashOnExit")
                .and_then(|value| value.as_bool())
            {
                settings.empty_trash_on_exit = enabled;
            }
            if let Some(enabled) = preferences
                .get("reduceMotion")
                .and_then(|value| value.as_bool())
            {
                settings.reduce_motion = enabled;
            }
            if let Some(enabled) = preferences
                .get("reverseScroll")
                .and_then(|value| value.as_bool())
            {
                settings.reverse_scroll = enabled;
            }
            if let Some(enabled) = preferences
                .get("crossAccountDropMoves")
                .and_then(|value| value.as_bool())
            {
                settings.cross_account_drop_moves = enabled;
            }
            if let Some(enabled) = preferences
                .get("showAvatars")
                .and_then(|value| value.as_bool())
            {
                settings.show_avatars = enabled;
            }
            if let Some(frame) = preferences
                .get("windowFrame")
                .and_then(|value| value.as_str())
                && matches!(frame, "system" | "integrated")
            {
                settings.window_frame = frame.to_owned();
            }
            if let Some(layout) = preferences
                .get("workspaceLayout")
                .or_else(|| preferences.get("mailLayout"))
                .and_then(|value| value.as_str())
                && matches!(layout, "default" | "minimal")
            {
                settings.workspace_layout = layout.to_owned();
            }
            if let Some(preference) = preferences
                .get("messageAppearance")
                .and_then(|value| value.as_str())
                .and_then(rustmail_core::models::MessageAppearance::parse)
            {
                settings.message_appearance = preference;
            }
            if let Some(width) = preferences
                .get("workspaceListPaneWidth")
                .and_then(|value| value.as_i64())
            {
                settings.workspace_list_pane_width = normalized_workspace_list_pane_width(width);
            }
            if let Some(language) = preferences.get("language").and_then(|value| value.as_str())
                && language.len() <= 32
            {
                settings.language = language.to_owned();
            }
            if let Some(week_start) = preferences
                .get("calendarWeekStart")
                .and_then(|value| value.as_str())
                && matches!(week_start, "sunday" | "monday")
            {
                settings.calendar_week_start = week_start.to_owned();
            }
            if let Some(enabled) = preferences
                .get("loadRemoteImages")
                .and_then(|value| value.as_bool())
            {
                settings.load_remote_images = enabled;
            }
            if let Some(enabled) = preferences
                .get("markReadOnOpen")
                .and_then(|value| value.as_bool())
            {
                settings.mark_read_on_open = enabled;
            }
            if let Some(seconds) = preferences
                .get("markReadDelaySeconds")
                .and_then(|value| value.as_u64())
            {
                settings.mark_read_delay_seconds = u32::try_from(seconds).unwrap_or(0).min(60);
            }
            if let Some(hide) = preferences
                .get("hideReadReceiptRequests")
                .and_then(|value| value.as_bool())
            {
                settings.hide_read_receipt_requests = hide;
            }
            if let Some(days) = preferences
                .get("shareLinkExpiryDays")
                .and_then(|value| value.as_u64())
            {
                settings.share_link_expiry_days = u32::try_from(days.min(3650)).unwrap_or(14);
            }
            if let Some(on) = preferences
                .get("shareLinkPassword")
                .and_then(|value| value.as_bool())
            {
                settings.share_link_password = on;
            }
            if let Some(skip) = preferences
                .get("skipMarkAllReadQuestion")
                .and_then(|value| value.as_bool())
            {
                settings.skip_mark_all_read_question = skip;
            }
            if let Some(on) = preferences
                .get("qubesFeatures")
                .and_then(|value| value.as_bool())
            {
                settings.qubes_features = on;
            }
            if let Some(on) = preferences
                .get("qubesNeutralHello")
                .and_then(|value| value.as_bool())
            {
                settings.qubes_neutral_hello = on;
            }
            if let Some(seconds) = preferences
                .get("qubesClipboardSeconds")
                .and_then(|value| value.as_u64())
            {
                settings.qubes_clipboard_seconds =
                    rustmail_core::qubes::allowed_clipboard_seconds(
                        u32::try_from(seconds).unwrap_or(0),
                    ) as u32;
            }
            if let Some(on) = preferences
                .get("qubesClearClipboard")
                .and_then(|value| value.as_bool())
            {
                settings.qubes_clear_clipboard = on;
            }
            if let Some(on) = preferences
                .get("qubesStripMetadata")
                .and_then(|value| value.as_bool())
            {
                settings.qubes_strip_metadata = on;
            }
            if let Some(rules) = preferences
                .get("qubesLinkRules")
                .and_then(|value| value.as_str())
                .filter(|value| value.chars().count() <= 2000)
            {
                settings.qubes_link_rules = rules.to_owned();
            }
            if let Some(rules) = preferences
                .get("qubesSenderRules")
                .and_then(|value| value.as_str())
                .filter(|value| value.chars().count() <= 2000)
            {
                settings.qubes_sender_rules = rules.to_owned();
            }
            if let Some(on) = preferences
                .get("qubesPreviewDisposable")
                .and_then(|value| value.as_bool())
            {
                settings.qubes_preview_disposable = on;
            }
            if let Some(mode) = preferences
                .get("qubesLinkMode")
                .and_then(|value| value.as_u64())
            {
                settings.qubes_link_mode = u8::try_from(mode).unwrap_or(0).min(1);
            }
            if let Some(qube) = preferences
                .get("qubesLinkQube")
                .and_then(|value| value.as_str())
                .filter(|name| name.is_empty() || rustmail_core::qubes::valid_qube(name))
            {
                settings.qubes_link_qube = qube.to_owned();
            }
            if let Some(on) = preferences
                .get("qubesTorMode")
                .and_then(|value| value.as_bool())
            {
                settings.qubes_tor_mode = on;
            }
            if let Some(qube) = preferences
                .get("qubesVaultQube")
                .and_then(|value| value.as_str())
                .filter(|name| {
                    name.is_empty()
                        || (rustmail_core::qubes::valid_qube(name) && !name.starts_with('@'))
                })
            {
                settings.qubes_vault_qube = qube.to_owned();
            }
            if let Some(oldest) = preferences
                .get("mailOldestFirst")
                .and_then(|value| value.as_bool())
            {
                settings.mail_oldest_first = oldest;
            }
            if let Some(width) = preferences
                .get("mailSidebarWidth")
                .and_then(|value| value.as_u64())
            {
                settings.mail_sidebar_width = u32::try_from(width).unwrap_or(0).min(480);
            }
            if let Some(mode) = preferences
                .get("attachmentOpenMode")
                .and_then(|value| value.as_u64())
            {
                settings.attachment_open_mode = u8::try_from(mode).unwrap_or(0).min(1);
            }
            if let Some(qube) = preferences
                .get("attachmentOpenQube")
                .and_then(|value| value.as_str())
                .filter(|name| name.is_empty() || crate::attachment_open::valid_qube(name))
            {
                settings.attachment_open_qube = qube.to_owned();
            }
            if let Some(rules) = preferences
                .get("attachmentOpenRules")
                .and_then(|value| value.as_str())
                .filter(|value| value.chars().count() <= 2000)
            {
                settings.attachment_open_rules = rules.to_owned();
            }
            if let Some(server) = preferences
                .get("gpgKeyserver")
                .and_then(|value| value.as_str())
                .filter(|value| {
                    value.is_empty() || rustmail_core::mail_security::keyserver(value).is_ok()
                })
            {
                settings.gpg_keyserver = server.to_owned();
            }
            if let Some(style) = preferences
                .get("cornerStyle")
                .and_then(|value| value.as_u64())
            {
                settings.corner_style = u8::try_from(style).unwrap_or(0).min(2);
            }
            if let Some(enabled) = preferences
                .get("mailListComfortable")
                .and_then(|value| value.as_bool())
            {
                settings.mail_list_comfortable = enabled;
            }
            if let Some(enabled) = preferences
                .get("workOffline")
                .and_then(|value| value.as_bool())
            {
                settings.work_offline = enabled;
            }
            if let Some(enabled) = preferences
                .get("collectOutgoingContacts")
                .and_then(|value| value.as_bool())
            {
                settings.collect_outgoing_contacts = enabled;
            }
            if let Some(enabled) = preferences
                .get("collectIncomingContacts")
                .and_then(|value| value.as_bool())
            {
                settings.collect_incoming_contacts = enabled;
            }
            if let Some(enabled) = preferences
                .get("contactSuggestAllAccounts")
                .and_then(|value| value.as_bool())
            {
                settings.contact_suggest_all_accounts = enabled;
            }
            if let Some(enabled) = preferences
                .get("suggestLearnedContacts")
                .and_then(|value| value.as_bool())
            {
                settings.suggest_learned_contacts = enabled;
            }
            if let Some(enabled) = preferences
                .get("notificationsEnabled")
                .and_then(|value| value.as_bool())
            {
                settings.notifications_enabled = enabled;
            }
            if let Some(scope) = preferences
                .get("notificationScope")
                .and_then(|value| value.as_str())
                && matches!(scope, "important" | "all")
            {
                settings.notification_scope = scope.to_owned();
            }
            if let Some(enabled) = preferences
                .get("soundEnabled")
                .and_then(|value| value.as_bool())
            {
                settings.sound_enabled = enabled;
            }
            if let Some(minutes) = preferences
                .get("syncIntervalMinutes")
                .and_then(|value| value.as_i64())
                && matches!(minutes, 1 | 5 | 15)
            {
                settings.sync_interval_minutes = minutes;
            }
            if let Some(enabled) = preferences
                .get("closeToTray")
                .and_then(|value| value.as_bool())
            {
                settings.close_to_tray = enabled;
            }
            if let Some(enabled) = preferences
                .get("showAccountMarkers")
                .and_then(|value| value.as_bool())
            {
                settings.show_account_badges = enabled;
            }
        }

        let imported = runtime.block_on(core.import_account_configs(configs))?;
        runtime.block_on(core.save_settings(settings.clone()))?;
        let accounts = runtime.block_on(core.load_accounts())?;
        let configs = runtime.block_on(core.load_account_configs())?;
        let account_ids = accounts
            .iter()
            .map(|account| (account.email.trim().to_ascii_lowercase(), account.id))
            .collect::<HashMap<_, _>>();
        if has_portable_colors {
            for email in &imported_emails {
                if let Some(account_id) = account_ids.get(email) {
                    runtime.block_on(core.set_account_color(*account_id, None))?;
                }
            }
            for (email, color) in portable_colors {
                if let Some(account_id) = account_ids.get(&email) {
                    runtime.block_on(core.set_account_color(*account_id, Some(color)))?;
                }
            }
        }
        if has_portable_profiles {
            for email in &imported_emails {
                if let Some(account_id) = account_ids.get(email) {
                    runtime.block_on(core.assign_account_profile(*account_id, None))?;
                }
            }
        }
        for profile in portable_profiles {
            let current = runtime.block_on(core.load_settings())?;
            let existing_id = current
                .mail_profiles
                .iter()
                .find(|candidate| candidate.name.eq_ignore_ascii_case(profile.name.trim()))
                .map(|candidate| candidate.id.clone());
            let (_, saved) = runtime.block_on(core.save_mail_profile(
                existing_id,
                profile.name,
                profile.color,
            ))?;
            for email in profile.account_emails {
                if let Some(account_id) = account_ids.get(&email.trim().to_ascii_lowercase()) {
                    runtime.block_on(
                        core.assign_account_profile(*account_id, Some(saved.id.clone())),
                    )?;
                }
            }
        }
        settings = runtime.block_on(core.load_settings())?;
        Ok((imported, settings, accounts, configs))
    })();

    match result {
        Ok((imported, settings, accounts, configs)) => {
            let total = accounts.len();
            apply_language(app, &settings.language);
            state.borrow_mut().account_presentation =
                AccountPresentationSettings::from_settings(&settings);
            update_connected_accounts(app, state, runtime, accounts, configs);
            refresh_rows_only(app, state, runtime);
            app.set_theme_mode(
                match settings.theme.as_str() {
                    "carbon" | "dark" => "dark",
                    "snow" | "light" => "light",
                    _ => "system",
                }
                .into(),
            );
            app.set_monochrome_sidebar_icons(settings.monochrome_sidebar_icons);
            app.global::<crate::WindowChrome>()
                .set_reverse_scroll(settings.reverse_scroll);
            crate::window_chrome::set_reverse_scroll(settings.reverse_scroll);
            app.global::<crate::MotionSettings>()
                .set_enabled(!(settings.reduce_motion || crate::system_motion::reduces_motion()));
            app.global::<crate::WindowChrome>()
                .set_reduce_motion(settings.reduce_motion);
            app.global::<crate::WindowChrome>()
                .set_conversation_view(settings.conversation_view);
            if let Some(core) = state.borrow().core.clone()
                && core.set_grouping(settings.mail_grouping())
            {
                let _ = refresh_from_source(app, state, runtime, false, &[]);
            }
            app.global::<crate::WindowChrome>()
                .set_text_size(settings.text_size.clone().into());
            crate::date_style::set(&settings.date_order, &settings.clock_format, settings.clock_12h);
            app.global::<crate::WindowChrome>()
                .set_date_order(settings.date_order.clone().into());
            app.global::<crate::WindowChrome>()
                .set_clock_format(settings.clock_format.clone().into());
            app.global::<crate::WindowChrome>()
                .set_cross_account_drop_moves(settings.cross_account_drop_moves);
            app.global::<MessageColors>()
                .set_preference(settings.message_appearance.as_str().into());
            app.set_show_avatars(settings.show_avatars);
            app.global::<crate::ListDensityUi>()
                .set_comfortable(settings.mail_list_comfortable);
            app.global::<crate::ListDensityUi>()
                .set_oldest_first(settings.mail_oldest_first);
            crate::qubes_settings::show(&app.global::<crate::QubesUi>(), &settings);
            app.global::<crate::CornerUi>()
                .set_index(i32::from(settings.corner_style.min(2)));
            app.global::<crate::ReceiptUi>()
                .set_hide(settings.hide_read_receipt_requests);
            app.global::<crate::MarkAllUi>()
                .set_skip(settings.skip_mark_all_read_question);
            let share = app.global::<crate::ShareLinkUi>();
            share.set_expiry_days(settings.share_link_expiry_days.to_string().into());
            share.set_password(settings.share_link_password);
            app.global::<crate::SidebarWidthUi>().set_width(
                crate::list_density::sidebar_width_px(settings.mail_sidebar_width),
            );
            app.set_show_account_markers(settings.show_account_badges);
            crate::window_chrome::apply_preference(
                app,
                crate::window_chrome::WindowFrame::parse(&settings.window_frame),
            );
            app.set_workspace_layout(settings.workspace_layout.clone().into());
            app.set_workspace_list_pane_width(normalized_workspace_list_pane_width(
                settings.workspace_list_pane_width,
            ) as f32);
            app.set_notifications_enabled(settings.notifications_enabled);
            app.set_notification_sound_enabled(settings.sound_enabled);
            app.set_notification_scope(settings.notification_scope.clone().into());
            app.set_sync_interval_minutes(settings.sync_interval_minutes as i32);
            app.set_mark_read_on_open(settings.mark_read_on_open);
            app.set_work_offline(settings.work_offline);
            app.global::<SendUndoUi>().set_seconds(settings.undo_send_seconds.clamp(0, 30) as i32);
            app.global::<crate::TaskSettingsUi>()
                .set_follow_up(settings.task_follow_up_default.clamp(0, 3) as i32);
            app.global::<crate::TaskSettingsUi>()
                .set_archive(settings.task_archive_on_create);
            crate::tasks_controller::apply_task_defaults(app, &settings);
            app.set_collect_outgoing_contacts(settings.collect_outgoing_contacts);
            app.set_collect_incoming_contacts(settings.collect_incoming_contacts);
            app.set_contact_suggest_all_accounts(settings.contact_suggest_all_accounts);
            app.set_suggest_learned_contacts(settings.suggest_learned_contacts);
            state.borrow_mut().mark_read_on_open = settings.mark_read_on_open;
            app.set_remote_images_enabled(
                settings.load_remote_images
                    && cfg!(feature = "remote-content")
                    && !rustmail_core::qubes::blocks_remote_content(&settings),
            );
            #[cfg(not(feature = "flatpak"))]
            app.set_close_to_tray(settings.close_to_tray);
            #[cfg(feature = "flatpak")]
            app.set_close_to_tray(false);
            app.set_sync_status(if imported == 0 {
                UiMessage::detail(
                    "Backup imported. All {} account configurations already existed.",
                    total,
                )
            } else {
                UiMessage::detail(
                    "Imported {} account configurations. Open Accounts and sign in to each one.",
                    imported,
                )
            });
        }
        Err(error) => app.set_sync_status(UiMessage::detail("Could not import backup: {}", error)),
    }
}

/// Hands generated bytes to the document provider through a private staging
/// file; the host copies it to the destination its picker offers.
fn export_document_bytes(
    documents: std::sync::Arc<dyn documents::DocumentProvider>,
    staging_root: PathBuf,
    bytes: Vec<u8>,
    name: String,
    dialog: documents::DocumentDialog,
) -> documents::DocumentFuture<bool> {
    Box::pin(async move {
        tokio::fs::create_dir_all(&staging_root)
            .await
            .map_err(|error| format!("creating {}: {error}", staging_root.display()))?;
        let staging = tempfile::tempdir_in(&staging_root)
            .map_err(|error| format!("creating staging in {}: {error}", staging_root.display()))?;
        let path = staging.path().join(&name);
        tokio::fs::write(&path, bytes)
            .await
            .map_err(|error| format!("writing {}: {error}", path.display()))?;
        documents.export_with(path, name, dialog).await
    })
}

fn backup_dialog(app: &AppWindow, title: UiMessage) -> documents::DocumentDialog {
    documents::DocumentDialog {
        title: translated(app, &title).to_string(),
        filter: Some((
            translated(app, &UiMessage::plain("Rustmail backup")).to_string(),
            &["json"],
        )),
    }
}

#[cfg(desktop)]
fn pick_database_snapshot_path(title: String) -> Option<PathBuf> {
    rfd::FileDialog::new()
        .set_title(title)
        .pick_folder()
        .map(|directory| {
            directory.join(format!(
                "rustmail-snapshot-{}",
                Local::now().format("%Y-%m-%d-%H%M%S")
            ))
        })
}

/// A snapshot's creation time (RFC 3339) as local date and time in the chosen style.
pub(super) fn snapshot_time(created_at: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(created_at)
        .map(|time| crate::date_style::detail(&time.with_timezone(&Local)))
        .unwrap_or_else(|_| created_at.to_owned())
}

/// Clears the in-progress flag when the snapshot task ends, even by panic.
struct SnapshotRunning(Arc<AtomicBool>);

impl Drop for SnapshotRunning {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn register_data_management_callbacks(
    app: &AppWindow,
    paths: &Paths,
    documents: &std::sync::Arc<dyn documents::DocumentProvider>,
    state: &Rc<RefCell<InboxState>>,
    runtime: &Rc<tokio::runtime::Runtime>,
    // Only the desktop snapshot export reports through the task channel.
    ui_task_tx: &UiSender<UiTaskUpdate>,
    contact_state: &Rc<RefCell<ContactDirectoryState>>,
    contacts_loaded: &Rc<Cell<bool>>,
    contacts_loading: &Rc<Cell<bool>>,
    contact_load_generation: &Rc<Cell<u64>>,
    calendar_state: &Rc<RefCell<LocalCalendarState>>,
) {
    // Directory walking stays completely dormant until the Storage page asks
    // for it. A dedicated, cancellable worker avoids consuming either the UI
    // thread or Tokio's two workers used for interactive mail operations.
    let storage_generation = Arc::new(AtomicU64::new(0));
    let cancel_generation = Arc::clone(&storage_generation);
    let cancel_app = app.as_weak();
    app.on_cancel_storage_usage(move || {
        cancel_generation.fetch_add(1, Ordering::AcqRel);
        if let Some(app) = cancel_app.upgrade() {
            app.set_storage_loading(false);
        }
    });

    let load_generation = Arc::clone(&storage_generation);
    let storage_paths = paths.clone();
    let storage_app = app.as_weak();
    app.on_load_storage_usage(move || {
        let Some(app) = storage_app.upgrade() else {
            return;
        };
        if app.get_storage_loading() || !app.get_settings_open() || app.get_settings_tab() != "Data"
        {
            return;
        }
        let ticket = load_generation.fetch_add(1, Ordering::AcqRel) + 1;
        app.set_storage_loading(true);
        app.set_storage_error("".into());
        let worker_generation = Arc::clone(&load_generation);
        let result_generation = Arc::clone(&load_generation);
        let paths = storage_paths.clone();
        let weak = app.as_weak();
        let spawn = std::thread::Builder::new()
            .name("rustmail-storage-scan".into())
            .spawn(move || {
                let Some(scan) = scan_storage(&paths, &worker_generation, ticket) else {
                    return;
                };
                let total = scan.bytes.iter().copied().sum::<u64>();
                let rows = storage_rows(&scan);
                let incomplete = scan.unreadable_entries > 0;
                let _ = weak.upgrade_in_event_loop(move |app| {
                    if result_generation.load(Ordering::Acquire) != ticket {
                        return;
                    }
                    app.set_storage_total(format_storage_size(total).into());
                    app.set_storage_usage(ModelRc::new(VecModel::from(rows)));
                    app.set_storage_error(if incomplete {
                        "incomplete".into()
                    } else {
                        "".into()
                    });
                    app.set_storage_loaded(true);
                    app.set_storage_loading(false);
                });
            });
        if spawn.is_err() {
            app.set_storage_loading(false);
            app.set_storage_error("failed".into());
        }
    });

    let app_weak = app.as_weak();
    let state_for_backup = Rc::clone(state);
    let runtime_for_backup = Rc::clone(runtime);
    let documents_for_backup = documents.clone();
    let paths_for_backup = paths.clone();
    let exporting_backup = Rc::new(Cell::new(false));
    app.on_export_account_backup(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        // The dialog does not block the window; a second click while it is
        // open would start a second export.
        if exporting_backup.get() {
            return;
        }
        let (core, configs) = {
            let state = state_for_backup.borrow();
            (state.core.clone(), state.account_configs.clone())
        };
        if configs.is_empty() {
            app.set_sync_status(UiMessage::plain(
                "Connect an account before creating a backup.",
            ));
            return;
        }
        let preferences = core
            .as_ref()
            .and_then(|core| runtime_for_backup.block_on(core.load_settings()).ok())
            .map(|settings| {
                let mail_profiles = settings
                    .mail_profiles
                    .iter()
                    .map(|profile| PortableMailProfile {
                        name: profile.name.clone(),
                        color: profile.color.clone(),
                        account_emails: configs
                            .iter()
                            .filter(|account| profile.account_ids.contains(&account.id))
                            .map(|account| account.email.clone())
                            .collect(),
                    })
                    .collect::<Vec<_>>();
                let account_colors = configs
                    .iter()
                    .filter_map(|account| {
                        settings
                            .account_colors
                            .get(&account.id.to_string())
                            .map(|color| (account.email.clone(), color.clone()))
                    })
                    .collect::<HashMap<_, _>>();
                // Split in two: one `json!` this long hits the macro recursion limit.
                let mut preferences = serde_json::json!({
                    "mailSidebarWidth": settings.mail_sidebar_width,
                    "mailOldestFirst": settings.mail_oldest_first,
                    "qubesFeatures": settings.qubes_features,
                    "qubesNeutralHello": settings.qubes_neutral_hello,
                    "qubesLinkMode": settings.qubes_link_mode,
                    "qubesLinkQube": settings.qubes_link_qube,
                    "qubesVaultQube": settings.qubes_vault_qube,
                    "qubesTorMode": settings.qubes_tor_mode,
                    "qubesPreviewDisposable": settings.qubes_preview_disposable,
                    "qubesStripMetadata": settings.qubes_strip_metadata,
                    "qubesClearClipboard": settings.qubes_clear_clipboard,
                    "qubesClipboardSeconds": settings.qubes_clipboard_seconds,
                    "qubesLinkRules": settings.qubes_link_rules,
                    "qubesSenderRules": settings.qubes_sender_rules,
                    "attachmentOpenMode": settings.attachment_open_mode,
                    "attachmentOpenQube": settings.attachment_open_qube,
                    "gpgKeyserver": settings.gpg_keyserver,
                    "attachmentOpenRules": settings.attachment_open_rules,
                });
                let rest = serde_json::json!({
                    "theme": settings.theme,
                    "messageAppearance": settings.message_appearance,
                    "showAvatars": settings.show_avatars,
                    "workspaceLayout": settings.workspace_layout,
                    "workspaceListPaneWidth": settings.workspace_list_pane_width,
                    "monochromeSidebarIcons": settings.monochrome_sidebar_icons,
                    "reverseScroll": settings.reverse_scroll,
                    "conversationView": settings.conversation_view,
                    "spellingEnabled": settings.spelling_enabled,
                    "spellingLanguages": settings.spelling_languages,
                    "sendPlainText": settings.send_plain_text,
                    "emptyTrashOnExit": settings.empty_trash_on_exit,
                    "reduceMotion": settings.reduce_motion,
                    "textSize": settings.text_size,
                    "dateOrder": settings.date_order,
                    "clock12h": settings.clock_12h,
                    "clockFormat": settings.clock_format,
                    "crossAccountDropMoves": settings.cross_account_drop_moves,
                    "language": settings.language,
                    "calendarWeekStart": settings.calendar_week_start,
                    "loadRemoteImages": settings.load_remote_images,
                    "markReadOnOpen": settings.mark_read_on_open,
                    "markReadDelaySeconds": settings.mark_read_delay_seconds,
                    "mailListComfortable": settings.mail_list_comfortable,
                    "cornerStyle": settings.corner_style,
                    "hideReadReceiptRequests": settings.hide_read_receipt_requests,
                    "skipMarkAllReadQuestion": settings.skip_mark_all_read_question,
                    "shareLinkExpiryDays": settings.share_link_expiry_days,
                    "shareLinkPassword": settings.share_link_password,
                    "workOffline": settings.work_offline,
                    "collectOutgoingContacts": settings.collect_outgoing_contacts,
                    "collectIncomingContacts": settings.collect_incoming_contacts,
                    "contactSuggestAllAccounts": settings.contact_suggest_all_accounts,
                    "suggestLearnedContacts": settings.suggest_learned_contacts,
                    "notificationsEnabled": settings.notifications_enabled,
                    "notificationScope": settings.notification_scope,
                    "soundEnabled": settings.sound_enabled,
                    "syncIntervalMinutes": settings.sync_interval_minutes,
                    "closeToTray": settings.close_to_tray,
                    "windowFrame": settings.window_frame,
                    "showAccountMarkers": settings.show_account_badges,
                    "accountColors": account_colors,
                    "mailProfiles": mail_profiles
                });
                if let (Some(all), Some(rest)) = (preferences.as_object_mut(), rest.as_object()) {
                    all.extend(rest.clone());
                }
                preferences
            })
            .unwrap_or_else(|| serde_json::json!({}));
        let accounts = configs
            .iter()
            .map(|account| {
                serde_json::json!({
                    "email": account.email,
                    "displayName": account.display_name,
                    "provider": account.provider.as_str(),
                    "authKind": account.auth_kind.as_str(),
                    "mailProtocol": account.mail_protocol.as_str(),
                    "username": account.username,
                    "jmapUrl": account.jmap_url,
                    "imapHost": account.imap_host,
                    "imapPort": account.imap_port,
                    "smtpHost": account.smtp_host,
                    "smtpPort": account.smtp_port,
                    "settings": account.settings
                })
            })
            .collect::<Vec<_>>();
        let backup = serde_json::json!({
            "format": "rustmail-account-backup",
            "version": 1,
            "createdAt": Utc::now().to_rfc3339(),
            "includesCredentials": false,
            "accounts": accounts,
            "preferences": preferences
        });
        let bytes = match serde_json::to_vec_pretty(&backup)
            .map_err(|error| error.to_string())
            .and_then(|bytes| {
                // An encrypted profile does not write its settings out in the clear.
                if !rustmail_core::vault::is_enabled(&paths_for_backup.data_dir) {
                    return Ok(bytes);
                }
                rustmail_core::vault::seal_export(&paths_for_backup.data_dir, &bytes)
                    .map_err(|error| error.to_string())
            }) {
            Ok(bytes) => bytes,
            Err(error) => {
                app.set_sync_status(UiMessage::detail("Could not export backup: {}", error));
                return;
            }
        };
        let name = format!(
            "rustmail-backup-{}.json",
            Local::now().format("%Y-%m-%d")
        );
        let dialog = backup_dialog(&app, UiMessage::plain("Export Rustmail account backup"));
        let request = export_document_bytes(
            documents_for_backup.clone(),
            paths_for_backup.temp_dir(),
            bytes,
            name,
            dialog,
        );
        let app_weak = app.as_weak();
        let exporting = Rc::clone(&exporting_backup);
        exporting.set(true);
        documents::run_request(&runtime_for_backup, request, move |result| {
            exporting.set(false);
            let Some(app) = app_weak.upgrade() else {
                return;
            };
            match result {
                Ok(true) => app.set_sync_status(UiMessage::plain(
                    "Backup exported. Passwords and OAuth tokens were not included.",
                )),
                Ok(false) => {}
                Err(error) => {
                    app.set_sync_status(UiMessage::detail("Could not export backup: {}", error))
                }
            }
        });
    });

    let app_weak = app.as_weak();
    let state_for_database_snapshot = Rc::clone(state);
    let runtime_for_database_snapshot = Rc::clone(runtime);
    #[cfg(desktop)]
    let updates_for_database_snapshot = ui_task_tx.clone();
    let database_snapshot_running = Arc::new(AtomicBool::new(false));
    app.on_export_database_snapshot(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(core) = state_for_database_snapshot.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain(
                "Local data storage is unavailable. Retry startup.",
            ));
            return;
        };
        if database_snapshot_running.load(Ordering::Acquire) {
            app.set_sync_status(UiMessage::plain("Creating verified database snapshot…"));
            return;
        }
        #[cfg(desktop)]
        let Some(path) = pick_database_snapshot_path(
            translated(
                &app,
                &UiMessage::plain("Choose where to export the database snapshot"),
            )
            .to_string(),
        ) else {
            return;
        };

        database_snapshot_running.store(true, Ordering::Release);
        app.set_sync_status(UiMessage::plain("Creating verified database snapshot…"));
        let running = SnapshotRunning(Arc::clone(&database_snapshot_running));
        #[cfg(desktop)]
        {
            let updates = updates_for_database_snapshot.clone();
            runtime_for_database_snapshot.spawn(async move {
                let display_path = path.display().to_string();
                let message = match core.create_database_snapshot(path).await {
                    Ok(_) => UiMessage::detail("Database snapshot exported to {}.", display_path),
                    Err(error) => {
                        UiMessage::detail("Could not export database snapshot: {}", error)
                    }
                };
                drop(running);
                let _ = updates
                    .send(UiTaskUpdate {
                        message,
                        accounts: None,
                        calendar_connections: None,
                        carddav_connections: None,
                        calendar_error: None,
                        account_removal: None,
                        clear_account_form: false,
                        finishes_account_setup: false,
                        finishes_oauth: false,
                        close_to_tray: None,
                    })
                    .await;
            });
        }
        // Staging runs on the runtime; only the export picker goes through
        // the shared document request path.
    });

    // Restoring a snapshot: pick its folder, check it without changing
    // anything, ask, and only then stage it. The databases are replaced by the
    // next start (`rustmail_core::db::restore`).
    let picked_snapshot: SnapshotChoice = Default::default();
    // The account backup waiting for its passphrase or recovery key.
    let sealed_backup: Rc<RefCell<Option<Vec<u8>>>> = Default::default();
    let app_weak = app.as_weak();
    let state_for_restore_pick = Rc::clone(state);
    let runtime_for_restore_pick = Rc::clone(runtime);
    let picked_for_pick = std::sync::Arc::clone(&picked_snapshot);
    app.on_restore_database_snapshot(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(core) = state_for_restore_pick.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain(
                "Local data storage is unavailable. Retry startup.",
            ));
            return;
        };
        let Some(folder) = rfd::FileDialog::new()
            .set_title(
                translated(
                    &app,
                    &UiMessage::plain("Choose the folder of a database snapshot to restore"),
                )
                .to_string(),
            )
            .pick_folder()
        else {
            return;
        };
        app.set_sync_status(UiMessage::plain("Checking the database snapshot…"));
        let weak = app.as_weak();
        let picked = std::sync::Arc::clone(&picked_for_pick);
        runtime_for_restore_pick.spawn(async move {
            if let Ok(true) = core.database_snapshot_is_encrypted(folder.clone()).await {
                if let Ok(mut slot) = picked.lock() {
                    *slot = Some((folder, None));
                }
                let _ = weak.upgrade_in_event_loop(|app| {
                    app.set_sync_status(UiMessage::EMPTY);
                    app.global::<crate::VaultUi>().set_secret_for(1);
                });
                return;
            }
            check_snapshot(core, folder, None, picked, weak).await;
        });
    });

    let app_weak = app.as_weak();
    let state_for_secret = Rc::clone(state);
    let runtime_for_secret = Rc::clone(runtime);
    let picked_for_secret = std::sync::Arc::clone(&picked_snapshot);
    let backup_for_secret = Rc::clone(&sealed_backup);
    app.global::<crate::VaultUi>().on_secret_entered(move |secret| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let ui = app.global::<crate::VaultUi>();
        let wanted = ui.get_secret_for();
        ui.set_secret_for(0);
        let Some(core) = state_for_secret.borrow().core.clone() else {
            return;
        };
        let secret = zeroize::Zeroizing::new(secret.to_string());
        if wanted == 2 {
            if let Some(bytes) = backup_for_secret.borrow_mut().take() {
                match rustmail_core::vault::open_export(&bytes, &secret) {
                    Ok(plain) => import_account_backup_bytes(
                        &app,
                        plain,
                        &core,
                        &state_for_secret,
                        &runtime_for_secret,
                    ),
                    Err(error) => app.set_sync_status(UiMessage::detail(
                        "Could not import backup: {}",
                        error,
                    )),
                }
            }
            return;
        }
        let Some(folder) = picked_for_secret
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(|(folder, _)| folder.clone()))
        else {
            return;
        };
        app.set_sync_status(UiMessage::plain("Checking the database snapshot…"));
        runtime_for_secret.spawn(check_snapshot(
            core,
            folder,
            Some(secret),
            std::sync::Arc::clone(&picked_for_secret),
            app.as_weak(),
        ));
    });

    let app_weak = app.as_weak();
    let picked_for_cancel = std::sync::Arc::clone(&picked_snapshot);
    let backup_for_cancel = Rc::clone(&sealed_backup);
    app.global::<crate::VaultUi>().on_secret_cancelled(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        app.global::<crate::VaultUi>().set_secret_for(0);
        backup_for_cancel.borrow_mut().take();
        if let Ok(mut slot) = picked_for_cancel.lock() {
            slot.take();
        }
    });

    let app_weak = app.as_weak();
    let state_for_restore_confirm = Rc::clone(state);
    let runtime_for_restore_confirm = Rc::clone(runtime);
    let picked_for_confirm = std::sync::Arc::clone(&picked_snapshot);
    app.on_confirm_restore_database_snapshot(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(core) = state_for_restore_confirm.borrow().core.clone() else {
            return;
        };
        let Some((folder, secret)) = picked_for_confirm
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
        else {
            return;
        };
        app.set_sync_status(UiMessage::plain("Preparing the database restore…"));
        let weak = app.as_weak();
        runtime_for_restore_confirm.spawn(async move {
            let message = match core.stage_database_restore(folder, secret).await {
                Ok(_) => UiMessage::plain(
                    "Restore prepared. Quit and start Rustmail again to finish; your current data is kept in a before-restore folder.",
                ),
                Err(error) => {
                    UiMessage::detail("Could not restore database snapshot: {}", error)
                }
            };
            let _ = weak.upgrade_in_event_loop(move |app| app.set_sync_status(message));
        });
    });

    let app_weak = app.as_weak();
    let state_for_local_backup = Rc::clone(state);
    let runtime_for_local_backup = Rc::clone(runtime);
    let local_backup_busy = std::sync::Arc::new(AtomicBool::new(false));
    let busy_for_local_backup = std::sync::Arc::clone(&local_backup_busy);
    app.on_backup_local_mail(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if busy_for_local_backup.load(Ordering::Relaxed) {
            return;
        }
        let Some(core) = state_for_local_backup.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain(
                "Local data storage is unavailable. Retry startup.",
            ));
            return;
        };
        let busy = std::sync::Arc::clone(&busy_for_local_backup);
        busy.store(true, Ordering::Relaxed);
        app.set_sync_status(UiMessage::plain("Choose a new or empty folder for the backup."));
        let weak = app.as_weak();
        runtime_for_local_backup.spawn(async move {
            let picked = rfd::AsyncFileDialog::new()
                .set_title("Choose a new or empty folder for the local mail backup")
                .pick_folder()
                .await;
            let message = match picked {
                None => None,
                Some(folder) => Some(
                    match core.backup_local_accounts(folder.path().to_path_buf()).await {
                        Ok((accounts, files)) => UiMessage::arguments(
                            "Local mail backed up: {} accounts, {} files.",
                            accounts.to_string(),
                            files.to_string(),
                        ),
                        Err(error) if error == "none" => {
                            UiMessage::plain("You have no Local folders account to back up.")
                        }
                        Err(error) => {
                            UiMessage::detail("Could not back up local mail: {}", error)
                        }
                    },
                ),
            };
            let _ = weak.upgrade_in_event_loop(move |app| {
                busy.store(false, Ordering::Relaxed);
                match message {
                    Some(message) => app.set_sync_status(message),
                    None => app.set_sync_status(UiMessage::plain("Backup cancelled.")),
                }
            });
        });
    });

    let app_weak = app.as_weak();
    let state_for_local_restore = Rc::clone(state);
    let runtime_for_local_restore = Rc::clone(runtime);
    let busy_for_local_restore = std::sync::Arc::clone(&local_backup_busy);
    app.on_restore_local_mail(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if busy_for_local_restore.load(Ordering::Relaxed) {
            return;
        }
        let Some(core) = state_for_local_restore.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain(
                "Local data storage is unavailable. Retry startup.",
            ));
            return;
        };
        let busy = std::sync::Arc::clone(&busy_for_local_restore);
        busy.store(true, Ordering::Relaxed);
        app.set_sync_status(UiMessage::plain("Choose the local mail backup folder."));
        let weak = app.as_weak();
        runtime_for_local_restore.spawn(async move {
            let backup = rfd::AsyncFileDialog::new()
                .set_title("Choose the local mail backup folder")
                .pick_folder()
                .await;
            let target = match &backup {
                Some(_) => {
                    rfd::AsyncFileDialog::new()
                        .set_title("Choose a new or empty folder to restore the mail into")
                        .pick_folder()
                        .await
                }
                None => None,
            };
            let message = match (backup, target) {
                (Some(backup), Some(target)) => Some(
                    match core
                        .restore_local_account(
                            backup.path().to_path_buf(),
                            target.path().to_path_buf(),
                        )
                        .await
                    {
                        Ok(email) => UiMessage::detail("Local mail restored as {}.", email),
                        Err(error) => {
                            UiMessage::detail("Could not restore local mail: {}", error)
                        }
                    },
                ),
                _ => None,
            };
            let _ = weak.upgrade_in_event_loop(move |app| {
                busy.store(false, Ordering::Relaxed);
                match message {
                    Some(message) => app.set_sync_status(message),
                    None => app.set_sync_status(UiMessage::plain("Restore cancelled.")),
                }
            });
        });
    });

    let app_weak = app.as_weak();
    let state_for_newsrc = Rc::clone(state);
    let runtime_for_newsrc = Rc::clone(runtime);
    let documents_for_newsrc = documents.clone();
    let paths_for_newsrc = paths.clone();
    app.on_export_newsrc(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(core) = state_for_newsrc.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain(
                "Local data storage is unavailable. Retry startup.",
            ));
            return;
        };
        let text = match runtime_for_newsrc.block_on(core.export_newsrc()) {
            Ok(Some(text)) => text,
            Ok(None) => {
                app.set_sync_status(UiMessage::plain(
                    "You have no newsgroup subscriptions to export.",
                ));
                return;
            }
            Err(error) => {
                app.set_sync_status(UiMessage::detail(
                    "Could not export newsgroups: {}",
                    error,
                ));
                return;
            }
        };
        let dialog = documents::DocumentDialog {
            title: translated(&app, &UiMessage::plain("Export newsgroups")).to_string(),
            filter: Some((
                translated(&app, &UiMessage::plain("Newsgroup list")).to_string(),
                &["newsrc"],
            )),
        };
        let request = export_document_bytes(
            documents_for_newsrc.clone(),
            paths_for_newsrc.temp_dir(),
            text.into_bytes(),
            "rustmail.newsrc".to_owned(),
            dialog,
        );
        let app_weak = app.as_weak();
        documents::run_request(&runtime_for_newsrc, request, move |result| {
            let Some(app) = app_weak.upgrade() else {
                return;
            };
            match result {
                Ok(true) => app.set_sync_status(UiMessage::plain("Newsgroups exported.")),
                Ok(false) => {}
                Err(error) => app.set_sync_status(UiMessage::detail(
                    "Could not export newsgroups: {}",
                    error,
                )),
            }
        });
    });

    let app_weak = app.as_weak();
    let state_for_task_export = Rc::clone(state);
    let runtime_for_task_export = Rc::clone(runtime);
    let documents_for_task_export = documents.clone();
    let paths_for_task_export = paths.clone();
    let task_transfer_busy = Rc::new(Cell::new(false));
    let busy_for_task_export = Rc::clone(&task_transfer_busy);
    app.on_export_tasks(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if busy_for_task_export.get() {
            return;
        }
        let Some(core) = state_for_task_export.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain(
                "Local data storage is unavailable. Retry startup.",
            ));
            return;
        };
        let json = match runtime_for_task_export.block_on(core.file_core().task_export_json()) {
            Ok(json) => json,
            Err(error) => {
                app.set_sync_status(UiMessage::detail("Could not export tasks: {}", error));
                return;
            }
        };
        let name = format!("rustmail-tasks-{}.json", Local::now().format("%Y-%m-%d"));
        let dialog = documents::DocumentDialog {
            title: translated(&app, &UiMessage::plain("Export tasks")).to_string(),
            filter: Some((
                translated(&app, &UiMessage::plain("Rustmail tasks")).to_string(),
                &["json"],
            )),
        };
        let request = export_document_bytes(
            documents_for_task_export.clone(),
            paths_for_task_export.temp_dir(),
            json.into_bytes(),
            name,
            dialog,
        );
        let app_weak = app.as_weak();
        let busy = Rc::clone(&busy_for_task_export);
        busy.set(true);
        documents::run_request(&runtime_for_task_export, request, move |result| {
            busy.set(false);
            let Some(app) = app_weak.upgrade() else {
                return;
            };
            match result {
                Ok(true) => app.set_sync_status(UiMessage::plain("Tasks exported.")),
                Ok(false) => {}
                Err(error) => {
                    app.set_sync_status(UiMessage::detail("Could not export tasks: {}", error))
                }
            }
        });
    });

    let app_weak = app.as_weak();
    let state_for_task_import = Rc::clone(state);
    let runtime_for_task_import = Rc::clone(runtime);
    let documents_for_task_import = documents.clone();
    let busy_for_task_import = Rc::clone(&task_transfer_busy);
    app.on_import_tasks(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if busy_for_task_import.get() {
            return;
        }
        let Some(core) = state_for_task_import.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain(
                "Local data storage is unavailable. Retry startup.",
            ));
            return;
        };
        let dialog = documents::DocumentDialog {
            title: translated(&app, &UiMessage::plain("Import tasks")).to_string(),
            filter: Some((
                translated(&app, &UiMessage::plain("Rustmail tasks")).to_string(),
                &["json"],
            )),
        };
        let request = documents_for_task_import.import_with(dialog);
        let app_weak = app.as_weak();
        let runtime = Rc::clone(&runtime_for_task_import);
        let busy = Rc::clone(&busy_for_task_import);
        busy.set(true);
        documents::run_request(&runtime_for_task_import, request, move |imported| {
            busy.set(false);
            let Some(app) = app_weak.upgrade() else {
                return;
            };
            let document = match imported {
                Ok(Some(document)) => document,
                Ok(None) => return,
                Err(error) => {
                    app.set_sync_status(UiMessage::detail("Could not import tasks: {}", error));
                    return;
                }
            };
            let result = read_task_file(document.path()).and_then(|json| {
                runtime
                    .block_on(core.file_core().task_import_json(&json))
                    .map_err(|error| error.to_string())
            });
            app.set_sync_status(match result {
                Ok(report) => UiMessage::three_arguments(
                    "Imported {} tasks; {} skipped as already present; {} projects added.",
                    report.tasks_created.to_string(),
                    report.tasks_skipped.to_string(),
                    report.projects_created.to_string(),
                ),
                Err(error) => UiMessage::detail("Could not import tasks: {}", error),
            });
        });
    });

    let app_weak = app.as_weak();
    let state_for_backup_import = Rc::clone(state);
    let runtime_for_backup_import = Rc::clone(runtime);
    let documents_for_backup_import = documents.clone();
    let importing_backup = Rc::new(Cell::new(false));
    let sealed_for_import = Rc::clone(&sealed_backup);
    app.on_import_account_backup(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        // A second click while the picker is open would apply two backups.
        if importing_backup.get() {
            return;
        }
        let Some(core) = state_for_backup_import.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain(
                "Local data storage is unavailable. Retry startup.",
            ));
            return;
        };
        // The import keeps its synchronous shape on the UI thread so the
        // existing state updates stay on the main loop.
        let dialog = backup_dialog(&app, UiMessage::plain("Import Rustmail account backup"));
        let request = documents_for_backup_import.import_with(dialog);
        let app_weak = app.as_weak();
        let state = Rc::clone(&state_for_backup_import);
        let runtime = Rc::clone(&runtime_for_backup_import);
        let importing = Rc::clone(&importing_backup);
        let sealed = Rc::clone(&sealed_for_import);
        importing.set(true);
        documents::run_request(&runtime_for_backup_import, request, move |imported| {
            importing.set(false);
            let Some(app) = app_weak.upgrade() else {
                return;
            };
            let document = match imported {
                Ok(Some(document)) => document,
                Ok(None) => return,
                Err(error) => {
                    app.set_sync_status(UiMessage::detail("Could not import backup: {}", error));
                    return;
                }
            };
            match read_account_backup(document.path()) {
                Ok(bytes) if rustmail_core::vault::is_sealed_export(&bytes) => {
                    *sealed.borrow_mut() = Some(bytes);
                    app.global::<crate::VaultUi>().set_secret_for(2);
                }
                Ok(bytes) => {
                    import_account_backup_bytes(&app, bytes, &core, &state, &runtime)
                }
                Err(error) => {
                    app.set_sync_status(UiMessage::detail("Could not import backup: {}", error))
                }
            }
        });
    });

    let (data_reset_raw_tx, data_reset_rx) = bounded_ui_channel::<Result<(), String>>();
    let data_reset_tx = UiSender::new(
        data_reset_raw_tx,
        UiWake::new(app.as_weak(), |app| app.invoke_drain_data_reset_updates()),
    );
    let data_reset_rx = Rc::new(RefCell::new(data_reset_rx));
    let data_reset_app = app.as_weak();
    let data_reset_state = Rc::clone(state);
    let data_reset_contacts = Rc::clone(contact_state);
    let data_reset_contacts_loaded = Rc::clone(contacts_loaded);
    let data_reset_contacts_loading = Rc::clone(contacts_loading);
    let data_reset_contact_generation = Rc::clone(contact_load_generation);
    let data_reset_calendar = Rc::clone(calendar_state);
    let data_reset_runtime = Rc::clone(runtime);
    app.on_drain_data_reset_updates(move || {
        while let Ok(update) = data_reset_rx.borrow_mut().try_recv() {
            let Some(app) = data_reset_app.upgrade() else {
                return;
            };
            match update {
                Ok(()) => {
                    {
                        let mut state = data_reset_state.borrow_mut();
                        state.connected_accounts.clear();
                        state.account_configs.clear();
                        state.account_presentation = AccountPresentationSettings::default();
                        state.calendar_connections.clear();
                        state.messages.clear();
                        state.mailboxes.clear();
                        state.unified_mailboxes.clear();
                        state.inbox_count = 0;
                        state.next_cursor = None;
                        state.selected_id = None;
                        state.rendered_id = None;
                        state.using_core = true;
                        state.mark_read_on_open = true;
                        crate::read_delay::set(0);
                    }
                    refresh_connected_accounts(&app, &data_reset_state);
                    let _ = render_current(&app, &data_reset_state, &data_reset_runtime);
                    {
                        let mut contacts = data_reset_contacts.borrow_mut();
                        contacts.contacts.clear();
                        contacts.selected_id = None;
                        contacts.query.clear();
                        contacts.scope = "All contacts".to_owned();
                        contacts.page = 1;
                        contacts.next_cursor = None;
                        contacts.total_count = 0;
                        contacts.favorite_count = 0;
                        contacts.account_counts.clear();
                        contacts.editing_new = false;
                        contacts.using_core = true;
                    }
                    data_reset_contact_generation
                        .set(data_reset_contact_generation.get().wrapping_add(1));
                    data_reset_contacts_loaded.set(true);
                    data_reset_contacts_loading.set(false);
                    app.set_contact_loading_more(false);
                    app.set_contact_list_revision(app.get_contact_list_revision().wrapping_add(1));
                    apply_contact_directory(&app, &data_reset_contacts);
                    let today = Local::now().date_naive();
                    {
                        let mut calendar = data_reset_calendar.borrow_mut();
                        calendar.events.clear();
                        calendar.selected_date = today;
                        calendar.visible_month = first_of_month(today);
                    }
                    apply_calendar(&app, &data_reset_calendar.borrow(), today);
                    app.set_theme_mode("system".into());
                    app.global::<MessageColors>().set_preference("system".into());
                    app.set_monochrome_sidebar_icons(false);
                    app.global::<crate::WindowChrome>().set_reverse_scroll(false);
                    crate::window_chrome::set_reverse_scroll(false);
                    app.global::<crate::MotionSettings>().set_enabled(true);
                    app.global::<crate::WindowChrome>().set_reduce_motion(false);
                    app.global::<crate::WindowChrome>().set_conversation_view(true);
                    app.global::<crate::WindowChrome>().set_spelling_enabled(true);
                    crate::spelling::set_enabled(true);
                    crate::spelling::set_languages("");
                    app.global::<crate::WindowChrome>().set_spelling_languages("".into());
                    app.global::<crate::WindowChrome>().set_send_plain_text(false);
                    app.global::<crate::WindowChrome>()
                        .set_empty_trash_on_exit(false);
                    if let Some(core) = data_reset_state.borrow().core.clone() {
                        core.set_grouping(rustmail_core::models::MailGrouping::Conversations);
                    }
                    app.global::<crate::WindowChrome>().set_text_size("system".into());
                    crate::date_style::set("system", "system", false);
                    app.global::<crate::WindowChrome>().set_date_order("system".into());
                    app.global::<crate::WindowChrome>().set_clock_format("system".into());
                    app.global::<crate::WindowChrome>()
                        .set_cross_account_drop_moves(false);
                    app.set_show_avatars(true);
                    app.global::<crate::ListDensityUi>().set_comfortable(false);
                    app.global::<crate::ListDensityUi>().set_oldest_first(false);
                    app.global::<crate::CornerUi>().set_index(0);
                    app.global::<crate::ReceiptUi>().set_hide(false);
                    app.global::<crate::MarkAllUi>().set_skip(false);
                    app.global::<crate::ShareLinkUi>().set_expiry_days("14".into());
                    app.global::<crate::ShareLinkUi>().set_password(true);
                    app.global::<crate::SidebarWidthUi>().set_width(230.0);
                    app.set_show_account_markers(false);
                    app.set_workspace_layout("default".into());
                    app.set_workspace_list_pane_width(MIN_WORKSPACE_LIST_PANE_WIDTH as f32);
                    app.set_notifications_enabled(true);
                    app.set_notification_sound_enabled(true);
                    app.set_notification_scope("important".into());
                    app.set_sync_interval_minutes(5);
                    app.set_mark_read_on_open(true);
                    app.set_work_offline(false);
                    app.set_remote_images_enabled(false);
                    app.set_close_to_tray(false);
                    crate::window_chrome::apply_preference(
                        &app,
                        crate::window_chrome::WindowFrame::System,
                    );
                    app.global::<TabsUi>().invoke_reset();
                    app.invoke_cancel_storage_usage();
                    app.set_storage_loaded(false);
                    app.set_storage_usage(ModelRc::default());
                    app.invoke_load_storage_usage();
                    app.set_sync_status(UiMessage::plain(
                        "All local Rustmail data was deleted.",
                    ));
                }
                Err(error) => app.set_sync_status(UiMessage::detail(
                    "Could not delete all local data: {}",
                    error,
                )),
            }
        }
    });

    let app_weak = app.as_weak();
    let state_for_data_reset = Rc::clone(state);
    let runtime_for_data_reset = Rc::clone(runtime);
    app.on_delete_all_data(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(core) = state_for_data_reset.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain(
                "Local data storage is unavailable. Retry startup.",
            ));
            return;
        };
        app.set_sync_status(UiMessage::plain("Deleting local accounts and cached data…"));
        let updates = data_reset_tx.clone();
        runtime_for_data_reset.spawn(async move {
            let result = core.delete_all_local_data().await;
            let _ = updates.send(result).await;
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_scan_lifetime_follows_settings_visibility() {
        use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
        struct Headless(Rc<MinimalSoftwareWindow>);
        impl slint::platform::Platform for Headless {
            fn create_window_adapter(
                &self,
            ) -> Result<Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError> {
                Ok(self.0.clone())
            }
        }
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(Headless(window))).unwrap();
        let app = AppWindow::new().unwrap();
        let calls = Rc::new(RefCell::new(Vec::new()));
        let loads = calls.clone();
        app.on_load_storage_usage(move || loads.borrow_mut().push("load"));
        let cancellations = calls.clone();
        app.on_cancel_storage_usage(move || cancellations.borrow_mut().push("cancel"));
        slint::platform::update_timers_and_animations();
        calls.borrow_mut().clear();

        app.set_settings_open(true);
        slint::platform::update_timers_and_animations();
        assert!(calls.borrow().is_empty());
        app.set_settings_tab("Data".into());
        slint::platform::update_timers_and_animations();
        app.set_settings_open(false);
        slint::platform::update_timers_and_animations();
        app.set_settings_open(true);
        slint::platform::update_timers_and_animations();
        app.set_settings_tab("About".into());
        slint::platform::update_timers_and_animations();
        assert_eq!(*calls.borrow(), ["load", "cancel", "load", "cancel"]);
    }

    #[test]
    fn storage_scan_counts_app_data_by_category_and_honors_cancellation() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::new(root.path().join("data"), root.path().join("cache"));
        for directory in [
            paths.mail_dir(1),
            paths.attachments_dir(1),
            paths.draft_attachments_dir(),
            paths.files_cache_dir(1),
        ] {
            std::fs::create_dir_all(directory).unwrap();
        }
        std::fs::write(paths.mail_dir(1).join("message.eml"), [0; 11]).unwrap();
        std::fs::write(paths.attachments_dir(1).join("received.bin"), [0; 13]).unwrap();
        std::fs::write(paths.draft_attachments_dir().join("draft.bin"), [0; 17]).unwrap();
        std::fs::write(paths.files_cache_dir(1).join("offline.bin"), [0; 19]).unwrap();
        std::fs::write(paths.db_file(), [0; 23]).unwrap();
        std::fs::write(paths.data_dir.join("settings.json"), [0; 29]).unwrap();
        std::fs::write(paths.warm_start_file(), [0; 31]).unwrap();

        let generation = AtomicU64::new(7);
        let scan = scan_storage(&paths, &generation, 7).unwrap();
        assert_eq!(scan.bytes, [11, 30, 19, 23, 60]);
        assert_eq!(scan.unreadable_entries, 0);
        assert!(scan_storage(&paths, &generation, 6).is_none());
    }

    #[test]
    fn storage_scan_counts_overlapping_roots_once() {
        for nesting in 0..3 {
            let root = tempfile::tempdir().unwrap();
            let outer = root.path().join("outer");
            let inner = outer.join("inner");
            let paths = match nesting {
                0 => Paths::new(outer, inner),
                1 => Paths::new(inner, outer),
                _ => Paths::new(outer.clone(), outer),
            };
            std::fs::create_dir_all(paths.mail_dir(1)).unwrap();
            std::fs::create_dir_all(paths.attachments_dir(1)).unwrap();
            std::fs::write(paths.mail_dir(1).join("mail.eml"), [0; 11]).unwrap();
            std::fs::write(paths.attachments_dir(1).join("attachment"), [0; 13]).unwrap();
            std::fs::write(paths.db_file(), [0; 17]).unwrap();
            let scan = scan_storage(&paths, &AtomicU64::new(0), 0).unwrap();
            assert_eq!(scan.bytes, [11, 13, 0, 17, 0]);
        }
    }

    #[cfg(unix)]
    #[test]
    fn storage_scan_skips_symlinks_and_cycles() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::for_tests(root.path());
        std::fs::create_dir_all(paths.mail_dir(1)).unwrap();
        let file = paths.mail_dir(1).join("mail.eml");
        std::fs::write(&file, [0; 11]).unwrap();
        std::os::unix::fs::symlink(&file, paths.data_dir.join("alias")).unwrap();
        std::os::unix::fs::symlink(&paths.data_dir, paths.data_dir.join("cycle")).unwrap();
        let scan = scan_storage(&paths, &AtomicU64::new(0), 0).unwrap();
        assert_eq!(scan.bytes, [11, 0, 0, 0, 0]);
        assert_eq!(scan.unreadable_entries, 0);
    }

    #[test]
    fn storage_database_category_requires_exact_database_or_sidecar() {
        for name in [
            "rustmail.db",
            "rustmail-calendar.db-wal",
            "rustmail-files.db-shm",
            "rustmail.db-journal",
        ] {
            assert_eq!(
                storage_category(StorageRoot::Data, name.as_ref()),
                STORAGE_DATABASES
            );
        }
        for name in [
            "rustmail.db.backup",
            "rustmail-files.db-old",
            "other/rustmail.db",
        ] {
            assert_eq!(
                storage_category(StorageRoot::Data, name.as_ref()),
                STORAGE_OTHER
            );
        }
    }

    #[test]
    fn storage_rows_are_finite_for_empty_and_uneven_usage() {
        let empty = storage_rows(&StorageScan::default());
        assert!(
            empty
                .iter()
                .all(|row| row.fraction == 0.0 && row.offset == 0.0)
        );
        let scan = StorageScan {
            bytes: [1, 0, 999, 0, 0],
            unreadable_entries: 0,
        };
        let rows = storage_rows(&scan);
        assert!((rows[0].fraction - 0.001).abs() < 0.000001);
        assert!((rows[2].offset - 0.001).abs() < 0.000001);
        assert!((rows[4].offset - 1.0).abs() < 0.000001);
    }

    #[test]
    fn storage_size_uses_binary_units() {
        assert_eq!(format_storage_size(0), "0 B");
        assert_eq!(format_storage_size(1536), "1.5 KB");
        assert_eq!(format_storage_size(3 * 1024 * 1024), "3.0 MB");
        assert_eq!(format_storage_size(5 * 1024 * 1024 * 1024), "5.00 GB");
    }

    #[test]
    fn portable_profiles_distinguish_legacy_backups_from_explicit_unassignment() {
        let emails = HashSet::from(["alice@example.org".to_owned()]);
        let legacy = serde_json::json!({ "preferences": {} });
        assert!(portable_mail_profiles(&legacy, &emails).unwrap().is_none());

        let explicit_empty = serde_json::json!({
            "preferences": { "mailProfiles": [] }
        });
        assert_eq!(
            portable_mail_profiles(&explicit_empty, &emails)
                .unwrap()
                .unwrap()
                .len(),
            0
        );
    }

    #[test]
    fn portable_profiles_reject_cross_backup_and_duplicate_membership() {
        let emails = HashSet::from(["alice@example.org".to_owned(), "bob@example.org".to_owned()]);
        let duplicate = serde_json::json!({
            "preferences": { "mailProfiles": [
                { "name": "Work", "color": "#3B82F6", "accountEmails": ["alice@example.org"] },
                { "name": "Personal", "color": "#EA580C", "accountEmails": ["ALICE@example.org"] }
            ] }
        });
        assert!(portable_mail_profiles(&duplicate, &emails).is_err());

        let outside = serde_json::json!({
            "preferences": { "mailProfiles": [
                { "name": "Work", "color": "#3B82F6", "accountEmails": ["mallory@example.org"] }
            ] }
        });
        assert!(portable_mail_profiles(&outside, &emails).is_err());
    }

    #[test]
    fn portable_account_colors_are_optional_validated_and_normalized() {
        let emails = HashSet::from(["work@example.com".to_owned()]);
        let legacy = serde_json::json!({ "preferences": {} });
        assert!(portable_account_colors(&legacy, &emails).unwrap().is_none());

        let valid = serde_json::json!({
            "preferences": {
                "accountColors": { " Work@Example.com ": "#f97316" }
            }
        });
        let colors = portable_account_colors(&valid, &emails).unwrap().unwrap();
        assert_eq!(
            colors.get("work@example.com").map(String::as_str),
            Some("#f97316")
        );

        let invalid = serde_json::json!({
            "preferences": {
                "accountColors": { "work@example.com": "orange" }
            }
        });
        assert!(portable_account_colors(&invalid, &emails).is_err());

        let outside = serde_json::json!({
            "preferences": {
                "accountColors": { "other@example.com": "#000000" }
            }
        });
        assert!(portable_account_colors(&outside, &emails).is_err());
    }
}
