mod account_controller;
mod system_motion;
mod exchange_controller;
mod account_mail_preferences;
mod filter_rules_controller;
mod user_actions_controller;
#[cfg(test)]
mod account_removal_tests;
mod attachment_controller;
mod attachment_reminder;
#[cfg(desktop)]
mod autostart;
mod browser;
pub use browser::ExternalUrlOpener;
mod calendar;
mod calendar_save;
mod compose_controller;
mod compose_editor;
mod auto_recipients;
mod composer_news;
mod compose_autosave;
mod compose_security;
mod contacts;
mod data_controller;
mod document_preview;
pub mod documents;
mod email_document;
pub mod favicon;
mod files_controller;
mod desktop_notify;
mod scheduled_controller;
mod task_cloud_sync;
mod tasks_controller;
mod tasks_timeline;
mod latest_load;
mod mail;
#[cfg(test)]
mod mail_drop_tests;
mod mail_groups;
mod mail_navigation;
mod mail_render_projection;
mod mail_scope;
mod mail_setup;
mod news_groups;
mod mail_view_model;
mod mail_work;
mod message_appearance;
mod oauth_browser;
#[cfg(test)]
mod on_screen_surface_tests;
pub mod pdf_preview;
pub mod platform;
mod preview_controls;
mod reader_clipboard;
#[cfg(test)]
mod reader_validation;
#[cfg(test)]
mod screenshot_account_form;
#[cfg(test)]
mod screenshot_email;
#[cfg(test)]
mod screenshot_frameless;
#[cfg(test)]
mod screenshot_fixture;
#[cfg(test)]
mod screenshot_traffic_lights;
mod remote;
mod renderer;
mod renderer_input_controller;
mod renderer_preferences;
mod retained_model;
mod rich_compose;
mod settings_controller;
mod sidebar_model;
#[cfg(desktop)]
mod date_style;
mod mailto;
mod saved_searches;
mod template_variables;
mod single_instance;
mod ai_controller;
mod dav_detect;
mod mcp_controller;
mod memory_trim;
mod vault_service;
mod refresh_cooldown;
mod timing;
mod contact_directory;
mod gpg_keys;
mod thunderbird_import;
mod attachment_open;
mod clipboard_clear;
mod qubes_preview;
mod qubes_settings;
mod claws_import;
mod share_links;
mod contact_import;
mod mail_stats;
mod folder_sync;
mod message_window;
mod window_sizes;
mod default_mail_app;
mod list_density;
mod read_delay;
pub use mcp_controller::run_mcp_bridge_if_requested;
pub use memory_trim::configure_allocator;
pub use vault_service::run_vault_service_if_requested;
mod auto_replies;
mod composer_quote;
mod composer_window;
mod spelling;
mod profile_lock;
mod quit;
mod risk_controller;
mod startup;
mod startup_metrics;
mod tabs;
mod theme;
mod ui_dispatch;
mod ui_message;
mod window_chrome;
mod window_controller;

slint::include_modules!();

mod tray_ui {
    include!(concat!(env!("OUT_DIR"), "/tray.rs"));
}

use account_controller::*;
#[cfg(test)]
use calendar::start_of_week;
use calendar::{
    LocalCalendarState, RepeatForm, apply_calendar, find_occurrence, first_of_month,
    free_busy_summary, refresh_calendar_events, repeat_form_from_rrule,
};
use chrono::{Duration as ChronoDuration, Local, NaiveDate, TimeZone};
use compose_controller::*;
use compose_editor::{ComposeEditorStyle, LazyComposeEditor, RenderedComposeEditor};
use contacts::{
    ContactDirectoryState, apply_contact_directory, apply_contact_rows, clear_contact_form,
};
use data_controller::register_data_management_callbacks;
use favicon::{
    FaviconImage, FaviconImages, FaviconLoader, ProfileAvatarImages, ProfileAvatarLoader,
    physical_pixel_side,
};
use rustmail_core::config::Paths;
#[cfg(test)]
use rustmail_core::models::ThreadCursor;
use rustmail_core::models::{
    Account, AccountConfig, AddPasswordAccountArgs, CalendarConnection, CardDavConnection,
    ContactRecord, ContactRecordCursor, ContactRecordPage, DraftAttachmentIn,
    Label, MailProfile, MailProtocol, Provider, Settings, Snippet,
};
#[cfg(test)]
use mail::fixture_messages;
use mail::{
    ComposeMessage, ComposeSource, CoreMailSource, MailCursor, MailMessage, MailboxEntry,
    display_preview,
};
use mail_groups::{
    MailGroupState, mail_group_key, mail_list_entry_key, project_mail_list, same_mail_list_entry,
};
use mail_render_projection::*;
use mail_scope::{Scope, StandardMailbox};
use mail_view_model::*;
use renderer::{GpuEmailRenderer, RenderedEmail};
use renderer_input_controller::register_renderer_input_callbacks;
use rich_compose::{ComposeSelection, RichComposeDocument};
use settings_controller::register_settings_preference_callbacks;
use sidebar_model::{SidebarAnimation, SidebarModel, refresh_sidebar, refresh_sidebar_with_motion};
use slint::{DataTransfer, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, Timer, VecModel};
use startup::{
    PendingCoreUpdates, StartupCalendarSnapshot, StartupSnapshot, StartupUpdate,
    WarmStartCacheWriter, WarmStartProjection, WarmStartSnapshot, apply_settings,
    apply_warm_start_snapshot, load_startup_calendar_snapshot, load_startup_mail_metadata,
    load_startup_snapshot, load_warm_start_snapshot, spawn_core_event_listener,
};
use startup_metrics::StartupMetrics;
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    path::PathBuf,
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::mpsc::error::TryRecvError;
use ui_dispatch::{UiSender, UiWake, bounded_ui_channel};
use ui_message::{AppWindowMessages, UiMessage, translated};
use window_controller::{
    create_and_register_window_lifecycle, register_window_preference_callbacks,
};

const PAGE_SIZE: usize = 25;
const FAVICON_CONCURRENCY: usize = 4;
const MAX_FAVICON_CACHE_ENTRIES: usize = 256;
const MAX_FAVICON_CACHE_BYTES: usize = 8 * 1024 * 1024;
const SENDER_AVATAR_SMALL_SIDE: f32 = 28.0;
const SENDER_AVATAR_REGULAR_SIDE: f32 = 38.0;
const ACCOUNT_AVATAR_SMALL_SIDE: f32 = 22.0;
const ACCOUNT_AVATAR_REGULAR_SIDE: f32 = 38.0;
const MAX_COMPOSE_ATTACHMENT_BYTES: u64 = 25 * 1024 * 1024;
const MAX_COMPOSE_ATTACHMENT_FILES: usize = 20;

fn favicon_retry_delay(attempts: u8) -> Duration {
    let exponent = attempts.saturating_sub(1).min(6);
    Duration::from_secs((60_u64 << exponent).min(60 * 60))
}

fn favicon_bytes(images: &FaviconImages) -> usize {
    images
        .small
        .pixels
        .len()
        .saturating_add(images.regular.pixels.len())
}

fn insert_bounded_favicon_result(
    icons: &mut HashMap<String, FaviconImages>,
    missing: &mut HashSet<String>,
    domain: String,
    result: Option<FaviconImages>,
) {
    insert_bounded_favicon_result_with_limits(
        icons,
        missing,
        domain,
        result,
        MAX_FAVICON_CACHE_ENTRIES,
        MAX_FAVICON_CACHE_BYTES,
    );
}

fn insert_bounded_favicon_result_with_limits(
    icons: &mut HashMap<String, FaviconImages>,
    missing: &mut HashSet<String>,
    domain: String,
    mut result: Option<FaviconImages>,
    max_entries: usize,
    max_bytes: usize,
) {
    icons.remove(&domain);
    missing.remove(&domain);
    if max_entries == 0 {
        return;
    }

    if result
        .as_ref()
        .is_some_and(|images| favicon_bytes(images) > max_bytes)
    {
        result = None;
    }
    let incoming_bytes = result.as_ref().map_or(0, favicon_bytes);
    let mut retained_bytes = icons.values().map(favicon_bytes).sum::<usize>();
    while icons.len().saturating_add(missing.len()) >= max_entries
        || retained_bytes.saturating_add(incoming_bytes) > max_bytes
    {
        // Byte pressure must evict a decoded raster. For entry-count pressure,
        // discard a negative lookup first so successfully loaded brand marks
        // remain warm as the user pages through mail.
        let byte_pressure = retained_bytes.saturating_add(incoming_bytes) > max_bytes;
        if !byte_pressure && let Some(victim) = missing.iter().next().cloned() {
            missing.remove(&victim);
            continue;
        }
        let Some(victim) = icons.keys().next().cloned() else {
            break;
        };
        if let Some(removed) = icons.remove(&victim) {
            retained_bytes = retained_bytes.saturating_sub(favicon_bytes(&removed));
        }
    }

    if let Some(images) = result {
        icons.insert(domain, images);
    } else if max_entries > 0 {
        missing.insert(domain);
    }
}

fn paged_visible_count(page: usize, total: usize) -> usize {
    page.saturating_mul(PAGE_SIZE).min(total)
}

/// Reconcile a retained Slint model by stable row id.
///
/// Keeping the same `VecModel` lets `ListView` retain its virtualization and
/// scroll anchor. The common pagination path is one batched tail insertion;
/// live updates near the top use granular insert/remove notifications so the
/// row currently under the pointer does not move on screen.
fn reconcile_model_rows<T>(model: &VecModel<T>, rows: Vec<T>, key: impl Fn(&T) -> i32)
where
    T: Clone + PartialEq + 'static,
{
    reconcile_model_rows_by(model, rows, key, PartialEq::eq);
}

fn reconcile_model_rows_by<T: Clone + 'static, K: Eq + std::hash::Hash>(
    model: &VecModel<T>,
    rows: Vec<T>,
    key: impl Fn(&T) -> K,
    same: impl Fn(&T, &T) -> bool,
) {
    let current_len = model.row_count();

    if rows.is_empty() {
        if current_len != 0 {
            model.clear();
        }
        return;
    }
    if current_len == 0 {
        model.extend(rows);
        return;
    }

    // Most refreshes keep the same row IDs. Inspect one old row at a time so
    // their strings/images are not all cloned into a second retained vector.
    let common_len = current_len.min(rows.len());
    let mut changed = Vec::new();
    let mut shared_prefix = 0;
    for (index, row) in rows.iter().take(common_len).enumerate() {
        let old = model.row_data(index).expect("index is within row_count");
        if key(&old) != key(row) {
            break;
        }
        if !same(&old, row) {
            changed.push(index);
        }
        shared_prefix += 1;
    }
    if shared_prefix == common_len {
        for index in changed {
            model.set_row_data(index, rows[index].clone());
        }
        if rows.len() > current_len {
            model.extend(rows[current_len..].iter().cloned());
        } else {
            for index in (rows.len()..current_len).rev() {
                model.remove(index);
            }
        }
        return;
    }

    // Only row identities are needed for reordering. Keeping whole rows here
    // would deep-clone every retained string and selected body until refresh
    // completes.
    let mut current_keys = model.iter().map(|row| key(&row)).collect::<Vec<_>>();
    // Unrelated result sets should reset in one notification. Related sets
    // (new mail inserted, a thread removed, or rows reordered) are edited by
    // id so Slint can keep the visible delegate anchored.
    let current_ids = current_keys.iter().collect::<HashSet<_>>();
    let overlap = rows
        .iter()
        .filter(|row| current_ids.contains(&key(row)))
        .count();
    if overlap.saturating_mul(2) < current_keys.len().min(rows.len()) {
        model.set_vec(rows);
        return;
    }

    let mut index = 0;
    while index < rows.len() {
        if index >= current_keys.len() {
            model.extend(rows[index..].iter().cloned());
            break;
        }
        if current_keys[index] == key(&rows[index]) {
            let old = model.row_data(index).expect("index is within row_count");
            if !same(&old, &rows[index]) {
                model.set_row_data(index, rows[index].clone());
            }
            index += 1;
            continue;
        }
        if let Some(relative) = current_keys[index + 1..]
            .iter()
            .position(|old_key| *old_key == key(&rows[index]))
        {
            let found = index + 1 + relative;
            for _ in index..found {
                current_keys.remove(index);
                model.remove(index);
            }
        } else {
            current_keys.insert(index, key(&rows[index]));
            model.insert(index, rows[index].clone());
        }
    }
    while current_keys.len() > rows.len() {
        current_keys.pop();
        model.remove(current_keys.len());
    }
}

#[derive(Clone)]
struct ComposeFile {
    path: PathBuf,
    filename: String,
    size: u64,
    /// Host-owned import copy behind `path`. Removing the attachment or
    /// clearing the composer releases it; drafts and sends stage the file in
    /// Core first.
    _import: Option<Rc<documents::ImportedDocument>>,
}

struct FaviconUpdate {
    domain: String,
    pixel_sides: (u32, u32),
    generation: u64,
    result: Result<Option<FaviconImages>, String>,
}

#[derive(Clone, Copy)]
struct FaviconRetry {
    attempts: u8,
    retry_at: Instant,
}

struct ProfileAvatarUpdate {
    account_id: i64,
    source_url: String,
    pixel_sides: (u32, u32),
    images: Option<ProfileAvatarImages>,
}

struct SyncUpdate {
    result: Result<(), String>,
    metadata: Option<mail::MailMetadata>,
}

struct ComposeSendUpdate {
    action_id: i64,
    result: Result<(), String>,
}

struct MailListUpdate {
    view_generation: u64,
    scope: Scope,
    query: String,
    kind: MailListUpdateKind,
    result: Result<mail::MailPage, String>,
}

enum MailListUpdateKind {
    Refresh,
    Pagination { cursor: MailCursor, generation: u64 },
}

struct MailMetadataUpdate {
    result: Result<mail::MailMetadata, String>,
}

struct FolderMutationUpdate {
    message: UiMessage,
    metadata: Option<mail::MailMetadata>,
    reveal_parent_id: Option<i64>,
}

struct MessageLoadUpdate {
    generation: u64,
    id: i32,
    result: Result<mail::MailConversation, String>,
}

struct ContactLoadUpdate {
    scope: String,
    query: String,
    cursor: Option<ContactRecordCursor>,
    generation: u64,
    result: Result<ContactRecordPage, String>,
}

fn spawn_contact_page(
    runtime: &tokio::runtime::Runtime,
    core: CoreMailSource,
    updates: UiSender<ContactLoadUpdate>,
    scope: String,
    query: String,
    cursor: Option<ContactRecordCursor>,
    generation: u64,
) {
    runtime.spawn(async move {
        let result = core
            .load_contact_page(
                scope.clone(),
                query.clone(),
                cursor.clone(),
                PAGE_SIZE as i64,
            )
            .await;
        let _ = updates
            .send(ContactLoadUpdate {
                scope,
                query,
                cursor,
                generation,
                result,
            })
            .await;
    });
}

struct UiTaskUpdate {
    message: UiMessage,
    accounts: Option<mail::AccountSnapshot>,
    account_removal: Option<AccountRemovalUpdate>,
    calendar_connections: Option<Vec<CalendarConnection>>,
    carddav_connections: Option<Vec<CardDavConnection>>,
    calendar_error: Option<(i64, Option<String>)>,
    clear_account_form: bool,
    finishes_account_setup: bool,
    finishes_oauth: bool,
    close_to_tray: Option<bool>,
}

#[derive(Clone, Default)]
struct AccountPresentationSettings {
    profiles: Vec<MailProfile>,
    show_markers: bool,
    account_colors: HashMap<String, String>,
    account_short_names: HashMap<String, String>,
}

impl AccountPresentationSettings {
    fn from_settings(settings: &Settings) -> Self {
        Self {
            profiles: settings.mail_profiles.clone(),
            show_markers: settings.show_account_badges,
            account_colors: settings.account_colors.clone(),
            account_short_names: settings.account_short_names.clone(),
        }
    }

    fn profile(&self, account_id: i64) -> Option<&MailProfile> {
        self.profiles
            .iter()
            .find(|profile| profile.account_ids.contains(&account_id))
    }

    fn marker_color(&self, account_id: i64) -> slint::Color {
        let configured = self
            .profile(account_id)
            .map(|profile| profile.color.as_str())
            .or_else(|| {
                self.account_colors
                    .get(&account_id.to_string())
                    .map(String::as_str)
            });
        configured
            .and_then(parse_marker_color)
            .unwrap_or_else(|| fallback_account_color(account_id))
    }

    fn has_account_color(&self, account_id: i64) -> bool {
        self.account_colors.contains_key(&account_id.to_string())
    }

    fn account_label<'a>(&'a self, account_id: i64, fallback: &'a str) -> &'a str {
        self.account_short_names
            .get(&account_id.to_string())
            .map(String::as_str)
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(fallback)
    }

    fn remove_account(&mut self, account_id: i64) {
        for profile in &mut self.profiles {
            profile.account_ids.retain(|id| *id != account_id);
        }
        let key = account_id.to_string();
        self.account_colors.remove(&key);
        self.account_short_names.remove(&key);
    }
}

fn parse_marker_color(value: &str) -> Option<slint::Color> {
    value
        .strip_prefix('#')
        .filter(|hex| hex.len() == 6)
        .and_then(|hex| u32::from_str_radix(hex, 16).ok())
        .map(|rgb| {
            slint::Color::from_rgb_u8(
                ((rgb >> 16) & 0xff) as u8,
                ((rgb >> 8) & 0xff) as u8,
                (rgb & 0xff) as u8,
            )
        })
}

fn fallback_account_color(account_id: i64) -> slint::Color {
    const COLORS: [(u8, u8, u8); 8] = [
        (0x3b, 0x82, 0xf6),
        (0x8b, 0x5c, 0xf6),
        (0x0d, 0x94, 0x88),
        (0xea, 0x58, 0x0c),
        (0xdb, 0x27, 0x77),
        (0x65, 0xa3, 0x0d),
        (0x08, 0x91, 0xb2),
        (0x93, 0x33, 0xea),
    ];
    let (red, green, blue) = COLORS[account_id.unsigned_abs() as usize % COLORS.len()];
    slint::Color::from_rgb_u8(red, green, blue)
}

struct InboxState {
    core: Option<CoreMailSource>,
    email_renderer: Rc<RefCell<GpuEmailRenderer>>,
    use_wgpu: bool,
    using_core: bool,
    messages: Vec<MailMessage>,
    conversation_owner_id: Option<i32>,
    conversation_messages: Vec<MailMessage>,
    conversation_selected_index: usize,
    conversation_rows: Rc<VecModel<ThreadMessageRow>>,
    labels: Vec<Label>,
    email_rows: Rc<VecModel<EmailRow>>,
    mail_list_entries: Rc<VecModel<MailListEntry>>,
    mail_groups: MailGroupState,
    mailboxes: Vec<MailboxEntry>,
    unified_mailboxes: Vec<MailboxEntry>,
    mail_work: Option<mail_work::MailWork>,
    /// What "Undo" on the move bar needs (set by menus and by sidebar drops).
    move_undo: Arc<std::sync::Mutex<Option<rustmail_core::MoveUndo>>>,
    collapsed_folder_ids: HashSet<i64>,
    collapsed_sidebar_sections: HashSet<String>,
    initialized_sidebar_accounts: HashSet<i64>,
    initialized_sidebar_folders: HashSet<i64>,
    sidebar_rows: Rc<SidebarModel>,
    sidebar_animation: Rc<SidebarAnimation>,
    folder_filter: String,
    /// Always visible for `connected_accounts`; write through
    /// [`InboxState::set_scope`] and [`InboxState::set_connected_accounts`].
    scope: Scope,
    query: String,
    search_filter: String,
    inbox_count: usize,
    page: usize,
    next_cursor: Option<MailCursor>,
    selected_id: Option<i32>,
    /// Conversation to select once the next replacing page arrives, for a
    /// tab restored without cached rows.
    pending_selection: Option<i32>,
    /// `pending_selection` must be shown even if the loaded page lacks it.
    pin_pending: bool,
    /// A row added to the list for that reason; it stays while selected.
    pinned_row: Option<MailMessage>,
    /// A reply to start once `pending_selection` has loaded (Reply from task).
    pending_reply: bool,
    /// The task the next reply is written for, so its sent mail is linked.
    pending_reply_task: Option<i64>,
    checked_ids: HashSet<i32>,
    rendered_id: Option<i32>,
    preview_closed: bool,
    favicon_loader: Option<FaviconLoader>,
    favicon_icons: HashMap<String, FaviconImages>,
    favicon_pending: HashSet<String>,
    favicon_missing: HashSet<String>,
    favicon_retry: HashMap<String, FaviconRetry>,
    favicon_pixel_sides: (u32, u32),
    favicon_generation: u64,
    favicon_tx: UiSender<FaviconUpdate>,
    connected_accounts: Vec<Account>,
    account_configs: Vec<AccountConfig>,
    account_presentation: AccountPresentationSettings,
    calendar_connections: Vec<CalendarConnection>,
    carddav_connections: Vec<CardDavConnection>,
    calendar_errors: HashMap<i64, String>,
    profile_avatar_loader: Option<ProfileAvatarLoader>,
    profile_avatar_images: HashMap<i64, ProfileAvatarImages>,
    profile_avatar_pending: HashSet<i64>,
    profile_avatar_missing: HashSet<i64>,
    profile_avatar_pixel_sides: (u32, u32),
    profile_avatar_tx: UiSender<ProfileAvatarUpdate>,
    remote_images_enabled: bool,
    remote_images_override_id: Option<i32>,
    mark_read_on_open: bool,
    /// When an account last finished fetching in this session (UTC ms).
    last_mail_sync_ms: Option<i64>,
    warm_start_cache: WarmStartCacheWriter,
}

#[derive(Debug)]
struct MailDragPayload {
    items: Vec<MailDragItem>,
}

#[derive(Clone, Copy, Debug)]
struct MailDragItem {
    message_id: i32,
    account_id: i32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum MailDropDestination {
    Action(&'static str),
    Folder(i64),
    /// A folder of another account: copy (or move) into a local account.
    CopyTo(i64),
    Label(i64),
    Route(String),
}

fn mail_drag_payload(data: &DataTransfer) -> Option<Rc<MailDragPayload>> {
    data.user_data()?.downcast::<MailDragPayload>().ok()
}

fn mail_operation_ids(
    messages: &[MailMessage],
    checked_ids: &HashSet<i32>,
    trigger_id: i32,
) -> Vec<i32> {
    if checked_ids.contains(&trigger_id) {
        messages
            .iter()
            .filter(|message| checked_ids.contains(&message.id))
            .map(|message| message.id)
            .collect()
    } else {
        vec![trigger_id]
    }
}

/// The provider folder backing one account's standard mailbox, if any.
fn standard_mailbox_folder(
    state: &InboxState,
    account_id: i64,
    mailbox: StandardMailbox,
) -> Option<i64> {
    let scope = Scope::Account {
        account_id,
        mailbox,
    };
    state
        .mailboxes
        .iter()
        .find(|entry| entry.scope == Some(scope) && entry.is_selectable && entry.folder_id >= 0)
        .map(|entry| entry.folder_id)
}

fn resolve_single_mail_drop(
    state: &InboxState,
    item: &MailDragItem,
    target_scope: Scope,
    target_account_id: i32,
    target_folder_id: i32,
) -> Result<(mail::MailTarget, MailDropDestination), String> {
    if !state.using_core || state.core.is_none() {
        return Err("mail account is not ready".to_owned());
    }
    let message = state
        .messages
        .iter()
        .find(|message| message.id == item.message_id)
        .ok_or_else(|| "message is no longer available".to_owned())?;
    let thread_id = message
        .target()
        .ok_or_else(|| "message thread is unavailable".to_owned())?;
    if message.account_id != i64::from(item.account_id) {
        return Err("dragged message account is stale".to_owned());
    }
    if state.scope == target_scope {
        return Err("message is already in this destination".to_owned());
    }

    let destination = match target_scope {
        Scope::Important => MailDropDestination::Route("important".to_owned()),
        Scope::Other => MailDropDestination::Route("other".to_owned()),
        Scope::Label { id: label_id, .. } => {
            let label = state
                .labels
                .iter()
                .find(|label| label.id == label_id)
                .ok_or_else(|| "label destination is no longer available".to_owned())?;
            if let Some(owner_account_id) = label.owner_account_id
                && owner_account_id != message.account_id
            {
                return Err(format!(
                    "this label belongs to another account; choose a label for {}",
                    message.account
                ));
            }
            if message.labels.contains(&label_id) {
                return Err("message already has this label".to_owned());
            }
            if label.is_auto {
                MailDropDestination::Route(format!("label:{label_id}"))
            } else {
                MailDropDestination::Label(label_id)
            }
        }
        Scope::Unified(StandardMailbox::Starred) if !message.starred => {
            MailDropDestination::Action("star")
        }
        Scope::Unified(StandardMailbox::Inbox) if message.folder == "Spam" => {
            MailDropDestination::Action("not_spam")
        }
        Scope::Unified(StandardMailbox::Inbox) if message.folder == "Archive" => {
            MailDropDestination::Action("unarchive")
        }
        Scope::Unified(StandardMailbox::Inbox) if message.folder != "Inbox" => {
            MailDropDestination::Folder(
                standard_mailbox_folder(state, message.account_id, StandardMailbox::Inbox)
                    .ok_or_else(|| "this account has no inbox destination".to_owned())?,
            )
        }
        Scope::Unified(StandardMailbox::Archive) if message.folder != "Archive" => {
            MailDropDestination::Folder(
                standard_mailbox_folder(state, message.account_id, StandardMailbox::Archive)
                    .ok_or_else(|| "this account has no archive destination".to_owned())?,
            )
        }
        Scope::Unified(StandardMailbox::Spam) if message.folder != "Spam" => {
            standard_mailbox_folder(state, message.account_id, StandardMailbox::Spam)
                .ok_or_else(|| "this account has no spam destination".to_owned())?;
            MailDropDestination::Action("spam")
        }
        Scope::Unified(StandardMailbox::Trash) if message.folder != "Trash" => {
            standard_mailbox_folder(state, message.account_id, StandardMailbox::Trash)
                .ok_or_else(|| "this account has no trash destination".to_owned())?;
            MailDropDestination::Action("trash")
        }
        Scope::Unified(_) => {
            return Err("this unified mailbox is not a drop destination".to_owned());
        }
        Scope::Tasks(_) => {
            return Err("a task folder is not a drop destination".to_owned());
        }
        Scope::Folder(_) | Scope::Account { .. } => {
            if i64::from(target_account_id) != message.account_id {
                // Another account: only a Local folders account can keep a
                // copy; the core refuses any other target with the reason.
                let target = state
                    .mailboxes
                    .iter()
                    .find(|mailbox| {
                        !mailbox.is_account
                            && mailbox.account_id == i64::from(target_account_id)
                            && mailbox.scope == Some(target_scope)
                            && mailbox.folder_id == i64::from(target_folder_id)
                    })
                    .ok_or_else(|| "mailbox destination is no longer available".to_owned())?;
                if !target.is_selectable || target.folder_id < 0 {
                    return Err("this mailbox is not a drop destination".to_owned());
                }
                return Ok((thread_id, MailDropDestination::CopyTo(target.folder_id)));
            }
            let target = state
                .mailboxes
                .iter()
                .find(|mailbox| {
                    !mailbox.is_account
                        && mailbox.account_id == message.account_id
                        && mailbox.scope == Some(target_scope)
                        && mailbox.folder_id == i64::from(target_folder_id)
                })
                .ok_or_else(|| "mailbox destination is no longer available".to_owned())?;
            if !target.is_selectable {
                return Err("this mailbox is a hierarchy container".to_owned());
            }
            if target.label == message.folder {
                return Err("message is already in this destination".to_owned());
            }
            // Custom folders are plain moves even when named like a
            // standard mailbox.
            let standard = match target_scope {
                Scope::Account { mailbox, .. } => Some(mailbox),
                _ => None,
            };
            match standard {
                Some(StandardMailbox::Starred) if !message.starred => {
                    MailDropDestination::Action("star")
                }
                Some(StandardMailbox::Inbox) if message.folder == "Spam" => {
                    MailDropDestination::Action("not_spam")
                }
                Some(StandardMailbox::Inbox) if message.folder == "Archive" => {
                    MailDropDestination::Action("unarchive")
                }
                Some(StandardMailbox::Archive) => MailDropDestination::Folder(target.folder_id),
                Some(StandardMailbox::Spam) => MailDropDestination::Action("spam"),
                Some(StandardMailbox::Trash) => MailDropDestination::Action("trash"),
                Some(StandardMailbox::Sent | StandardMailbox::Drafts | StandardMailbox::Starred) => {
                    return Err("this mailbox is not a drop destination".to_owned());
                }
                Some(StandardMailbox::Inbox) | None if target.folder_id >= 0 => {
                    MailDropDestination::Folder(target.folder_id)
                }
                Some(StandardMailbox::Inbox) | None => {
                    return Err("mailbox destination is unavailable".to_owned());
                }
            }
        }
    };

    Ok((thread_id, destination))
}

fn resolve_mail_drop(
    state: &InboxState,
    payload: &MailDragPayload,
    target_scope: Scope,
    target_account_id: i32,
    target_folder_id: i32,
) -> Result<Vec<(i32, mail::MailTarget, MailDropDestination)>, String> {
    if payload.items.is_empty() {
        return Err("no messages were dragged".to_owned());
    }
    payload
        .items
        .iter()
        .map(|item| {
            resolve_single_mail_drop(
                state,
                item,
                target_scope,
                target_account_id,
                target_folder_id,
            )
            .map(|(thread_id, destination)| (item.message_id, thread_id, destination))
        })
        .collect()
}

/// Announce replies that reached tasks: the newest one on the in-app card,
/// and every one natively when the user has notifications on.
fn announce_task_replies(app: &AppWindow, replies: &[startup::TaskReplyUpdate]) {
    let ui = app.global::<TaskReplyUi>();
    let text_of = |reply: &startup::TaskReplyUpdate| match reply.due_today {
        Some(count) => ui.invoke_due_text(i32::try_from(count).unwrap_or(i32::MAX)).to_string(),
        None => reply.title.clone(),
    };
    if let Some(latest) = replies.last() {
        ui.set_task_id(i32::try_from(latest.task_id).unwrap_or(-1));
        ui.set_subject(latest.subject.clone().into());
        ui.set_moved_back(latest.moved_back);
        ui.set_follow_up(latest.follow_up);
        ui.set_due_today(latest.due_today.is_some());
        ui.set_title(text_of(latest).into());
    }
    // The card is enough while the user is looking at the window.
    if !app.get_notifications_enabled() || app.global::<WindowChrome>().get_active() {
        return;
    }
    let sound = app.get_notification_sound_enabled();
    for reply in replies {
        let summary = if reply.due_today.is_some() {
            ui.get_notification_title_due()
        } else if reply.follow_up {
            ui.get_notification_title_follow_up()
        } else if reply.moved_back {
            ui.get_notification_title_moved()
        } else {
            ui.get_notification_title()
        };
        let weak = app.as_weak();
        let task_id = i32::try_from(reply.task_id).unwrap_or(-1);
        let due_today = reply.due_today.is_some();
        let on_click: Box<dyn FnOnce() + Send> = Box::new(move || {
            let _ = weak.upgrade_in_event_loop(move |app| {
                let ui = app.global::<TaskReplyUi>();
                ui.set_task_id(task_id);
                ui.set_due_today(due_today);
                ui.invoke_open();
            });
        });
        desktop_notify::show(
            summary.to_string(),
            if reply.subject.is_empty() {
                text_of(reply)
            } else {
                format!("{}\n{}", reply.title, reply.subject)
            },
            sound,
            Some((
                if reply.due_today.is_some() {
                    ui.get_notification_open_today().to_string()
                } else {
                    ui.get_notification_open().to_string()
                },
                on_click,
            )),
        );
    }
}

/// How many new messages get a notification of their own; more are announced
/// as one "N new messages".
const MAX_INDIVIDUAL_MAIL_NOTICES: usize = 3;

/// Announce fresh inbox mail on the desktop when notifications are on and the
/// window is not the one the person is looking at. A single message gets
/// Mark as read / Archive / Delete buttons (where the notification server
/// shows buttons) and opens the window when clicked.
fn announce_new_mail(
    app: &AppWindow,
    notices: &[rustmail_core::new_mail::NewMailNotice],
    core: Option<mail::CoreMailSource>,
    runtime: &tokio::runtime::Handle,
) {
    if notices.is_empty()
        || !app.get_notifications_enabled()
        || app.global::<WindowChrome>().get_active()
    {
        return;
    }
    let ui = app.global::<NewMailUi>();
    let sound = app.get_notification_sound_enabled();
    // Opening brings the window forward and shows the conversation.
    let open = |label: String, thread_id: Option<i64>| {
        let weak = app.as_weak();
        desktop_notify::NotificationAction {
            id: "default".into(),
            label,
            run: Box::new(move || {
                let _ = weak.upgrade_in_event_loop(move |app| {
                    window_controller::activate(&app, None);
                    if let Some(id) = thread_id.and_then(|id| i32::try_from(id).ok()) {
                        app.global::<NewMailUi>().invoke_open_thread(id);
                    }
                });
            }),
        }
    };
    if notices.len() > MAX_INDIVIDUAL_MAIL_NOTICES {
        let count = i32::try_from(notices.len()).unwrap_or(i32::MAX);
        desktop_notify::show_with_actions(
            ui.get_title().to_string(),
            ui.invoke_many_text(count).to_string(),
            sound,
            vec![open(ui.get_open_label().to_string(), None)],
        );
        return;
    }
    for (index, notice) in notices.iter().enumerate() {
        let mut actions = vec![open(ui.get_open_label().to_string(), Some(notice.thread_id))];
        if let Some(core) = &core {
            for (id, label, kind) in [
                ("mark_read", ui.get_mark_read_label().to_string(), "mark_read"),
                ("archive", ui.get_archive_label().to_string(), "archive"),
                ("delete", ui.get_delete_label().to_string(), "trash"),
            ] {
                let core = core.clone();
                let runtime = runtime.clone();
                let thread_id = notice.thread_id;
                actions.push(desktop_notify::NotificationAction {
                    id: id.into(),
                    label,
                    run: Box::new(move || {
                        runtime.spawn(async move {
                            if let Err(error) = core.perform_message_action(thread_id, kind).await {
                                tracing::debug!("notification action failed: {error}");
                            }
                        });
                    }),
                });
            }
        }
        // Only the first message makes a sound, so a burst chimes once.
        desktop_notify::show_with_actions(
            notice.sender.clone(),
            notice.subject.clone(),
            sound && index == 0,
            actions,
        );
    }
}

/// The key that keeps one automatic mark-as-read request per conversation or
/// message in flight: a message's key is its negated id, so it cannot clash
/// with a conversation's.
fn read_key(target: mail::MailTarget) -> i64 {
    match target {
        mail::MailTarget::Thread(id) => id,
        mail::MailTarget::Message(id) => -id,
    }
}

fn perform_mail_drop(
    _app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    _runtime: &tokio::runtime::Runtime,
    payload: &MailDragPayload,
    target_scope: Scope,
    target_account_id: i32,
    target_folder_id: i32,
) -> Result<(), String> {
    let (core, operations) = {
        let state = state.borrow();
        let operations = resolve_mail_drop(
            &state,
            payload,
            target_scope,
            target_account_id,
            target_folder_id,
        )?;
        (
            state
                .core
                .clone()
                .ok_or_else(|| "mail core is unavailable".to_owned())?,
            operations,
        )
    };

    mail_work::enqueue(
        state,
        core,
        operations
            .into_iter()
            .map(|(id, thread, destination)| (id, thread, mail_work::Operation::Drop(destination)))
            .collect(),
    )
}

/// Ask the mail list pane to show the folder picker for "Copy to / Move to
/// local folder…" from the reading pane (`bulk` false, `key` the message) or the
/// bulk menu (`bulk` true, the checked messages).
fn open_local_folder_picker(app: &AppWindow, key: i32, moving: bool, bulk: bool) {
    let picker = app.global::<LocalFolderPickerUi>();
    picker.set_thread_key(key);
    picker.set_moving(moving);
    picker.set_bulk(bulk);
    picker.invoke_refresh();
    picker.set_open_requested(true);
}

fn perform_mail_list_action(
    _app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    _runtime: &tokio::runtime::Runtime,
    trigger_id: i32,
    action: &str,
    use_checked_selection: bool,
) -> Result<(), String> {
    let (core, operations) = {
        let state = state.borrow();
        if !state.using_core {
            return Err("mail account is not ready".to_owned());
        }
        let ids = if use_checked_selection {
            mail_operation_ids(&state.messages, &state.checked_ids, trigger_id)
        } else {
            vec![trigger_id]
        };
        let operations = ids
            .into_iter()
            .map(|id| {
                let target = state
                    .messages
                    .iter()
                    .find(|message| message.id == id)
                    .ok_or_else(|| "message is no longer available".to_owned())?
                    .target()
                    .ok_or_else(|| "message thread is unavailable".to_owned())?;
                Ok((id, target))
            })
            .collect::<Result<Vec<_>, String>>()?;
        (
            state
                .core
                .clone()
                .ok_or_else(|| "mail core is unavailable".to_owned())?,
            operations,
        )
    };

    mail_work::enqueue(
        state,
        core,
        operations
            .into_iter()
            .map(|(id, thread)| (id, thread, mail_work::Operation::Action(action.to_owned())))
            .collect(),
    )
}

#[cfg(any(test, desktop))]
fn parse_preview_window_size(value: &str) -> Result<slint::LogicalSize, String> {
    let normalized = value.trim().to_ascii_lowercase();
    let (width, height) = normalized
        .split_once('x')
        .ok_or_else(|| "expected WIDTHxHEIGHT, for example 390x844".to_owned())?;
    let width = width
        .trim()
        .parse::<u32>()
        .map_err(|_| "preview width must be a positive integer".to_owned())?;
    let height = height
        .trim()
        .parse::<u32>()
        .map_err(|_| "preview height must be a positive integer".to_owned())?;
    if !(320..=4096).contains(&width) || !(320..=4096).contains(&height) {
        return Err("preview dimensions must each be between 320 and 4096 logical pixels".into());
    }
    Ok(slint::LogicalSize::new(width as f32, height as f32))
}

fn normalized_language_preference(language: &str) -> &'static str {
    match language {
        "en" => "en",
        "es" => "es",
        "tr" => "tr",
        "de" => "de",
        "fr" => "fr",
        _ => "system",
    }
}

fn bundled_language_for_locale(locale: &str) -> Option<&'static str> {
    let language = locale
        .split(['-', '_', '.', '@'])
        .find(|part| !part.is_empty())?;
    ["es", "tr", "de", "fr"]
        .into_iter()
        .find(|code| language.eq_ignore_ascii_case(code))
}

fn apply_language(app: &AppWindow, preference: &str) {
    let language_mode = normalized_language_preference(preference);
    let system_locale = sys_locale::get_locale();
    let selected = match language_mode {
        "system" => system_locale
            .as_deref()
            .and_then(bundled_language_for_locale)
            .unwrap_or("en"),
        language => language,
    };
    if let Err(error) = slint::select_bundled_translation(selected) {
        eprintln!("could not select {selected} translation: {error}");
    }
    date_style::set_language(selected);
    app.set_language_mode(language_mode.into());
}

impl InboxState {
    fn empty(
        favicon_loader: Option<FaviconLoader>,
        favicon_tx: UiSender<FaviconUpdate>,
        profile_avatar_loader: Option<ProfileAvatarLoader>,
        profile_avatar_tx: UiSender<ProfileAvatarUpdate>,
        use_wgpu: bool,
        remote_images_enabled: bool,
        warm_start_cache: WarmStartCacheWriter,
    ) -> Self {
        Self {
            core: None,
            email_renderer: Rc::new(RefCell::new(GpuEmailRenderer::default())),
            use_wgpu,
            using_core: false,
            mailboxes: Vec::new(),
            unified_mailboxes: Vec::new(),
            mail_work: None,
            move_undo: Arc::new(std::sync::Mutex::new(None)),
            collapsed_folder_ids: HashSet::new(),
            collapsed_sidebar_sections: HashSet::from([
                "categories".into(),
                "global-labels".into(),
            ]),
            initialized_sidebar_accounts: HashSet::new(),
            initialized_sidebar_folders: HashSet::new(),
            sidebar_rows: Rc::new(SidebarModel::default()),
            sidebar_animation: Rc::new(SidebarAnimation::default()),
            folder_filter: String::new(),
            inbox_count: 0,
            messages: Vec::new(),
            conversation_owner_id: None,
            conversation_messages: Vec::new(),
            conversation_selected_index: 0,
            conversation_rows: Rc::new(VecModel::default()),
            labels: Vec::new(),
            email_rows: Rc::new(VecModel::default()),
            mail_list_entries: Rc::new(VecModel::default()),
            mail_groups: MailGroupState::default(),
            scope: Scope::UNIFIED_INBOX,
            query: String::new(),
            search_filter: "All mail".to_owned(),
            page: 1,
            next_cursor: None,
            selected_id: None,
            pending_selection: None,
            pin_pending: false,
            pinned_row: None,
            pending_reply: false,
            pending_reply_task: None,
            checked_ids: HashSet::new(),
            rendered_id: None,
            preview_closed: false,
            favicon_loader,
            favicon_icons: HashMap::new(),
            favicon_pending: HashSet::new(),
            favicon_missing: HashSet::new(),
            favicon_retry: HashMap::new(),
            favicon_pixel_sides: (0, 0),
            favicon_generation: 0,
            favicon_tx,
            connected_accounts: Vec::new(),
            account_configs: Vec::new(),
            account_presentation: AccountPresentationSettings::default(),
            calendar_connections: Vec::new(),
            carddav_connections: Vec::new(),
            calendar_errors: HashMap::new(),
            profile_avatar_loader,
            profile_avatar_images: HashMap::new(),
            profile_avatar_pending: HashSet::new(),
            profile_avatar_missing: HashSet::new(),
            profile_avatar_pixel_sides: (0, 0),
            profile_avatar_tx,
            remote_images_enabled,
            remote_images_override_id: None,
            mark_read_on_open: true,
            last_mail_sync_ms: None,
            warm_start_cache,
        }
    }

    /// Put the pinned row back on top of `messages`, a fresh page, while it is
    /// the selected one; otherwise let go of it.
    fn keep_pinned(&mut self, messages: &mut Vec<MailMessage>) {
        match &self.pinned_row {
            Some(pinned) if self.selected_id == Some(pinned.id) => {
                if !messages.iter().any(|row| row.id == pinned.id) {
                    messages.insert(0, pinned.clone());
                }
            }
            _ => self.pinned_row = None,
        }
    }

    /// Select `scope`, or the equivalent mailbox the sidebar shows for the
    /// connected accounts.
    fn set_scope(&mut self, scope: Scope) {
        self.scope = scope.visible_for(&self.connected_accounts);
        self.publish_watched_folders();
    }

    /// The short poll of Microsoft 365 mail reads the folder this view shows
    /// and the folders of mail views kept by inactive tabs.
    fn publish_watched_folders(&self) {
        let exchange_accounts: Vec<i64> = self
            .account_configs
            .iter()
            .filter(|config| config.mail_protocol == rustmail_core::models::MailProtocol::Exchange)
            .map(|config| config.id)
            .collect();
        let mut scopes = vec![self.scope];
        scopes.extend(mail_scope::inactive_tab_scopes());
        rustmail_core::exchange::set_watched_folders(mail_scope::watched_folders_of_scopes(
            &scopes,
            &exchange_accounts,
        ));
    }

    /// Replace the account inventory. Returns whether the selection moved to
    /// stay visible, in which case the caller must reload the message list.
    #[must_use]
    fn set_connected_accounts(&mut self, accounts: Vec<Account>) -> bool {
        self.connected_accounts = accounts;
        let previous = self.scope;
        self.set_scope(previous);
        self.scope != previous
    }

    fn queue_warm_start_update(&self) {
        // A warm projection loaded before Core exists is not authoritative and
        // must never overwrite a newer cache if startup subsequently fails.
        if self.core.is_none() {
            return;
        }
        if self.connected_accounts.is_empty() {
            self.warm_start_cache.clear();
            return;
        }
        // The warm-start cache holds conversation rows. A list of single
        // messages (row id = message id) would be read back as threads.
        if self.messages.iter().any(|row| row.message_id != 0) {
            self.warm_start_cache.clear();
            return;
        }
        // Search results and temporary filters are intentionally session-only;
        // keep the last ordinary mailbox page as the repeat-launch surface.
        if !self.query.trim().is_empty() || self.search_filter != "All mail" {
            return;
        }
        self.warm_start_cache
            .save(WarmStartSnapshot::capture(WarmStartProjection {
                scope: self.scope,
                inbox_count: self.inbox_count,
                next_cursor: self.next_cursor.and_then(|cursor| match cursor {
                    MailCursor::Thread(cursor) => Some(cursor),
                    MailCursor::Search(_)
                    | MailCursor::Message(_)
                    | MailCursor::MessageSearch(_) => None,
                }),
                accounts: &self.connected_accounts,
                messages: &self.messages,
                mailboxes: &self.mailboxes,
                unified_mailboxes: &self.unified_mailboxes,
            }));
    }
}

/// Everything the shared application needs from its host. Desktop builds use
/// `PlatformContext::desktop`; embedders construct it from their own
/// sandbox paths and native services. See platform/README.md.
#[derive(Clone)]
pub struct PlatformContext {
    /// Host URL dispatch for mail links and browser-based authorization.
    pub external_urls: ExternalUrlOpener,
    pub paths: Paths,
    pub documents: Arc<dyn documents::DocumentProvider>,
    pub credentials: rustmail_core::accounts::secrets::CredentialStoreHandle,
    pub oauth_redirects: rustmail_core::oauth::redirect::OAuthRedirectBrokerHandle,
}

impl PlatformContext {
    #[cfg(desktop)]
    pub fn desktop() -> Result<Self, rustmail_core::error::CoreError> {
        let paths = Paths::default_dirs()?;
        let credentials = desktop_credential_store(&paths);
        Ok(Self {
            paths,
            external_urls: ExternalUrlOpener::default(),
            documents: documents::default_provider(),
            credentials,
            oauth_redirects: Arc::new(
                rustmail_core::oauth::redirect::LoopbackRedirectBroker::default(),
            ),
        })
    }

    /// A host-owned sandbox: durable data below `data_root/data`, plus the
    /// host's native document, credential and OAuth services.
    pub fn app_private(
        data_root: PathBuf,
        cache_dir: PathBuf,
        documents: Arc<dyn documents::DocumentProvider>,
        credentials: rustmail_core::accounts::secrets::CredentialStoreHandle,
        oauth_redirects: rustmail_core::oauth::redirect::OAuthRedirectBrokerHandle,
    ) -> Self {
        Self {
            paths: Paths::new(data_root.join("data"), cache_dir),
            external_urls: ExternalUrlOpener::default(),
            documents,
            credentials,
            oauth_redirects,
        }
    }
}

/// The vault-aware store of this run, when the app runs in Qubes OS (the
/// Settings buttons "Test the vault" and "Copy saved passwords" use it).
#[cfg(desktop)]
static VAULT_STORE: std::sync::OnceLock<Arc<rustmail_core::accounts::secrets::vault::SwitchStore>> =
    std::sync::OnceLock::new();

#[cfg(desktop)]
fn desktop_credential_store(
    paths: &Paths,
) -> rustmail_core::accounts::secrets::CredentialStoreHandle {
    let system = desktop_system_store(paths);
    // Outside Qubes OS nothing changes: the keychain is used as before.
    if !rustmail_core::qubes::is_qubes() {
        return system;
    }
    // A vault chosen in Settings is used from the first secret read.
    rustmail_core::qubes::use_vault_hint(paths.data_dir.join("qubes-vault.txt"));
    let store = Arc::new(rustmail_core::accounts::secrets::vault::SwitchStore::for_qubes(
        system,
    ));
    let _ = VAULT_STORE.set(Arc::clone(&store));
    store
}

#[cfg(desktop)]
fn desktop_system_store(
    paths: &Paths,
) -> rustmail_core::accounts::secrets::CredentialStoreHandle {
    #[cfg(all(linux_desktop, debug_assertions))]
    if isolated_container_without_secret_service() {
        let path = paths.data_dir.join("credentials-v1.json");
        tracing::warn!(
            path = %path.display(),
            "credential: no D-Bus session in development container; using debug-only plaintext storage"
        );
        return Arc::new(
            rustmail_core::accounts::secrets::DevelopmentFileCredentialStore::new(path),
        );
    }
    #[cfg(not(all(linux_desktop, debug_assertions)))]
    let _ = paths;
    Arc::new(rustmail_core::accounts::secrets::SystemCredentialStore)
}

#[cfg(all(linux_desktop, debug_assertions))]
fn isolated_container_without_secret_service() -> bool {
    let container = std::env::var("container")
        .unwrap_or_default()
        .to_ascii_lowercase();
    isolated_container_without_secret_service_values(
        &container,
        std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some_and(|value| !value.is_empty()),
    )
}

#[cfg(all(linux_desktop, any(debug_assertions, test)))]
fn isolated_container_without_secret_service_values(
    container: &str,
    has_session_bus: bool,
) -> bool {
    matches!(container, "podman" | "docker") && !has_session_bus
}

#[cfg(all(test, linux_desktop))]
mod desktop_credential_store_tests {
    use super::isolated_container_without_secret_service_values;

    #[test]
    fn debug_file_store_is_limited_to_isolated_desktop_containers() {
        assert!(isolated_container_without_secret_service_values(
            "podman", false
        ));
        assert!(isolated_container_without_secret_service_values(
            "docker", false
        ));
        assert!(!isolated_container_without_secret_service_values(
            "podman", true
        ));
        assert!(!isolated_container_without_secret_service_values("", false));
        assert!(!isolated_container_without_secret_service_values(
            "flatpak", false
        ));
    }
}

fn startup_diagnostic_id(error: &str) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(error.as_bytes());
    format!(
        "START-{:02X}{:02X}{:02X}{:02X}",
        digest[0], digest[1], digest[2], digest[3]
    )
}

fn startup_diagnostics(paths: &Paths, diagnostic_id: &str, error: &str) -> String {
    format!(
        "Rustmail {}\nplatform={}\nabi={}\ndiagnostic_id={}\nmail_db={}\ncalendar_db={}\nmail_db_exists={}\ncalendar_db_exists={}\nstartup_error={}\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        diagnostic_id,
        paths.db_file().display(),
        paths.calendar_db_file().display(),
        paths.db_file().is_file(),
        paths.calendar_db_file().is_file(),
        error,
    )
}

fn spawn_startup_load(
    runtime: &tokio::runtime::Runtime,
    paths: Paths,
    credentials: rustmail_core::accounts::secrets::CredentialStoreHandle,
    oauth_redirects: rustmail_core::oauth::redirect::OAuthRedirectBrokerHandle,
    startup_tx: UiSender<StartupUpdate>,
    metrics: StartupMetrics,
) {
    runtime.spawn(async move {
        for obsolete in paths.obsolete_warm_start_files() {
            match tokio::fs::remove_file(obsolete).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::warn!(error = %error, "obsolete warm-start cache cleanup failed");
                }
            }
        }
        let warm = load_warm_start_snapshot(&paths.warm_start_file()).await;
        let preferred_scope = warm
            .as_ref()
            .map_or(Scope::UNIFIED_INBOX, |snapshot| snapshot.scope);
        metrics.emit(
            "warm_cache_loaded",
            serde_json::json!({
                "hit": warm.is_some(),
            }),
        );
        if let Some(warm) = warm {
            let (applied_tx, applied_rx) = tokio::sync::oneshot::channel();
            if startup_tx
                .send(StartupUpdate::Warm {
                    snapshot: Box::new(warm),
                    applied: applied_tx,
                })
                .await
                .is_err()
            {
                return;
            }
            // Give the saved rows one event-loop turn to paint before database
            // initialization can replace them. The timeout preserves startup
            // progress if a platform suspends or tears down the window.
            let _ = tokio::time::timeout(Duration::from_millis(250), applied_rx).await;
        }

        let result = load_startup_snapshot(
            paths,
            credentials,
            oauth_redirects,
            preferred_scope,
            &metrics,
        )
        .await;
        metrics.emit(
            "local_startup_loaded",
            serde_json::json!({
                "success": result.is_ok(),
            }),
        );
        let follow_up = result
            .as_ref()
            .ok()
            .map(|snapshot| (snapshot.core.clone(), snapshot.scope));
        let _ = startup_tx
            .send(StartupUpdate::Ready(result.map(Box::new)))
            .await;
        let Some((core, scope)) = follow_up else {
            return;
        };

        let metadata_tx = startup_tx.clone();
        let metadata_core = core.clone();
        tokio::spawn(async move {
            let result = load_startup_mail_metadata(&metadata_core, scope).await;
            let _ = metadata_tx.send(StartupUpdate::MailMetadata(result)).await;
        });
    });
}

/// Slint installs one backend per process. Retry failed GPU startup in a fresh
/// CPU process, releasing the failed device and keeping the saved choice intact.
pub fn run_desktop(platform: PlatformContext) -> Result<(), Box<dyn std::error::Error>> {
    let result = run(platform);
    #[cfg(desktop)]
    if let Err(error) = &result
        && error.is::<renderer_preferences::GpuStartupError>()
        && std::env::var_os("RUSTMAIL_GPU_FALLBACK").is_none()
    {
        return renderer_preferences::restart_cpu(error.as_ref());
    }
    result
}

/// The selected row of the mail list and, when its conversation is open, the
/// message picked in it.
fn selected_source(
    state: &Rc<RefCell<InboxState>>,
) -> Option<(CoreMailSource, MailMessage, Option<i64>)> {
    let state = state.borrow();
    let row = state
        .selected_id
        .and_then(|id| state.messages.iter().find(|message| message.id == id))
        .cloned()?;
    let message = (state.conversation_owner_id == Some(row.id))
        .then(|| {
            state
                .conversation_messages
                .get(state.conversation_selected_index)
                .map(|message| i64::from(message.id))
        })
        .flatten();
    Some((state.core.clone()?, row, message))
}

pub fn run(platform: PlatformContext) -> Result<(), Box<dyn std::error::Error>> {
    let startup_metrics = StartupMetrics::from_environment();
    let benchmark_tray = startup_metrics.enabled()
        && std::env::var_os("RUSTMAIL_BENCHMARK_TRAY_INTERVAL_MS").is_some();
    let benchmark_disable_background =
        std::env::var("RUSTMAIL_BENCHMARK_DISABLE_SYNC").as_deref() == Ok("1");
    normalize_appimage_environment();

    // Created before the backend: claiming the profile uses its reactor, and
    // a launch that only forwards to a running instance should exit before
    // any renderer or window is initialized.
    let runtime = Rc::new(
        tokio::runtime::Builder::new_multi_thread()
            // Mail sync is I/O-bound. Avoid reserving one Tokio worker per
            // logical CPU in a desktop shell while leaving room for the UI,
            // Blitz renderer, and the core's dedicated DB threads.
            .worker_threads(2)
            .max_blocking_threads(2)
            .enable_all()
            .build()?,
    );
    // A `mailto:` link given on the command line (the desktop opens one with
    // `rustmail %u` when Rustmail is the default mail app).
    #[cfg(desktop)]
    let launch_mailto = std::env::args().skip(1).find(|arg| mailto::is_mailto(arg));
    #[cfg(desktop)]
    let background_launch = autostart::launched_in_background();
    #[cfg(desktop)]
    let mut instance = {
        use single_instance::{Acquired, Request};
        let request = if background_launch {
            Request::Nothing
        } else if let Some(link) = launch_mailto.clone() {
            Request::Mailto {
                link,
                activation_token: window_chrome::launch_activation_token(),
            }
        } else {
            Request::Show {
                activation_token: window_chrome::launch_activation_token(),
            }
        };
        match single_instance::acquire(&runtime, &platform.paths.data_dir, request) {
            Ok(Acquired::Primary(primary)) => Some(primary),
            Ok(Acquired::Forwarded) => return Ok(()),
            Ok(Acquired::Unresponsive(error)) => {
                return Err(
                    format!("Rustmail is already running but did not respond: {error}").into(),
                );
            }
            Err(error) => {
                eprintln!("could not coordinate with other Rustmail processes: {error}");
                None
            }
        }
    };

    let lock_paths = platform.paths.clone();
    let renderer_preference_path = platform.paths.data_dir.join("renderer.json");
    let tabs_path = platform.paths.data_dir.join("tabs.json");
    let preferred_renderer = renderer_preferences::load(&renderer_preference_path);
    let requested_renderer = renderer_preferences::requested(preferred_renderer);
    eprintln!(
        "RUSTMAIL_RENDERER {}",
        serde_json::json!({
            "event": "requested", "pid": std::process::id(),
            "preferred": preferred_renderer.key(), "requested": requested_renderer.key(),
            "gpu_supported": renderer_preferences::GPU_SUPPORTED,
        })
    );
    // Read before the backend is selected: native frame attributes are fixed
    // when the window is created. This is the same zero-wait lookup used for
    // the rest of the first frame's presentation state.
    let encrypted = rustmail_core::vault::is_enabled(&platform.paths.data_dir);
    let mut startup_presentation = rustmail_core::startup_presentation(&platform.paths);
    if encrypted {
        // The settings cannot be read until the profile is unlocked.
        startup_presentation.window_frame =
            profile_lock::saved_window_frame(&platform.paths.data_dir);
    }
    let window_frame = window_chrome::WindowFrame::parse(
        startup_presentation.window_frame.as_deref().unwrap_or_default(),
    );
    #[cfg(desktop)]
    let (use_wgpu, cpu_renderer) = (
        renderer_preferences::select_backend(requested_renderer, window_frame)?,
        "software",
    );

    eprintln!(
        "RUSTMAIL_RENDERER {}",
        serde_json::json!({
            "event": "selected", "pid": std::process::id(),
            "preferred": preferred_renderer.key(), "requested": requested_renderer.key(),
            "active": if use_wgpu { "gpu" } else { "cpu" },
            "slint": if use_wgpu { "femtovg-wgpu" } else { cpu_renderer },
            "blitz": if use_wgpu { "vello-gpu" } else { "vello-cpu" },
            "wgpu_initialized": if use_wgpu { serde_json::Value::Null } else { serde_json::json!(false) },
            "shared_device": if use_wgpu { serde_json::Value::Null } else { serde_json::json!(false) },
        })
    );

    // Match resources/org.rustmail.mail.desktop so Wayland compositors and XDG
    // window managers can associate the native window with the installed icon.
    #[cfg(all(unix, not(target_os = "macos")))]
    slint::set_xdg_app_id("org.rustmail.mail")?;

    // Register the deterministic emoji face before any initial text is measured.
    configure_emoji_font_fallback()?;

    // Nothing below may touch the profile before it is unlocked.
    if encrypted {
        if !profile_lock::unlock(&platform.paths, use_wgpu)? {
            return Ok(());
        }
        startup_presentation = rustmail_core::startup_presentation(&platform.paths);
        profile_lock::remember_window_frame(
            &platform.paths.data_dir,
            startup_presentation.window_frame.as_deref(),
        );
    }
    // Construct the window before opening or migrating either database. Seed
    // the presentation preferences visible in the inert mailbox shell from
    // the zero-wait read-only lookup above, then map the first frame with its
    // saved list width and window frame. Full settings validation still
    // happens during normal background startup.
    window_chrome::prepare(window_frame);
    let app = renderer_preferences::initialize_step(use_wgpu, AppWindow::new)?;
    app.global::<MailListNavigation>()
        .on_target(mail_navigation::target);
    if let Some(width) = startup_presentation.workspace_list_pane_width {
        app.set_workspace_list_pane_width(width as f32);
    }
    window_chrome::register(&app, &runtime);
    app.set_app_version(env!("CARGO_PKG_VERSION").into());
    app.on_settings_search_matches(|haystack, query| {
        let query = query.to_string().trim().to_lowercase();
        query.is_empty() || haystack.to_string().to_lowercase().contains(&query)
    });
    renderer_preferences::register(
        &app,
        renderer_preference_path,
        preferred_renderer,
        use_wgpu,
        renderer_preferences::GPU_SUPPORTED,
    );
    app.global::<ZoomApi>()
        .on_resolve(|action, current, minimum, maximum| {
            crate::preview_controls::zoom(&action, current, minimum, maximum)
        });
    theme::register_theme_utilities(&app);
    app.set_print_supported(true);
    // The document entry points (compose attachments, account backups,
    // database snapshots) use the desktop file dialogs.
    app.set_document_apis_supported(true);
    // A sign-in launch stays in the tray only when the user keeps the app
    // there and a tray can actually show it; otherwise the window opens.
    #[cfg(desktop)]
    let start_hidden = background_launch
        && startup_presentation.close_to_tray
        && window_controller::tray_host_available(&runtime);
    if start_hidden {
        startup_metrics.emit("started_in_tray", serde_json::Value::Null);
    } else {
        renderer_preferences::initialize_step(use_wgpu, || app.show())?;
        startup_metrics.emit(
            "window_shown",
            serde_json::json!({
                "renderer": if use_wgpu { "wgpu" } else { "software" },
                "slint_backend": std::env::var("SLINT_BACKEND").ok(),
                "display": std::env::var("DISPLAY").ok(),
                "wayland_display": std::env::var("WAYLAND_DISPLAY").ok(),
            }),
        );
    }
    startup_metrics.schedule_rendered_frame(app.as_weak(), "first_frame");
    let favicon_wake = UiWake::new(app.as_weak(), |app| app.invoke_drain_favicon_updates());
    let profile_avatar_wake = UiWake::new(app.as_weak(), |app| {
        app.invoke_drain_profile_avatar_updates()
    });
    let resource_wake = UiWake::new(app.as_weak(), |app| app.invoke_refresh_email_resources());
    let (favicon_raw_tx, favicon_rx) = bounded_ui_channel();
    let favicon_tx = UiSender::new(favicon_raw_tx, favicon_wake);
    let (profile_avatar_raw_tx, profile_avatar_rx) = bounded_ui_channel();
    let profile_avatar_tx = UiSender::new(profile_avatar_raw_tx, profile_avatar_wake);

    let profile_avatar_loader = if benchmark_disable_background {
        None
    } else {
        match ProfileAvatarLoader::new(&platform.paths.cache_dir) {
            Ok(loader) => Some(loader),
            Err(error) => {
                eprintln!("account avatars unavailable: {error}");
                None
            }
        }
    };
    let warm_start_cache = WarmStartCacheWriter::spawn(&runtime, platform.paths.warm_start_file());
    let initial_state = InboxState::empty(
        None,
        favicon_tx,
        profile_avatar_loader,
        profile_avatar_tx,
        use_wgpu,
        false,
        warm_start_cache,
    );
    initial_state
        .email_renderer
        .borrow_mut()
        .set_resource_notifier(Arc::new(move || resource_wake.wake()));
    if let Err(error) = initial_state
        .email_renderer
        .borrow_mut()
        .configure_resources(runtime.handle().clone(), false)
    {
        eprintln!("email images unavailable: {error}");
    }
    #[cfg(desktop)]
    if let Some(value) = std::env::var_os("RUSTMAIL_PREVIEW_SIZE") {
        match value.to_str().map(parse_preview_window_size) {
            Some(Ok(size)) => app.window().set_size(size),
            Some(Err(error)) => eprintln!("ignoring RUSTMAIL_PREVIEW_SIZE: {error}"),
            None => eprintln!("ignoring RUSTMAIL_PREVIEW_SIZE: value is not valid UTF-8"),
        }
    }
    app.set_compose_from_label(app.global::<I18n>().invoke_no_connected_account());
    app.set_remote_images_available(cfg!(feature = "remote-content"));
    app.set_remote_images_enabled(false);
    app.set_google_oauth_bundled(
        rustmail_core::oauth::providers::has_bundled_credentials(Provider::Gmail),
    );
    app.set_microsoft_oauth_bundled(
        rustmail_core::oauth::providers::has_bundled_credentials(Provider::Microsoft),
    );
    // A start in the tray needs its icon now; a visible start registers it
    // once full settings are applied, after the first frame.
    if start_hidden {
        app.set_close_to_tray(true);
    }
    let tray = create_and_register_window_lifecycle(&app)?;
    #[cfg(desktop)]
    if let Some(instance) = instance.as_mut() {
        let app = app.as_weak();
        instance.serve(&runtime, move |launch| {
            let _ = app.upgrade_in_event_loop(move |app| match launch {
                single_instance::Launch::Show(activation_token) => {
                    window_controller::activate(&app, activation_token);
                }
                single_instance::Launch::Mailto {
                    link,
                    activation_token,
                } => {
                    window_controller::activate(&app, activation_token);
                    mailto::open(&app, &link);
                }
            });
        });
    }
    let email_renderer = Rc::clone(&initial_state.email_renderer);

    let gpu_startup_error = Rc::new(RefCell::new(None::<String>));
    let gpu_startup_completed = Rc::new(Cell::new(false));
    #[cfg(feature = "gpu-renderer")]
    if use_wgpu {
        let email_renderer_for_notifier = Rc::clone(&email_renderer);
        let app_weak_for_notifier = app.as_weak();
        let startup_completed = gpu_startup_completed.clone();
        let mut reported_device = false;
        let mut email_gpu_unavailable = None::<String>;
        app.window()
            .set_rendering_notifier(move |state, graphics_api| {
                if matches!(&state, slint::RenderingState::RenderingTeardown) {
                    email_renderer_for_notifier.borrow_mut().teardown_gpu();
                    reported_device = false;
                    email_gpu_unavailable = None;
                    return;
                }

                let slint::RenderingState::BeforeRendering = &state else {
                    return;
                };
                let slint::GraphicsAPI::WGPU30 { device, queue, .. } = graphics_api else {
                    return;
                };
                if !reported_device {
                    let initialized = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        email_renderer_for_notifier.borrow_mut().initialize_gpu(device, queue)
                    })).unwrap_or_else(|_| Err("GPU initialization panicked".into()));
                    let info = device.adapter_info();
                    if let Err(error) = initialized {
                        email_renderer_for_notifier.borrow_mut().teardown_gpu();
                        eprintln!("RUSTMAIL_RENDERER {}", serde_json::json!({
                            "event": "email_gpu_init_fallback", "slint": "femtovg-wgpu",
                            "blitz": "vello-cpu", "error": error.clone(),
                        }));
                        email_gpu_unavailable = Some(error);
                    }
                    eprintln!("RUSTMAIL_RENDERER {}", serde_json::json!({
                        "event": "gpu_ready", "wgpu_version": 30,
                        "backend": format!("{:?}", info.backend), "adapter": info.name,
                        "device_type": format!("{:?}", info.device_type),
                        "wgpu_initialized": true, "instance_owner": "slint",
                        "shared_device": email_renderer_for_notifier.borrow().shares_gpu(device, queue),
                        "slint": "femtovg-wgpu",
                        "blitz": if email_gpu_unavailable.is_some() { "vello-cpu" } else { "vello-gpu" },
                    }));
                    reported_device = true;
                    startup_completed.set(true);
                }
                // A Vello pipeline failure must degrade only the email body,
                // never terminate the application event loop. Keep Slint's
                // working WGPU shell and render mail tiles in software.
                if email_gpu_unavailable.is_none()
                    && email_renderer_for_notifier.borrow().has_document()
                    && !email_renderer_for_notifier
                        .borrow()
                        .prefers_software_rendering()
                {
                    let initialized = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        email_renderer_for_notifier.borrow_mut().initialize_gpu(device, queue)
                    })).unwrap_or_else(|_| Err("GPU initialization panicked".into()));
                    if let Err(error) = initialized {
                        email_renderer_for_notifier.borrow_mut().teardown_gpu();
                        email_gpu_unavailable = Some(error);
                    }
                }
                let Some(app) = app_weak_for_notifier.upgrade() else {
                    return;
                };

                let logical_width = app.get_email_viewport_width();
                let logical_height = app.get_email_viewport_height();
                let scale_factor = app.window().scale_factor();
                let complex_message = email_renderer_for_notifier
                    .borrow()
                    .prefers_software_rendering();
                if complex_message || email_gpu_unavailable.is_some() {
                    let fallback = email_renderer_for_notifier
                        .borrow_mut()
                        .render_cpu_if_needed(
                            logical_width.max(1.0).ceil() as u32,
                            logical_height.max(1.0).ceil() as u32,
                            scale_factor,
                        );
                    match fallback {
                        Ok(Some(frame)) => {
                            apply_cpu_frame(&app, frame);
                            sync_reader_metadata(&app, &email_renderer_for_notifier);
                            if complex_message {
                                app.set_render_status(UiMessage::plain(
                                    "Large message rendered in compatibility mode.",
                                ));
                            } else if let Some(error) = email_gpu_unavailable.as_ref() {
                                app.set_render_status(UiMessage::detail(
                                    "Rendered with software fallback after GPU error: {}",
                                    error,
                                ));
                            }
                        }
                        Ok(None) => {
                            sync_reader_metadata(&app, &email_renderer_for_notifier);
                        }
                        Err(cpu_error) => {
                            app.global::<EmailReader>()
                                .set_notice(cpu_error.clone().into());
                            clear_reader_projection(&app);
                            app.set_text_mode(true);
                            app.set_render_status(UiMessage::detail(
                                "Software email render failed: {}",
                                cpu_error,
                            ));
                        }
                    }
                    return;
                }
                let result = email_renderer_for_notifier.borrow_mut().render_if_needed(
                    device,
                    queue,
                    logical_width,
                    logical_height,
                    scale_factor,
                );
                match result {
                    Ok(Some(frame)) => {
                        apply_gpu_frame(&app, frame);
                        sync_reader_metadata(&app, &email_renderer_for_notifier);
                    }
                    Ok(None) => {}
                    Err(gpu_error) => {
                        eprintln!("RUSTMAIL_RENDERER {}", serde_json::json!({
                            "event": "email_render_fallback", "slint": "femtovg-wgpu",
                            "blitz": "vello-cpu", "error": gpu_error,
                        }));
                        let fallback = email_renderer_for_notifier
                            .borrow_mut()
                            .render_cpu_if_needed(
                                logical_width.max(1.0).ceil() as u32,
                                logical_height.max(1.0).ceil() as u32,
                                scale_factor,
                            );
                        match fallback {
                            Ok(Some(frame)) => {
                                apply_cpu_frame(&app, frame);
                                sync_reader_metadata(&app, &email_renderer_for_notifier);
                                app.set_render_status(UiMessage::detail(
                                    "Rendered with software fallback after GPU error: {}",
                                    gpu_error,
                                ));
                            }
                            Ok(None) => {
                                sync_reader_metadata(&app, &email_renderer_for_notifier);
                            }
                            Err(cpu_error) => {
                                app.global::<EmailReader>()
                                    .set_notice(cpu_error.clone().into());
                                clear_reader_projection(&app);
                                app.set_text_mode(true);
                                app.set_render_status(UiMessage::arguments(
                                    "Blitz render failed (GPU: {}; software: {})",
                                    gpu_error,
                                    cpu_error,
                                ));
                            }
                        }
                    }
                }
            }).map_err(|error| renderer_preferences::startup_error(error, true))?;
    }

    app.set_emails(Rc::clone(&initial_state.email_rows).into());
    app.set_mail_list_entries(Rc::clone(&initial_state.mail_list_entries).into());
    app.set_thread_messages(Rc::clone(&initial_state.conversation_rows).into());
    app.set_sidebar_rows(Rc::clone(&initial_state.sidebar_rows).into());
    let state = Rc::new(RefCell::new(initial_state));
    // The first process opens its own link once its accounts are loaded (the
    // sender is chosen from them), or after 30 seconds without any.
    #[cfg(desktop)]
    if let Some(link) = launch_mailto.filter(|_| !background_launch) {
        mailto::open_when_ready(&app, Rc::clone(&state), link);
    }
    mail_work::register(&app, &state, &runtime);
    files_controller::register(
        &app,
        &state,
        &runtime,
        platform.documents.clone(),
        platform.paths.temp_dir(),
    );

    tasks_controller::register(&app, &state, &runtime);
    attachment_controller::register(&app, &state, &runtime, platform.documents.clone());

    let state_for_mail_drag = Rc::clone(&state);
    app.global::<MailDragApi>()
        .on_make_transfer(move |message_id, account_id| {
            let items = {
                let state = state_for_mail_drag.borrow();
                mail_operation_ids(&state.messages, &state.checked_ids, message_id)
                    .into_iter()
                    .map(|id| {
                        state
                            .messages
                            .iter()
                            .find(|message| message.id == id)
                            .map(|message| MailDragItem {
                                message_id: message.id,
                                account_id: i32::try_from(message.account_id).unwrap_or(-1),
                            })
                            .unwrap_or(MailDragItem {
                                message_id: id,
                                account_id,
                            })
                    })
                    .collect()
            };
            let mut transfer = DataTransfer::default();
            transfer.set_user_data(Rc::new(MailDragPayload { items }));
            transfer
        });
    let state_for_mail_drop_check = Rc::clone(&state);
    app.global::<MailDragApi>().on_can_drop_on_mailbox(
        move |data, target_scope, target_account_id, target_folder_id| {
            let (Some(payload), Ok(target_scope)) =
                (mail_drag_payload(&data), target_scope.parse::<Scope>())
            else {
                return false;
            };
            resolve_mail_drop(
                &state_for_mail_drop_check.borrow(),
                &payload,
                target_scope,
                target_account_id,
                target_folder_id,
            )
            .is_ok()
        },
    );
    let app_for_mail_drop = app.as_weak();
    let state_for_mail_drop = Rc::clone(&state);
    let runtime_for_mail_drop = Rc::clone(&runtime);
    app.global::<MailDragApi>().on_drop_on_mailbox(
        move |data, target_scope, target_account_id, target_folder_id| {
            let Some(app) = app_for_mail_drop.upgrade() else {
                return false;
            };
            let Some(payload) = mail_drag_payload(&data) else {
                app.set_render_status(UiMessage::detail(
                    "Message action failed: {}",
                    "invalid drag payload",
                ));
                return false;
            };
            let Ok(target_scope) = target_scope.parse::<Scope>() else {
                app.set_render_status(UiMessage::detail(
                    "Message action failed: {}",
                    "invalid mailbox destination",
                ));
                return false;
            };
            match perform_mail_drop(
                &app,
                &state_for_mail_drop,
                &runtime_for_mail_drop,
                &payload,
                target_scope,
                target_account_id,
                target_folder_id,
            ) {
                Ok(()) => true,
                Err(error) => {
                    app.set_render_status(UiMessage::detail("Message action failed: {}", error));
                    false
                }
            }
        },
    );

    let contact_state = Rc::new(RefCell::new(ContactDirectoryState::new(Vec::new(), false)));
    app.set_contacts(Rc::clone(&contact_state.borrow().rows).into());
    app.set_contact_sidebar_rows(Rc::clone(&contact_state.borrow().sidebar_rows).into());
    let sidebar_contacts = Rc::clone(&contact_state);
    let sidebar_app = app.as_weak();
    app.on_toggle_contact_section(move |key, open| {
        let Some(app) = sidebar_app.upgrade() else {
            return;
        };
        {
            let mut directory = sidebar_contacts.borrow_mut();
            if open {
                directory.collapsed_sections.remove(key.as_str());
            } else {
                directory.collapsed_sections.insert(key.to_string());
            }
        }
        contacts::refresh_contact_sidebar(&app, &sidebar_contacts);
    });
    let contacts_loaded = Rc::new(Cell::new(false));
    let contacts_loading = Rc::new(Cell::new(false));
    apply_contact_directory(&app, &contact_state);

    // Contact pages use the same bounded worker-to-UI handoff as mail. The
    // generation discards a stale search/scope result without ever replacing
    // the retained Slint model.
    let contact_load_generation = Rc::new(Cell::new(0_u64));
    let (contact_load_raw_tx, contact_load_rx) = bounded_ui_channel::<ContactLoadUpdate>();
    let contact_load_tx = UiSender::new(
        contact_load_raw_tx,
        UiWake::new(app.as_weak(), |app| app.invoke_drain_contact_load_updates()),
    );
    let contact_load_rx = Rc::new(RefCell::new(contact_load_rx));
    let contact_load_app = app.as_weak();
    let contact_load_state = Rc::clone(&contact_state);
    let contact_load_loaded = Rc::clone(&contacts_loaded);
    let contact_load_loading = Rc::clone(&contacts_loading);
    let contact_load_generation_for_result = Rc::clone(&contact_load_generation);
    app.on_drain_contact_load_updates(move || {
        while let Ok(update) = contact_load_rx.borrow_mut().try_recv() {
            if update.generation != contact_load_generation_for_result.get() {
                continue;
            }
            let Some(app) = contact_load_app.upgrade() else {
                return;
            };
            let is_current = {
                let directory = contact_load_state.borrow();
                directory.scope == update.scope
                    && directory.query == update.query
                    && (update.cursor.is_none()
                        || directory.next_cursor.as_ref() == update.cursor.as_ref())
            };
            if !is_current {
                continue;
            }

            contact_load_loading.set(false);
            app.set_contact_loading_more(false);
            match update.result {
                Ok(page) => {
                    if contact_load_state
                        .borrow_mut()
                        .apply_core_page(update.cursor.as_ref(), page)
                    {
                        contact_load_loaded.set(true);
                        app.set_contact_save_status(UiMessage::EMPTY);
                        apply_contact_directory(&app, &contact_load_state);
                        app.set_contact_list_revision(
                            app.get_contact_list_revision().wrapping_add(1),
                        );
                    }
                }
                Err(error) => {
                    if update.cursor.is_none() {
                        contact_load_loaded.set(false);
                    }
                    app.set_contact_save_status(UiMessage::detail(
                        "Could not load contacts: {}",
                        error,
                    ));
                }
            }
        }
    });

    let app_weak = app.as_weak();
    let contacts_for_select = Rc::clone(&contact_state);
    let inbox_for_contact_select = Rc::clone(&state);
    let runtime_for_contact_select = Rc::clone(&runtime);
    app.on_select_contact(move |id| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let mut directory = contacts_for_select.borrow_mut();
        directory.selected_id = Some(i64::from(id));
        directory.editing_new = false;
        // Read the picture once, when the contact is selected.
        let has_photo = directory
            .contacts
            .iter()
            .find(|contact| contact.id == i64::from(id))
            .is_some_and(|contact| contact.has_photo);
        directory.photo = None;
        let using_core = directory.using_core;
        drop(directory);
        if has_photo
            && using_core
            && let Some(core) = inbox_for_contact_select.borrow().core.clone()
            && let Ok(Some(bytes)) = runtime_for_contact_select.block_on(core.contact_photo(i64::from(id)))
            && let Some(image) = contacts::photo_image(&bytes)
        {
            contacts_for_select.borrow_mut().photo = Some((i64::from(id), image));
        }
        app.set_contact_save_status(UiMessage::EMPTY);
        apply_contact_directory(&app, &contacts_for_select);
    });

    let app_weak = app.as_weak();
    let contacts_for_search = Rc::clone(&contact_state);
    let inbox_for_contact_search = Rc::clone(&state);
    let runtime_for_contact_search = Rc::clone(&runtime);
    let contact_load_tx_for_search = contact_load_tx.clone();
    let contact_load_generation_for_search = Rc::clone(&contact_load_generation);
    let contacts_loading_for_search = Rc::clone(&contacts_loading);
    app.on_search_contacts(move |query| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let query = query.to_string();
        if !contacts_for_search.borrow().using_core {
            let mut directory = contacts_for_search.borrow_mut();
            directory.query = query;
            directory.page = 1;
            drop(directory);
            apply_contact_directory(&app, &contacts_for_search);
            return;
        }
        let Some(core) = inbox_for_contact_search.borrow().core.clone() else {
            return;
        };
        let (scope, generation) = {
            let mut directory = contacts_for_search.borrow_mut();
            directory.query = query.clone();
            directory.begin_core_query();
            let generation = contact_load_generation_for_search.get().wrapping_add(1);
            contact_load_generation_for_search.set(generation);
            (directory.scope.clone(), generation)
        };
        contacts_loading_for_search.set(true);
        app.set_contact_loading_more(true);
        app.set_contact_save_status(UiMessage::plain("Loading contacts…"));
        apply_contact_directory(&app, &contacts_for_search);
        spawn_contact_page(
            &runtime_for_contact_search,
            core,
            contact_load_tx_for_search.clone(),
            scope,
            query,
            None,
            generation,
        );
    });

    let app_weak = app.as_weak();
    let contacts_for_scope = Rc::clone(&contact_state);
    let inbox_for_contact_scope = Rc::clone(&state);
    let runtime_for_contact_scope = Rc::clone(&runtime);
    let contact_load_tx_for_scope = contact_load_tx.clone();
    let contact_load_generation_for_scope = Rc::clone(&contact_load_generation);
    let contacts_loading_for_scope = Rc::clone(&contacts_loading);
    app.on_select_contact_scope(move |scope| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let scope = match scope.as_str() {
            "Favorites" => "Favorites".to_owned(),
            "Suggestions" => "Suggestions".to_owned(),
            value if value.starts_with("Account:") => value.to_owned(),
            _ => "All contacts".to_owned(),
        };
        if !contacts_for_scope.borrow().using_core {
            let mut directory = contacts_for_scope.borrow_mut();
            directory.scope = scope;
            directory.page = 1;
            directory.editing_new = false;
            drop(directory);
            apply_contact_directory(&app, &contacts_for_scope);
            return;
        }
        let Some(core) = inbox_for_contact_scope.borrow().core.clone() else {
            return;
        };
        let (query, generation) = {
            let mut directory = contacts_for_scope.borrow_mut();
            directory.scope = scope.clone();
            directory.begin_core_query();
            let generation = contact_load_generation_for_scope.get().wrapping_add(1);
            contact_load_generation_for_scope.set(generation);
            (directory.query.clone(), generation)
        };
        contacts_loading_for_scope.set(true);
        app.set_contact_loading_more(true);
        app.set_contact_save_status(UiMessage::plain("Loading contacts…"));
        apply_contact_directory(&app, &contacts_for_scope);
        spawn_contact_page(
            &runtime_for_contact_scope,
            core,
            contact_load_tx_for_scope.clone(),
            scope,
            query,
            None,
            generation,
        );
    });

    let app_weak = app.as_weak();
    let contacts_for_more = Rc::clone(&contact_state);
    let inbox_for_contact_more = Rc::clone(&state);
    let runtime_for_contact_more = Rc::clone(&runtime);
    let contact_load_tx_for_more = contact_load_tx.clone();
    let contact_load_generation_for_more = Rc::clone(&contact_load_generation);
    let contacts_loading_for_more = Rc::clone(&contacts_loading);
    app.on_load_more_contacts(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if !contacts_for_more.borrow().using_core {
            let mut directory = contacts_for_more.borrow_mut();
            directory.page = directory.page.saturating_add(1);
            drop(directory);
            apply_contact_rows(&app, &contacts_for_more);
            app.set_contact_list_revision(app.get_contact_list_revision().wrapping_add(1));
            return;
        }
        if contacts_loading_for_more.replace(true) {
            return;
        }
        let Some(core) = inbox_for_contact_more.borrow().core.clone() else {
            contacts_loading_for_more.set(false);
            return;
        };
        let (scope, query, cursor) = {
            let directory = contacts_for_more.borrow();
            (
                directory.scope.clone(),
                directory.query.clone(),
                directory.next_cursor.clone(),
            )
        };
        let Some(cursor) = cursor else {
            contacts_loading_for_more.set(false);
            return;
        };
        app.set_contact_loading_more(true);
        spawn_contact_page(
            &runtime_for_contact_more,
            core,
            contact_load_tx_for_more.clone(),
            scope,
            query,
            Some(cursor),
            contact_load_generation_for_more.get(),
        );
    });

    let app_weak = app.as_weak();
    let contacts_for_new = Rc::clone(&contact_state);
    let inbox_for_contact_new = Rc::clone(&state);
    let runtime_for_contact_new = Rc::clone(&runtime);
    app.on_new_contact(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let mut directory = contacts_for_new.borrow_mut();
        directory.selected_id = None;
        directory.editing_new = true;
        let scope_account = directory
            .scope
            .strip_prefix("Account:")
            .and_then(|value| value.parse::<i64>().ok());
        directory.new_books.clear();
        drop(directory);
        clear_contact_form(&app);
        // In an account's view the new contact can go to any of its writable
        // address books, including Microsoft 365 contact sub-folders.
        let core = inbox_for_contact_new.borrow().core.clone();
        if let (Some(account_id), Some(core)) = (scope_account, core)
            && let Ok(books) =
                runtime_for_contact_new.block_on(core.list_addressbooks(Some(account_id)))
        {
            let (ids, labels) = contacts::book_choices(&books);
            contacts_for_new.borrow_mut().new_books = ids;
            app.set_contact_book_names(slint::ModelRc::new(slint::VecModel::from(
                labels
                    .into_iter()
                    .map(slint::SharedString::from)
                    .collect::<Vec<_>>(),
            )));
        }
        app.set_contact_has_selection(true);
        app.set_contact_save_status(UiMessage::plain(
            "Add an email address, then save the contact.",
        ));
        apply_contact_rows(&app, &contacts_for_new);
    });

    let app_weak = app.as_weak();
    let contacts_for_save = Rc::clone(&contact_state);
    let inbox_for_contact_save = Rc::clone(&state);
    let runtime_for_save = Rc::clone(&runtime);
    let contact_load_tx_for_save = contact_load_tx.clone();
    let contact_load_generation_for_save = Rc::clone(&contact_load_generation);
    let contacts_loading_for_save = Rc::clone(&contacts_loading);
    app.on_save_contact(
        move |id,
              name,
              email,
              phone,
              company,
              job_title,
              website,
              birthday,
              address,
              notes,
              tags,
              favorite| {
            let Some(app) = app_weak.upgrade() else {
                return;
            };
            let email = email.trim().to_lowercase();
            if email.is_empty() || !email.contains('@') {
                app.set_contact_save_status(UiMessage::plain(
                    "Enter a valid email address before saving.",
                ));
                return;
            }
            let previous = contacts_for_save
                .borrow()
                .contacts
                .iter()
                .find(|contact| contact.id == i64::from(id))
                .cloned();
            let promoting_suggestion = previous
                .as_ref()
                .is_some_and(|contact| !contact.is_managed);
            let new_contact_accounts = contacts_for_save
                .borrow()
                .scope
                .strip_prefix("Account:")
                .and_then(|value| value.parse::<i64>().ok())
                .into_iter()
                .collect::<Vec<_>>();
            let record = ContactRecord {
                id: i64::from(id),
                name: name.trim().to_owned(),
                email,
                phone: phone.trim().to_owned(),
                company: company.trim().to_owned(),
                job_title: job_title.trim().to_owned(),
                website: website.trim().to_owned(),
                birthday: birthday.trim().to_owned(),
                postal_address: address.trim().to_owned(),
                notes: notes.trim().to_owned(),
                tags: tags.trim().to_owned(),
                is_favorite: favorite,
                interactions: previous.as_ref().map_or(0, |contact| contact.interactions),
                last_interacted: previous
                    .as_ref()
                    .and_then(|contact| contact.last_interacted),
                account_ids: previous
                    .as_ref()
                    .map(|contact| contact.account_ids.clone())
                    .unwrap_or(new_contact_accounts),
                is_managed: true,
                // The editor shows the extra values as lines; the picture is
                // kept as stored (it is set with its own call).
                extras: rustmail_core::models::ContactExtras {
                    emails: contacts::lines_of(app.get_contact_more_emails().as_str()),
                    phones: contacts::lines_of(app.get_contact_more_phones().as_str()),
                    addresses: contacts::lines_of(app.get_contact_more_addresses().as_str()),
                    // The kind of a number or address stays with its text.
                    kinds: previous
                        .as_ref()
                        .map(|contact| contact.extras.kinds.clone())
                        .unwrap_or_default(),
                    photo: None,
                },
                has_photo: previous.as_ref().is_some_and(|contact| contact.has_photo),
            };
            let using_core = contacts_for_save.borrow().using_core;
            let core = if using_core {
                let Some(core) = inbox_for_contact_save.borrow().core.clone() else {
                    app.set_contact_save_status(UiMessage::plain(
                        "Could not save: contact storage is unavailable.",
                    ));
                    return;
                };
                Some(core)
            } else {
                None
            };
            let saved = if let Some(core) = core.as_ref() {
                // The list is only valid while the selector shows it.
                let shown = app.get_contact_book_names().row_count();
                let book = if record.id <= 0 {
                    let books = contacts_for_save.borrow();
                    (books.new_books.len() == shown)
                        .then(|| {
                            contacts::chosen_book(&books.new_books, app.get_contact_book_index())
                        })
                        .flatten()
                } else {
                    None
                };
                match runtime_for_save.block_on(core.save_contact_in_book(record, book)) {
                    Ok(saved) => saved,
                    Err(error) => {
                        app.set_contact_save_status(UiMessage::detail(
                            "Could not save contact: {}",
                            error,
                        ));
                        return;
                    }
                }
            } else {
                let mut saved = record;
                if saved.id <= 0 {
                    saved.id = contacts_for_save
                        .borrow()
                        .contacts
                        .iter()
                        .map(|contact| contact.id)
                        .max()
                        .unwrap_or(0)
                        + 1;
                }
                saved
            };
            if let Some(core) = core {
                let (scope, query, generation) = {
                    let mut directory = contacts_for_save.borrow_mut();
                    if promoting_suggestion {
                        directory.scope = "All contacts".to_owned();
                    }
                    directory.begin_core_query();
                    directory.selected_id = Some(saved.id);
                    let generation = contact_load_generation_for_save.get().wrapping_add(1);
                    contact_load_generation_for_save.set(generation);
                    (directory.scope.clone(), directory.query.clone(), generation)
                };
                contacts_loading_for_save.set(true);
                app.set_contact_loading_more(true);
                app.set_contact_save_status(if promoting_suggestion {
                    UiMessage::plain("Saved to contacts.")
                } else {
                    UiMessage::plain("Contact saved.")
                });
                apply_contact_directory(&app, &contacts_for_save);
                spawn_contact_page(
                    &runtime_for_save,
                    core,
                    contact_load_tx_for_save.clone(),
                    scope,
                    query,
                    None,
                    generation,
                );
                return;
            }
            let mut directory = contacts_for_save.borrow_mut();
            if let Some(existing) = directory
                .contacts
                .iter_mut()
                .find(|contact| contact.id == saved.id)
            {
                *existing = saved.clone();
            } else {
                directory.contacts.push(saved.clone());
            }
            directory.selected_id = Some(saved.id);
            directory.editing_new = false;
            drop(directory);
            apply_contact_directory(&app, &contacts_for_save);
            app.set_contact_save_status(UiMessage::plain("Contact saved."));
        },
    );

    let app_weak = app.as_weak();
    let contacts_for_delete = Rc::clone(&contact_state);
    let inbox_for_contact_delete = Rc::clone(&state);
    let runtime_for_delete = Rc::clone(&runtime);
    let contact_load_tx_for_delete = contact_load_tx.clone();
    let contact_load_generation_for_delete = Rc::clone(&contact_load_generation);
    let contacts_loading_for_delete = Rc::clone(&contacts_loading);
    app.on_delete_contact(move |id| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let using_core = contacts_for_delete.borrow().using_core;
        if using_core {
            let Some(core) = inbox_for_contact_delete.borrow().core.clone() else {
                app.set_contact_save_status(UiMessage::plain(
                    "Could not delete: contact storage is unavailable.",
                ));
                return;
            };
            if let Err(error) = runtime_for_delete.block_on(core.delete_contact(i64::from(id))) {
                app.set_contact_save_status(UiMessage::detail(
                    "Could not delete contact: {}",
                    error,
                ));
                return;
            }
            let (scope, query, generation) = {
                let mut directory = contacts_for_delete.borrow_mut();
                directory.begin_core_query();
                let generation = contact_load_generation_for_delete.get().wrapping_add(1);
                contact_load_generation_for_delete.set(generation);
                (directory.scope.clone(), directory.query.clone(), generation)
            };
            contacts_loading_for_delete.set(true);
            app.set_contact_loading_more(true);
            app.set_contact_save_status(UiMessage::plain("Contact deleted."));
            apply_contact_directory(&app, &contacts_for_delete);
            spawn_contact_page(
                &runtime_for_delete,
                core,
                contact_load_tx_for_delete.clone(),
                scope,
                query,
                None,
                generation,
            );
            return;
        }
        let mut directory = contacts_for_delete.borrow_mut();
        directory
            .contacts
            .retain(|contact| contact.id != i64::from(id));
        directory.selected_id = None;
        directory.editing_new = false;
        drop(directory);
        apply_contact_directory(&app, &contacts_for_delete);
        app.set_contact_save_status(UiMessage::plain("Contact deleted."));
    });

    // Import contacts from, and export them to, a vCard or CSV file chosen by
    // the person. The format follows the file's extension.
    let app_weak = app.as_weak();
    let inbox_for_import = Rc::clone(&state);
    let runtime_for_import = Rc::clone(&runtime);
    app.on_import_contacts(move || {
        use rustmail_core::contacts_io::{ContactFormat, MAX_IMPORT_BYTES};
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(core) = inbox_for_import.borrow().core.clone() else {
            app.set_contact_save_status(UiMessage::plain(
                "Could not save: contact storage is unavailable.",
            ));
            return;
        };
        let title = ui_message::translated(&app, &UiMessage::plain("Import contacts"));
        // No filter: mutt's `aliases` file has no extension.
        let mut dialog = rfd::FileDialog::new().set_title(title.to_string());
        if let Some(dir) = rustmail_core::qubes::incoming_dir() {
            dialog = dialog.set_directory(dir);
        }
        let Some(path) = dialog.pick_file()
        else {
            return;
        };
        let result = (|| {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
                .to_owned();
            let size = std::fs::metadata(&path)
                .map_err(|error| error.to_string())?
                .len();
            if size > MAX_IMPORT_BYTES as u64 {
                return Err("the file is larger than 10 MB".to_owned());
            }
            let bytes = std::fs::read(&path).map_err(|error| error.to_string())?;
            let text = String::from_utf8(bytes)
                .map_err(|_| "the file is not UTF-8 text".to_owned())?;
            let format = ContactFormat::guess(&name, &text).ok_or_else(|| {
                "choose a .vcf, .csv, Claws Mail .xml, mutt aliases or Alpine .addressbook file".to_owned()
            })?;
            // Nothing is saved yet: the contacts are listed, and the person
            // chooses which to bring in.
            runtime_for_import
                .block_on(core.file_core().preview_contacts(text, format))
                .map_err(|error| error.to_string())
        })();
        match result {
            Ok(preview) => contact_import::open(&app, preview),
            Err(error) => app.set_contact_save_status(UiMessage::detail(
                "Could not import contacts: {}",
                error,
            )),
        }
    });

    let app_weak = app.as_weak();
    let inbox_for_export = Rc::clone(&state);
    let runtime_for_export = Rc::clone(&runtime);
    app.on_export_contacts(move || {
        use rustmail_core::contacts_io::ContactFormat;
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(core) = inbox_for_export.borrow().core.clone() else {
            app.set_contact_save_status(UiMessage::plain(
                "Could not save: contact storage is unavailable.",
            ));
            return;
        };
        let title = ui_message::translated(&app, &UiMessage::plain("Export contacts"));
        let Some(path) = rfd::FileDialog::new()
            .set_title(title.to_string())
            .set_file_name("contacts.vcf")
            .add_filter("vCard", &["vcf"])
            .add_filter("CSV", &["csv"])
            .save_file()
        else {
            return;
        };
        let result = (|| {
            let format = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(ContactFormat::from_file_name)
                .ok_or_else(|| "name the file .vcf or .csv".to_owned())?;
            let text = runtime_for_export.block_on(core.export_contacts(format))?;
            std::fs::write(&path, text).map_err(|error| error.to_string())
        })();
        match result {
            Ok(()) => app.set_contact_save_status(UiMessage::plain("Contacts exported.")),
            Err(error) => app.set_contact_save_status(UiMessage::detail(
                "Could not export contacts: {}",
                error,
            )),
        }
    });

    // Choose or remove the picture of a saved contact. The picture is scaled
    // down and stored with the contact; CardDAV and Microsoft 365 contacts
    // send it with their next push.
    let app_weak = app.as_weak();
    let contacts_for_photo = Rc::clone(&contact_state);
    let inbox_for_photo = Rc::clone(&state);
    let runtime_for_photo = Rc::clone(&runtime);
    let set_photo = Rc::new(move |id: i32, choose: bool| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(core) = inbox_for_photo.borrow().core.clone() else {
            app.set_contact_save_status(UiMessage::plain(
                "Could not save: contact storage is unavailable.",
            ));
            return;
        };
        let photo = if choose {
            let title = ui_message::translated(&app, &UiMessage::plain("Choose a picture"));
            let Some(path) = rfd::FileDialog::new()
                .set_title(title.to_string())
                .add_filter("Pictures", &["png", "jpg", "jpeg", "gif", "webp"])
                .pick_file()
            else {
                return;
            };
            match contacts::photo_from_file(&path) {
                Ok(bytes) => Some(bytes),
                Err(error) => {
                    app.set_contact_save_status(UiMessage::detail(
                        "Could not set the picture: {}",
                        error,
                    ));
                    return;
                }
            }
        } else {
            None
        };
        let image = photo.as_deref().and_then(contacts::photo_image);
        if let Err(error) =
            runtime_for_photo.block_on(core.set_contact_photo(i64::from(id), photo.clone()))
        {
            app.set_contact_save_status(UiMessage::detail(
                "Could not set the picture: {}",
                error,
            ));
            return;
        }
        {
            let mut directory = contacts_for_photo.borrow_mut();
            if let Some(contact) = directory
                .contacts
                .iter_mut()
                .find(|contact| contact.id == i64::from(id))
            {
                contact.has_photo = photo.is_some();
            }
            directory.photo = image.map(|image| (i64::from(id), image));
        }
        apply_contact_directory(&app, &contacts_for_photo);
        app.set_contact_save_status(if choose {
            UiMessage::plain("Contact picture saved.")
        } else {
            UiMessage::plain("Contact picture removed.")
        });
    });
    let choose_photo = Rc::clone(&set_photo);
    app.on_choose_contact_photo(move |id| choose_photo(id, true));
    app.on_remove_contact_photo(move |id| set_photo(id, false));

    // Contacts are not part of the launch-critical snapshot. Loading the
    // directory only when its workspace is opened keeps startup I/O and the
    // retained Slint model proportional to what the user is actually viewing.
    let app_weak = app.as_weak();
    let contacts_for_load = Rc::clone(&contact_state);
    let contacts_loaded_for_load = Rc::clone(&contacts_loaded);
    let contacts_loading_for_load = Rc::clone(&contacts_loading);
    let inbox_for_contact_load = Rc::clone(&state);
    let runtime_for_contact_load = Rc::clone(&runtime);
    let contact_load_tx_for_load = contact_load_tx.clone();
    let contact_load_generation_for_load = Rc::clone(&contact_load_generation);
    app.on_load_contacts(move || {
        if contacts_loaded_for_load.get() || contacts_loading_for_load.replace(true) {
            return;
        }
        let Some(app) = app_weak.upgrade() else {
            contacts_loading_for_load.set(false);
            return;
        };
        let Some(core) = inbox_for_contact_load.borrow().core.clone() else {
            contacts_loading_for_load.set(false);
            app.set_contact_save_status(UiMessage::plain(
                "Local contact storage is still starting…",
            ));
            return;
        };
        let (scope, query, generation) = {
            let mut directory = contacts_for_load.borrow_mut();
            directory.begin_core_query();
            let generation = contact_load_generation_for_load.get().wrapping_add(1);
            contact_load_generation_for_load.set(generation);
            (directory.scope.clone(), directory.query.clone(), generation)
        };
        app.set_contact_loading_more(true);
        app.set_contact_save_status(UiMessage::plain("Loading contacts…"));
        apply_contact_directory(&app, &contacts_for_load);
        spawn_contact_page(
            &runtime_for_contact_load,
            core,
            contact_load_tx_for_load.clone(),
            scope,
            query,
            None,
            generation,
        );
    });

    // The calendar is always backed by the standalone local calendar store.
    // Provider sync enriches the same store but is never required to use it.
    let calendar_today = Local::now().date_naive();
    app.global::<CalendarAgendaNavigation>()
        .on_index(calendar::agenda_row_index);
    let calendar_state = Rc::new(RefCell::new(LocalCalendarState::new(calendar_today)));
    app.set_calendar_sources(Rc::clone(&calendar_state.borrow().source_rows).into());
    let calendar_editing_event_id = Rc::new(Cell::new(None::<i64>));

    let app_weak = app.as_weak();
    let calendar_for_navigation = Rc::clone(&calendar_state);
    let inbox_for_calendar_navigation = Rc::clone(&state);
    let runtime_for_navigation = Rc::clone(&runtime);
    app.on_calendar_navigate(move |scope, direction| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let today = Local::now().date_naive();
        let mut calendar = calendar_for_navigation.borrow_mut();
        calendar.navigate(scope.as_str(), direction);
        if let Some(core) = inbox_for_calendar_navigation.borrow().core.clone()
            && let Err(error) = refresh_calendar_events(
                &core,
                &runtime_for_navigation,
                &mut calendar,
                &inbox_for_calendar_navigation.borrow().connected_accounts,
            )
        {
            app.set_sync_status(UiMessage::detail("Could not load calendar: {}", error));
        }
        apply_calendar(&app, &calendar, today);
        app.set_calendar_agenda_scroll_request(
            app.get_calendar_agenda_scroll_request().wrapping_add(1),
        );
    });

    let app_weak = app.as_weak();
    let calendar_for_selection = Rc::clone(&calendar_state);
    let inbox_for_calendar_selection = Rc::clone(&state);
    let runtime_for_selection = Rc::clone(&runtime);
    app.on_calendar_select_date(move |date| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Ok(date) = NaiveDate::parse_from_str(date.as_str(), "%Y-%m-%d") else {
            return;
        };
        let today = Local::now().date_naive();
        let mut calendar = calendar_for_selection.borrow_mut();
        calendar.selected_date = date;
        calendar.visible_month = first_of_month(date);
        if let Some(core) = inbox_for_calendar_selection.borrow().core.clone()
            && let Err(error) = refresh_calendar_events(
                &core,
                &runtime_for_selection,
                &mut calendar,
                &inbox_for_calendar_selection.borrow().connected_accounts,
            )
        {
            app.set_sync_status(UiMessage::detail("Could not load calendar: {}", error));
        }
        apply_calendar(&app, &calendar, today);
        app.set_calendar_agenda_scroll_request(
            app.get_calendar_agenda_scroll_request().wrapping_add(1),
        );
    });

    let app_weak = app.as_weak();
    let calendar_for_view = Rc::clone(&calendar_state);
    let inbox_for_calendar_view = Rc::clone(&state);
    let runtime_for_view = Rc::clone(&runtime);
    app.on_calendar_set_view(move |view| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let today = Local::now().date_naive();
        let mut calendar = calendar_for_view.borrow_mut();
        calendar.set_view(view.as_str());
        if let Some(core) = inbox_for_calendar_view.borrow().core.clone()
            && let Err(error) = refresh_calendar_events(
                &core,
                &runtime_for_view,
                &mut calendar,
                &inbox_for_calendar_view.borrow().connected_accounts,
            )
        {
            app.set_sync_status(UiMessage::detail("Could not load calendar: {}", error));
        }
        apply_calendar(&app, &calendar, today);
        app.set_calendar_agenda_scroll_request(
            app.get_calendar_agenda_scroll_request().wrapping_add(1),
        );
    });

    let app_weak = app.as_weak();
    let calendar_for_filter = Rc::clone(&calendar_state);
    app.on_calendar_toggle_agenda_filter(move |id, checked| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let mut calendar = calendar_for_filter.borrow_mut();
        if checked {
            calendar.agenda_hidden.remove(&i64::from(id));
        } else {
            calendar.agenda_hidden.insert(i64::from(id));
        }
        calendar::apply_agenda(
            &app,
            &calendar,
            Local::now().date_naive(),
            Local::now().time(),
        );
    });
    let app_weak = app.as_weak();
    let calendar_for_clear_filter = Rc::clone(&calendar_state);
    app.on_calendar_clear_agenda_filters(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let mut calendar = calendar_for_clear_filter.borrow_mut();
        calendar.agenda_hidden.clear();
        calendar::apply_agenda(
            &app,
            &calendar,
            Local::now().date_naive(),
            Local::now().time(),
        );
    });

    let app_weak = app.as_weak();
    let calendar_for_source_toggle = Rc::clone(&calendar_state);
    let inbox_for_source_toggle = Rc::clone(&state);
    let runtime_for_source_toggle = Rc::clone(&runtime);
    app.on_calendar_set_source_enabled(move |calendar_id, enabled| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(core) = inbox_for_source_toggle.borrow().core.clone() else {
            return;
        };
        match runtime_for_source_toggle
            .block_on(core.set_calendar_enabled(i64::from(calendar_id), enabled))
        {
            Ok(()) => {
                app.set_sync_status(if enabled {
                    UiMessage::plain("Calendar shown and syncing.")
                } else {
                    UiMessage::plain("Calendar hidden and sync paused.")
                });
                let today = Local::now().date_naive();
                let mut calendar = calendar_for_source_toggle.borrow_mut();
                let _ = refresh_calendar_events(
                    &core,
                    &runtime_for_source_toggle,
                    &mut calendar,
                    &inbox_for_source_toggle.borrow().connected_accounts,
                );
                apply_calendar(&app, &calendar, today);
            }
            Err(error) => {
                app.set_sync_status(UiMessage::detail("Calendar update failed: {}", error))
            }
        }
    });

    // A calendar's colour was chosen in its details: stored on this device
    // (a Microsoft 365 colour is never sent back) and kept by later refreshes.
    {
        let color_app = app.as_weak();
        let color_calendar = Rc::clone(&calendar_state);
        let color_state = Rc::clone(&state);
        let color_runtime = Rc::clone(&runtime);
        app.on_calendar_set_source_color(move |calendar_id, index| {
            let Some(app) = color_app.upgrade() else {
                return;
            };
            let Some(core) = color_state.borrow().core.clone() else {
                return;
            };
            let Some(hex) = usize::try_from(index)
                .ok()
                .and_then(|index| calendar::PALETTE_HEX.get(index))
            else {
                return;
            };
            let store = core.file_core();
            match color_runtime.block_on(
                store.set_calendar_color(i64::from(calendar_id), Some((*hex).to_owned())),
            ) {
                Ok(()) => {
                    let today = Local::now().date_naive();
                    let mut calendar = color_calendar.borrow_mut();
                    let _ = refresh_calendar_events(
                        &core,
                        &color_runtime,
                        &mut calendar,
                        &color_state.borrow().connected_accounts,
                    );
                    apply_calendar(&app, &calendar, today);
                }
                Err(error) => app.set_sync_status(UiMessage::detail(
                    "Could not change the calendar colour: {}",
                    error,
                )),
            }
        });
    }

    let app_weak = app.as_weak();
    let calendar_for_today = Rc::clone(&calendar_state);
    let inbox_for_calendar_today = Rc::clone(&state);
    let runtime_for_today = Rc::clone(&runtime);
    app.on_calendar_today(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let today = Local::now().date_naive();
        let mut calendar = calendar_for_today.borrow_mut();
        calendar.selected_date = today;
        calendar.visible_month = first_of_month(today);
        if let Some(core) = inbox_for_calendar_today.borrow().core.clone()
            && let Err(error) = refresh_calendar_events(
                &core,
                &runtime_for_today,
                &mut calendar,
                &inbox_for_calendar_today.borrow().connected_accounts,
            )
        {
            app.set_sync_status(UiMessage::detail("Could not load calendar: {}", error));
        }
        apply_calendar(&app, &calendar, today);
        app.set_calendar_agenda_scroll_request(
            app.get_calendar_agenda_scroll_request().wrapping_add(1),
        );
    });

    let app_weak = app.as_weak();
    let calendar_for_editor = Rc::clone(&calendar_state);
    let editing_event_for_new = Rc::clone(&calendar_editing_event_id);
    let inbox_for_new_event = Rc::clone(&state);
    app.on_calendar_open_editor(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let mut calendar = calendar_for_editor.borrow_mut();
        editing_event_for_new.set(None);
        app.set_calendar_event_editing(false);
        app.set_calendar_event_title("".into());
        app.set_calendar_event_date(calendar.selected_date.format("%Y-%m-%d").to_string().into());
        app.set_calendar_event_time("09:00".into());
        app.set_calendar_event_duration("60".into());
        calendar::load_event_targets(&app, &mut calendar, None);
        reset_event_options(&app);
        app.set_calendar_event_can_check(
            availability_account(&calendar, &inbox_for_new_event.borrow(), None).is_some(),
        );
        app.set_calendar_editor_open(true);
    });

    let app_weak = app.as_weak();
    let calendar_for_edit = Rc::clone(&calendar_state);
    let editing_event_for_edit = Rc::clone(&calendar_editing_event_id);
    let runtime_for_edit = Rc::clone(&runtime);
    let inbox_for_edit = Rc::clone(&state);
    app.on_calendar_edit_event(move |event_id| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let occurrence_date = app.get_calendar_occurrence_date();
        let occurrence_minutes = app.get_calendar_occurrence_minutes();
        let (event, microsoft) = {
            let calendar = calendar_for_edit.borrow();
            let event = find_occurrence(
                &calendar.events,
                event_id,
                &occurrence_date,
                occurrence_minutes,
            )
            .filter(|event| event.is_local)
            .cloned();
            let microsoft = event.as_ref().is_some_and(|event| {
                calendar
                    .accounts
                    .iter()
                    .any(|account| account.id == event.account_id && account.provider == "microsoft")
            });
            (event, microsoft)
        };
        let Some(event) = event else {
            app.set_sync_status(UiMessage::plain(
                "Only events created in Rustmail can be edited.",
            ));
            return;
        };
        editing_event_for_edit.set(Some(i64::from(event.id)));
        app.set_calendar_event_editing(true);
        app.set_calendar_event_title(event.title.clone().into());
        app.set_calendar_event_date(event.date.format("%Y-%m-%d").to_string().into());
        app.set_calendar_event_time(
            format!(
                "{:02}:{:02}",
                event.start_minutes / 60,
                event.start_minutes % 60
            )
            .into(),
        );
        app.set_calendar_event_duration(event.duration_minutes.to_string().into());
        calendar::load_event_targets(
            &app,
            &mut calendar_for_edit.borrow_mut(),
            Some(event.calendar_id),
        );
        reset_event_options(&app);
        let form = repeat_form_from_rrule(&event.recurrence);
        app.set_calendar_event_reminder(
            event
                .reminder_minutes
                .map_or(-1, |minutes| minutes.clamp(0, 40_320) as i32),
        );
        app.set_calendar_event_more_open(event.reminder_minutes.is_some() || form.kind != "none");
        app.set_calendar_event_repeat(form.kind.into());
        app.set_calendar_event_interval(form.interval.into());
        app.set_calendar_event_weekdays(form.weekdays);
        app.set_calendar_event_monthly(form.monthly.into());
        app.set_calendar_event_month_days(form.month_days.into());
        app.set_calendar_event_month_weekday(form.month_weekday.into());
        app.set_calendar_event_end_kind(form.end_kind.into());
        app.set_calendar_event_end_value(form.end_value.into());
        // A repeating Microsoft 365 event can be changed for one occurrence.
        app.set_calendar_event_series(microsoft && !event.recurrence.is_empty());
        app.set_calendar_event_can_check(microsoft);
        app.set_calendar_event_attendees(
            calendar_save::attendee_field_text(&event.attendee_addresses).into(),
        );
        if !event.attendee_addresses.is_empty() {
            app.set_calendar_event_more_open(true);
        }
        if microsoft && !event.attendee_addresses.is_empty() {
            // One bounded request per opening of the editor, off the UI thread.
            let addresses: Vec<String> = event
                .attendee_addresses
                .iter()
                .map(|address| address.email.clone())
                .take(20)
                .collect();
            let (account_id, start_ms) = (event.account_id, event.occurrence_start);
            let end_ms = start_ms + i64::from(event.duration_minutes) * 60_000;
            if let Some(core) = inbox_for_edit.borrow().core.clone().map(|core| core.file_core()) {
                let weak = app.as_weak();
                runtime_for_edit.spawn(async move {
                    let Ok(answers) = core
                        .exchange_free_busy(account_id, addresses, start_ms, end_ms)
                        .await
                    else {
                        return;
                    };
                    let text = free_busy_summary(&answers, start_ms, end_ms);
                    let _ = weak.upgrade_in_event_loop(move |app| {
                        if app.get_calendar_editor_open() && app.get_calendar_event_editing() {
                            app.set_calendar_event_busy(text.into());
                        }
                    });
                });
            }
        }
        app.set_calendar_editor_open(true);
    });

    let app_weak = app.as_weak();
    let calendar_for_check = Rc::clone(&calendar_state);
    let editing_event_for_check = Rc::clone(&calendar_editing_event_id);
    let runtime_for_check = Rc::clone(&runtime);
    let inbox_for_check = Rc::clone(&state);
    app.on_calendar_check_availability(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some((start_ms, end_ms)) = calendar_save::event_window(
            app.get_calendar_event_date().as_str(),
            app.get_calendar_event_time().as_str(),
            app.get_calendar_event_duration().as_str(),
        ) else {
            app.set_sync_status(UiMessage::plain(
                "Enter a valid date, time and duration to check availability.",
            ));
            return;
        };
        let people = match calendar_save::parse_attendees(app.get_calendar_event_attendees().as_str()) {
            Ok(people) => people,
            Err(message) => {
                app.set_sync_status(message);
                return;
            }
        };
        let Some(account_id) = availability_account(
            &calendar_for_check.borrow(),
            &inbox_for_check.borrow(),
            editing_event_for_check.get(),
        ) else {
            return;
        };
        let addresses: Vec<String> = people.into_iter().map(|person| person.email).take(20).collect();
        let Some(core) = inbox_for_check
            .borrow()
            .core
            .clone()
            .map(|core| core.file_core())
        else {
            return;
        };
        app.set_calendar_event_busy("".into());
        let weak = app.as_weak();
        runtime_for_check.spawn(async move {
            let text = match core
                .exchange_free_busy(account_id, addresses, start_ms, end_ms)
                .await
            {
                Ok(answers) => free_busy_summary(&answers, start_ms, end_ms),
                Err(error) => format!("{error}"),
            };
            let _ = weak.upgrade_in_event_loop(move |app| {
                if app.get_calendar_editor_open() {
                    app.set_calendar_event_busy(text.into());
                }
            });
        });
    });

    let app_weak = app.as_weak();
    let calendar_for_delete = Rc::clone(&calendar_state);
    let runtime_for_calendar_delete = Rc::clone(&runtime);
    let inbox_for_calendar_delete = Rc::clone(&state);
    let editing_event_for_delete = Rc::clone(&calendar_editing_event_id);
    app.on_calendar_delete_event(move |event_id| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let is_local = calendar_for_delete
            .borrow()
            .events
            .iter()
            .any(|event| event.id == event_id && event.is_local);
        if !is_local {
            app.set_sync_status(UiMessage::plain(
                "Only events created in Rustmail can be deleted.",
            ));
            return;
        }
        let Some(core) = inbox_for_calendar_delete.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain("Calendar storage is unavailable."));
            return;
        };
        if let Err(error) =
            runtime_for_calendar_delete.block_on(core.delete_event(i64::from(event_id)))
        {
            app.set_sync_status(UiMessage::detail("Could not delete event: {}", error));
            return;
        }
        if editing_event_for_delete.get() == Some(i64::from(event_id)) {
            editing_event_for_delete.set(None);
            app.set_calendar_editor_open(false);
            app.set_calendar_event_editing(false);
        }
        let today = Local::now().date_naive();
        let mut calendar = calendar_for_delete.borrow_mut();
        if let Err(error) = refresh_calendar_events(
            &core,
            &runtime_for_calendar_delete,
            &mut calendar,
            &inbox_for_calendar_delete.borrow().connected_accounts,
        ) {
            app.set_sync_status(UiMessage::detail(
                "Event deleted, but refresh failed: {}",
                error,
            ));
        } else {
            app.set_sync_status(UiMessage::plain("Event deleted."));
        }
        apply_calendar(&app, &calendar, today);
    });

    // Delete part of a repeating Microsoft 365 event.
    let app_weak = app.as_weak();
    let calendar_for_scope = Rc::clone(&calendar_state);
    let runtime_for_scope = Rc::clone(&runtime);
    let inbox_for_scope = Rc::clone(&state);
    app.on_calendar_delete_event_scope(move |event_id, date, minutes, scope| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let event = find_occurrence(&calendar_for_scope.borrow().events, event_id, &date, minutes)
            .filter(|event| event.is_local)
            .cloned();
        let Some(event) = event else {
            app.set_sync_status(UiMessage::plain(
                "Only events created in Rustmail can be deleted.",
            ));
            return;
        };
        let Some(core) = inbox_for_scope.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain("Calendar storage is unavailable."));
            return;
        };
        let id = i64::from(event.id);
        let engine = core.file_core();
        let result = runtime_for_scope.block_on(async {
            match scope.as_str() {
                "occurrence" => engine.exchange_cancel_occurrence(id, event.occurrence_start).await,
                "following" => engine.end_series_before(id, event.occurrence_start).await,
                _ => engine.delete_event(id, false).await,
            }
        });
        if let Err(error) = result {
            app.set_sync_status(UiMessage::detail("Could not delete event: {}", error));
            return;
        }
        let today = Local::now().date_naive();
        let mut calendar = calendar_for_scope.borrow_mut();
        let refreshed = refresh_calendar_events(
            &core,
            &runtime_for_scope,
            &mut calendar,
            &inbox_for_scope.borrow().connected_accounts,
        );
        app.set_sync_status(match refreshed {
            Ok(()) => UiMessage::plain("Event deleted."),
            Err(error) => UiMessage::detail("Event deleted, but refresh failed: {}", error),
        });
        apply_calendar(&app, &calendar, today);
    });

    let app_weak = app.as_weak();
    let calendar_for_save = Rc::clone(&calendar_state);
    let runtime_for_calendar_save = Rc::clone(&runtime);
    let inbox_for_calendar_save = Rc::clone(&state);
    let editing_event_for_save = Rc::clone(&calendar_editing_event_id);
    app.on_calendar_save_event(move |title, date, time, duration, target| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(core) = inbox_for_calendar_save.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain("Calendar storage is unavailable."));
            return;
        };
        let occurrence_date = app.get_calendar_occurrence_date();
        let occurrence_minutes = app.get_calendar_occurrence_minutes();
        let editing_event = editing_event_for_save.get().and_then(|event_id| {
            find_occurrence(
                &calendar_for_save.borrow().events,
                event_id as i32,
                &occurrence_date,
                occurrence_minutes,
            )
            .filter(|event| event.is_local)
            .cloned()
        });
        // The calendar chosen in the editor; only a new event uses it.
        let chosen_target = calendar_for_save
            .borrow()
            .event_targets
            .get(usize::try_from(target).unwrap_or(usize::MAX))
            .cloned();
        let device_only = editing_event.is_none()
            && chosen_target
                .as_ref()
                .is_none_or(|target| target.calendar_id.is_none());
        let form = calendar_save::EventForm {
            title: title.to_string(),
            date: date.to_string(),
            time: time.to_string(),
            duration: duration.to_string(),
            reminder_minutes: app.get_calendar_event_reminder(),
            repeat: RepeatForm {
                kind: app.get_calendar_event_repeat().to_string(),
                interval: app.get_calendar_event_interval().to_string(),
                weekdays: app.get_calendar_event_weekdays(),
                monthly: app.get_calendar_event_monthly().to_string(),
                month_days: app.get_calendar_event_month_days().to_string(),
                month_weekday: app.get_calendar_event_month_weekday().to_string(),
                end_kind: app.get_calendar_event_end_kind().to_string(),
                end_value: app.get_calendar_event_end_value().to_string(),
            },
            this_occurrence_only: app.get_calendar_event_series()
                && app.get_calendar_event_scope() == "occurrence",
            new_event_account_id: chosen_target
                .as_ref()
                .map_or(0, |target| target.account_id),
            new_event_calendar_id: chosen_target
                .as_ref()
                .and_then(|target| target.calendar_id),
            attendees: app.get_calendar_event_attendees().to_string(),
        };
        let saved = match calendar_save::save_event(
            &core,
            &runtime_for_calendar_save,
            &form,
            editing_event,
        ) {
            Ok(saved) => saved,
            Err(message) => {
                app.set_sync_status(message);
                return;
            }
        };
        let today = Local::now().date_naive();
        let mut calendar = calendar_for_save.borrow_mut();
        calendar.selected_date = saved.date;
        calendar.visible_month = first_of_month(saved.date);
        let refresh_result = refresh_calendar_events(
            &core,
            &runtime_for_calendar_save,
            &mut calendar,
            &inbox_for_calendar_save.borrow().connected_accounts,
        );
        apply_calendar(&app, &calendar, today);
        editing_event_for_save.set(None);
        app.set_calendar_event_editing(false);
        app.set_calendar_editor_open(false);
        match (saved.options_error, refresh_result) {
            (Some(error), _) => app.set_sync_status(UiMessage::detail(
                "Event saved, but its reminder or repeat could not be set: {}",
                error,
            )),
            (None, Ok(())) if device_only => app.set_sync_status(UiMessage::plain(
                "Event saved on this device only.",
            )),
            (None, Ok(())) => app.set_sync_status(UiMessage::plain(
                "Event saved. Provider sync will run when enabled.",
            )),
            (None, Err(error)) => app.set_sync_status(UiMessage::detail(
                "Event saved, but refresh failed: {}",
                error,
            )),
        }
    });

    let app_weak = app.as_weak();
    let runtime_for_event_task = Rc::clone(&runtime);
    let inbox_for_event_task = Rc::clone(&state);
    let editing_event_for_task = Rc::clone(&calendar_editing_event_id);
    app.on_calendar_create_task(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(event_id) = editing_event_for_task.get() else {
            return;
        };
        let Some(core) = inbox_for_event_task.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain("Calendar storage is unavailable."));
            return;
        };
        match runtime_for_event_task.block_on(core.file_core().task_create_from_event(event_id)) {
            Ok(_) => {
                app.set_calendar_event_editing(false);
                editing_event_for_task.set(None);
                app.set_calendar_editor_open(false);
                app.set_sync_status(UiMessage::plain("Task created from the event."));
            }
            Err(error) => app.set_sync_status(UiMessage::detail(
                "Could not create the task: {}",
                error,
            )),
        }
    });

    // Blitz wakes Slint only when a decoded image/font resource is ready. A
    // coalesced one-shot gives its message queue time to settle and prevents a
    // renderer feedback loop; unlike the old repeated timer it has no idle
    // wakeups.
    let resource_renderer = Rc::clone(&email_renderer);
    let resource_app = app.as_weak();
    let resource_callback_pending = Rc::new(Cell::new(false));
    app.on_refresh_email_resources(move || {
        if resource_callback_pending.replace(true) {
            return;
        }
        let renderer = Rc::clone(&resource_renderer);
        let app = resource_app.clone();
        let pending = Rc::clone(&resource_callback_pending);
        Timer::single_shot(Duration::from_millis(50), move || {
            pending.set(false);
            if !renderer.borrow_mut().poll_resources() {
                return;
            }
            let Some(app) = app.upgrade() else {
                return;
            };
            if !use_wgpu {
                let (width, height) = email_viewport_size(&app);
                match renderer.borrow_mut().render_cpu_if_needed(
                    width,
                    height,
                    app.window().scale_factor(),
                ) {
                    Ok(Some(frame)) => apply_cpu_frame(&app, frame),
                    Ok(None) => {}
                    Err(error) => {
                        app.global::<EmailReader>().set_notice(error.clone().into());
                        app.set_text_mode(true);
                        app.set_render_status(UiMessage::detail(
                            "Email resource render failed: {}",
                            error,
                        ));
                    }
                }
            }
            sync_reader_metadata(&app, &renderer);
            app.window().request_redraw();
        });
    });
    // Message bodies are fetched lazily by the core. Keep a receiver alive
    // from startup so opening an uncached rich message cannot miss the event
    // that replaces its temporary snippet with the real body.
    let pending_core_updates = Arc::new(Mutex::new(PendingCoreUpdates::default()));
    let core_updates_wake = UiWake::new(app.as_weak(), |app| app.invoke_drain_core_updates());

    let (message_load_raw_tx, message_load_rx) = bounded_ui_channel::<MessageLoadUpdate>();
    let message_load_tx = UiSender::new(
        message_load_raw_tx,
        UiWake::new(app.as_weak(), |app| app.invoke_drain_message_load_updates()),
    );
    // One active read and one replaceable pending selection. Never build a
    // queue of expanded bodies while the user moves quickly through the list.
    let (body_requests, body_request_rx) =
        tokio::sync::watch::channel(None::<(u64, (CoreMailSource, MailMessage, Option<i64>))>);
    let body_requests = Rc::new(body_requests);
    let body_generation = Rc::new(Cell::new(0_u64));
    let body_pending = Rc::new(Cell::new(None::<(i32, Option<i64>, u64)>));
    let body_updates = message_load_tx.clone();
    runtime.spawn(latest_load::run(
        body_request_rx,
        |(core, row, selected_message_id)| async move {
            let result = core.load_conversation(&row, selected_message_id).await;
            (row.id, result)
        },
        move |generation, (id, result)| {
            let updates = body_updates.clone();
            async move {
                let _ = updates
                    .send(MessageLoadUpdate {
                        generation,
                        id,
                        result,
                    })
                    .await;
            }
        },
    ));
    let body_state = Rc::clone(&state);
    let pending = body_pending.clone();
    let generation = body_generation.clone();
    let requests = body_requests.clone();
    app.global::<EmailReader>().on_ensure_body(move |id| {
        let load = {
            let state = body_state.borrow();
            let selected_row = state
                .selected_id
                .and_then(|selected_id| state.messages.iter().find(|row| row.id == selected_id));
            let request_matches = selected_row.is_some_and(|row| row.id == id)
                || state
                    .conversation_messages
                    .iter()
                    .any(|message| message.id == id);
            let selected_message_id = if selected_row.is_some_and(|row| row.id == id) {
                selected_row.and_then(|row| {
                    (state.conversation_owner_id == Some(row.id))
                        .then(|| {
                            state
                                .conversation_messages
                                .get(state.conversation_selected_index)
                                .map(|message| i64::from(message.id))
                        })
                        .flatten()
                })
            } else {
                Some(i64::from(id))
            };
            state.core.clone().zip(
                request_matches
                    .then(|| selected_row.cloned())
                    .flatten()
                    .filter(|row| row.thread_id.is_some())
                    .map(|row| (row, selected_message_id)),
            )
        };
        if let Some((core, (mut row, selected_message_id))) = load {
            let request_id = row.id;
            if pending.get().is_some_and(|(active, message, _)| {
                active == request_id && message == selected_message_id
            }) {
                return;
            }
            let next = generation.get().wrapping_add(1);
            generation.set(next);
            pending.set(Some((request_id, selected_message_id, next)));
            row.html = None;
            row.text = None;
            requests.send_replace(Some((next, (core, row, selected_message_id))));
        } else if pending.get().is_some_and(|(active, _, _)| active != id) {
            generation.set(generation.get().wrapping_add(1));
            pending.set(None);
            requests.send_replace(None);
        }
    });
    // "Download message" on a Microsoft 365 message kept as headers only (or
    // rebuilt): fetch the whole message; the core announces the updated thread
    // and the reader shows the new text.
    {
        let download_app = app.as_weak();
        let download_state = Rc::clone(&state);
        let download_runtime = Rc::clone(&runtime);
        app.global::<EmailReader>().on_download_full(move |message_id| {
            let Some(app) = download_app.upgrade() else {
                return;
            };
            let Some(core) = download_state.borrow().core.clone() else {
                return;
            };
            app.global::<EmailReader>().set_stub_busy(true);
            let core = core.file_core();
            let weak = download_app.clone();
            download_runtime.spawn(async move {
                let result = core
                    .exchange_download_message(i64::from(message_id))
                    .await;
                let _ = weak.upgrade_in_event_loop(move |app| {
                    app.global::<EmailReader>().set_stub_busy(false);
                    if let Err(error) = result {
                        app.set_sync_status(UiMessage::detail(
                            "Could not download the message: {}",
                            error,
                        ));
                    }
                });
            });
        });
    }
    // The Redirect dialog's button.
    {
        let redirect_app = app.as_weak();
        let redirect_state = Rc::clone(&state);
        let redirect_runtime = Rc::clone(&runtime);
        // The address a question was already asked about, and how many were.
        let asked = Cell::new((String::new(), 0usize));
        app.global::<RedirectUi>().on_send(move || {
            let Some(app) = redirect_app.upgrade() else {
                return;
            };
            let ui = app.global::<RedirectUi>();
            let Some(core) = redirect_state.borrow().core.clone() else {
                return;
            };
            if ui.get_busy() || ui.get_address().trim().is_empty() {
                return;
            }
            let (message_id, to) = (i64::from(ui.get_message_id()), ui.get_address().to_string());
            if app.global::<SafetyUi>().get_send_guard() {
                let (about, count) = asked.take();
                let count = if about == to { count } else { 0 };
                let warnings = redirect_runtime.block_on(core.redirect_warnings(message_id, &to));
                if let Some(warning) = warnings.into_iter().nth(count) {
                    ui.set_status(translated(&app, &redirect_question(warning)));
                    asked.set((to, count + 1));
                    return;
                }
            }
            ui.set_busy(true);
            ui.set_status("".into());
            let weak = redirect_app.clone();
            redirect_runtime.spawn(async move {
                let result = core.redirect_message(message_id, &to).await;
                let _ = weak.upgrade_in_event_loop(move |app| {
                    let ui = app.global::<RedirectUi>();
                    ui.set_busy(false);
                    match result {
                        Ok(()) => {
                            ui.set_open(false);
                            app.set_sync_status(UiMessage::plain("The message was redirected."));
                        }
                        // The server's own words, under the address to fix.
                        Err(error) => ui.set_status(error.into()),
                    }
                });
            });
        });
    }

    // "Cancel article…" on one of your own newsgroup articles, once confirmed.
    {
        let cancel_app = app.as_weak();
        let cancel_state = Rc::clone(&state);
        let cancel_runtime = Rc::clone(&runtime);
        app.global::<NewsCancelUi>().on_confirmed(move |message_id| {
            let Some(app) = cancel_app.upgrade() else {
                return;
            };
            let Some(core) = cancel_state.borrow().core.clone() else {
                return;
            };
            app.set_sync_status(UiMessage::plain("Cancelling the article…"));
            let core = core.file_core();
            let weak = cancel_app.clone();
            cancel_runtime.spawn(async move {
                let result = core.cancel_news_article(i64::from(message_id)).await;
                let _ = weak.upgrade_in_event_loop(move |app| match result {
                    Ok(()) => app.set_sync_status(UiMessage::plain("The article was cancelled.")),
                    Err(error) => app.set_sync_status(UiMessage::detail(
                        "Could not cancel the article: {}",
                        error,
                    )),
                });
            });
        });
    }
    // "Accept" / "Maybe" / "Decline" on a meeting invitation in the open
    // message: the answer is stored on the event and mailed to the organizer.
    {
        let invite_app = app.as_weak();
        let invite_state = Rc::clone(&state);
        let invite_runtime = Rc::clone(&runtime);
        app.global::<EmailReader>().on_answer_invite(move |response| {
            let Some(app) = invite_app.upgrade() else {
                return;
            };
            let reader = app.global::<EmailReader>();
            let event_id = i64::from(reader.get_invite_event_id());
            let Some(core) = invite_state.borrow().core.clone() else {
                return;
            };
            if event_id <= 0 || reader.get_invite_busy() {
                return;
            }
            reader.set_invite_busy(true);
            let weak = invite_app.clone();
            let response = response.to_string();
            invite_runtime.spawn(async move {
                let result = core.answer_invitation(event_id, &response).await;
                let _ = weak.upgrade_in_event_loop(move |app| {
                    let reader = app.global::<EmailReader>();
                    reader.set_invite_busy(false);
                    match result {
                        Ok(()) => {
                            if i64::from(reader.get_invite_event_id()) == event_id {
                                reader.set_invite_answer(response.into());
                            }
                            app.set_sync_status(UiMessage::plain("Your answer to the invitation was sent."));
                        }
                        Err(error) => app.set_sync_status(UiMessage::detail(
                            "Could not answer the invitation: {}",
                            error,
                        )),
                    }
                });
            });
        });
    }
    // "Send receipt": the sender asked for a read receipt and the person said
    // yes. One message, sent straight away; the reader hides the offer after.
    {
        let receipt_app = app.as_weak();
        let receipt_state = Rc::clone(&state);
        let receipt_runtime = Rc::clone(&runtime);
        app.global::<EmailReader>().on_send_receipt(move |message_id| {
            let Some(app) = receipt_app.upgrade() else {
                return;
            };
            let Some(core) = receipt_state.borrow().core.clone() else {
                return;
            };
            if app.global::<EmailReader>().get_receipt_busy() {
                return;
            }
            app.global::<EmailReader>().set_receipt_busy(true);
            let core = core.file_core();
            let weak = receipt_app.clone();
            receipt_runtime.spawn(async move {
                let result = core.send_read_receipt(i64::from(message_id)).await;
                let _ = weak.upgrade_in_event_loop(move |app| {
                    let reader = app.global::<EmailReader>();
                    reader.set_receipt_busy(false);
                    match result {
                        Ok(()) => {
                            mail_render_projection::note_receipt_sent(i64::from(message_id));
                            if reader.get_receipt_message_id() == message_id {
                                reader.set_receipt_to("".into());
                            }
                            app.set_sync_status(UiMessage::plain("Read receipt sent."));
                        }
                        Err(error) => app.set_sync_status(UiMessage::detail(
                            "Could not send the read receipt: {}",
                            error,
                        )),
                    }
                });
            });
        });
    }
    // "Ignore": the person will not answer the receipt request; it is not
    // offered again and nothing is sent.
    {
        let ignore_app = app.as_weak();
        let ignore_state = Rc::clone(&state);
        let ignore_runtime = Rc::clone(&runtime);
        app.global::<EmailReader>().on_ignore_receipt(move |message_id| {
            let Some(app) = ignore_app.upgrade() else {
                return;
            };
            let Some(core) = ignore_state.borrow().core.clone() else {
                return;
            };
            let core = core.file_core();
            let weak = ignore_app.clone();
            app.global::<EmailReader>().set_receipt_to("".into());
            mail_render_projection::note_receipt_sent(i64::from(message_id));
            ignore_runtime.spawn(async move {
                if let Err(error) = core.ignore_read_receipt(i64::from(message_id)).await {
                    let _ = weak.upgrade_in_event_loop(move |app| {
                        app.set_sync_status(UiMessage::detail(
                            "Could not save the choice: {}",
                            error,
                        ))
                    });
                }
            });
        });
    }
    let (mail_list_raw_tx, mail_list_rx) = bounded_ui_channel::<MailListUpdate>();
    let mail_list_tx = UiSender::new(
        mail_list_raw_tx,
        UiWake::new(app.as_weak(), |app| app.invoke_drain_mail_list_updates()),
    );
    let mail_list_rx = Rc::new(RefCell::new(mail_list_rx));
    let mail_list_refresh_requested = Rc::new(Cell::new(false));
    let mail_list_refresh_in_progress = Rc::new(Cell::new(false));
    let mail_pagination_generation = Rc::new(Cell::new(0_u64));
    let mail_pagination_in_progress = Rc::new(Cell::new(false));
    let (mail_metadata_raw_tx, mail_metadata_rx) = bounded_ui_channel::<MailMetadataUpdate>();
    let mail_metadata_tx = UiSender::new(
        mail_metadata_raw_tx,
        UiWake::new(app.as_weak(), |app| {
            app.invoke_drain_mail_metadata_updates()
        }),
    );
    let mail_metadata_rx = Rc::new(RefCell::new(mail_metadata_rx));
    let mail_metadata_refresh_requested = Rc::new(Cell::new(false));
    let mail_metadata_refresh_in_progress = Rc::new(Cell::new(false));
    let (folder_raw_tx, folder_rx) = bounded_ui_channel::<FolderMutationUpdate>();
    let folder_tx = UiSender::new(
        folder_raw_tx,
        UiWake::new(app.as_weak(), |app| app.invoke_drain_folder_updates()),
    );
    let folder_rx = Rc::new(RefCell::new(folder_rx));
    let folder_update_state = Rc::clone(&state);
    let folder_update_runtime = Rc::clone(&runtime);
    let folder_update_app = app.as_weak();
    app.on_drain_folder_updates(move || {
        while let Ok(update) = folder_rx.borrow_mut().try_recv() {
            let Some(app) = folder_update_app.upgrade() else {
                return;
            };
            if let Some(metadata) = update.metadata.filter(|metadata| {
                snapshot_is_current(&folder_update_state, metadata.account_revision)
            }) {
                let mut state = folder_update_state.borrow_mut();
                state.set_scope(metadata.scope);
                state.mailboxes = metadata.mailboxes;
                state.unified_mailboxes = metadata.unified_mailboxes;
                state.inbox_count = metadata.inbox_count;
                if let Some(parent_id) = update.reveal_parent_id {
                    state.initialized_sidebar_folders.insert(parent_id);
                    state.collapsed_folder_ids.remove(&parent_id);
                }
                drop(state);
                if let Err(error) = refresh_from_source(
                    &app,
                    &folder_update_state,
                    &folder_update_runtime,
                    false,
                    &[],
                ) {
                    app.set_render_status(UiMessage::detail("Mail refresh failed: {}", error));
                }
            }
            app.set_sync_status(update.message);
        }
    });

    let section_toggle_state = Rc::clone(&state);
    let section_toggle_app = app.as_weak();
    app.on_toggle_sidebar_section(move |key, open| {
        if open {
            section_toggle_state
                .borrow_mut()
                .collapsed_sidebar_sections
                .remove(key.as_str());
        } else {
            section_toggle_state
                .borrow_mut()
                .collapsed_sidebar_sections
                .insert(key.to_string());
        }
        let animate = section_toggle_app
            .upgrade()
            .is_some_and(|app| app.global::<MotionSettings>().get_enabled());
        refresh_sidebar_with_motion(&section_toggle_state, animate);
    });

    let folder_toggle_state = Rc::clone(&state);
    let folder_toggle_app = app.as_weak();
    app.on_toggle_folder(move |folder_id, expanded| {
        let folder_id = i64::from(folder_id);
        if expanded {
            folder_toggle_state
                .borrow_mut()
                .collapsed_folder_ids
                .remove(&folder_id);
        } else {
            folder_toggle_state
                .borrow_mut()
                .collapsed_folder_ids
                .insert(folder_id);
        }
        let animate = folder_toggle_app
            .upgrade()
            .is_some_and(|app| app.global::<MotionSettings>().get_enabled());
        refresh_sidebar_with_motion(&folder_toggle_state, animate);
    });

    let folder_filter_state = Rc::clone(&state);
    app.on_filter_folders(move |query| {
        folder_filter_state.borrow_mut().folder_filter = query.to_string();
        refresh_sidebar(&folder_filter_state);
    });

    let create_folder_state = Rc::clone(&state);
    let create_folder_runtime = Rc::clone(&runtime);
    let create_folder_updates = folder_tx.clone();
    app.on_create_folder(move |account_id, parent_id, name| {
        let Some(core) = create_folder_state.borrow().core.clone() else {
            return;
        };
        let scope = create_folder_state.borrow().scope;
        let updates = create_folder_updates.clone();
        let name = name.to_string();
        create_folder_runtime.spawn(async move {
            let result = core
                .create_folder(
                    i64::from(account_id),
                    (parent_id >= 0).then_some(i64::from(parent_id)),
                    name,
                )
                .await;
            let metadata = if result.is_ok() {
                core.load_mail_metadata(scope).await.ok()
            } else {
                None
            };
            let message = match result {
                Ok(()) => UiMessage::plain("Folder created."),
                Err(error) => UiMessage::detail("Could not create folder: {}", error),
            };
            let _ = updates
                .send(FolderMutationUpdate {
                    message,
                    metadata,
                    reveal_parent_id: (parent_id >= 0).then_some(i64::from(parent_id)),
                })
                .await;
        });
    });

    let rename_folder_state = Rc::clone(&state);
    let rename_folder_runtime = Rc::clone(&runtime);
    let rename_folder_updates = folder_tx.clone();
    app.on_rename_folder(move |folder_id, name| {
        let Some(core) = rename_folder_state.borrow().core.clone() else {
            return;
        };
        let scope = rename_folder_state.borrow().scope;
        let updates = rename_folder_updates.clone();
        let name = name.to_string();
        rename_folder_runtime.spawn(async move {
            let result = core.rename_folder(i64::from(folder_id), name).await;
            let metadata = if result.is_ok() {
                core.load_mail_metadata(scope).await.ok()
            } else {
                None
            };
            let message = match result {
                Ok(()) => UiMessage::plain("Folder renamed."),
                Err(error) => UiMessage::detail("Could not rename folder: {}", error),
            };
            let _ = updates
                .send(FolderMutationUpdate {
                    message,
                    metadata,
                    reveal_parent_id: None,
                })
                .await;
        });
    });

    let delete_folder_state = Rc::clone(&state);
    let delete_folder_runtime = Rc::clone(&runtime);
    let delete_folder_updates = folder_tx;
    app.on_delete_folder(move |folder_id| {
        let Some(core) = delete_folder_state.borrow().core.clone() else {
            return;
        };
        let folder_id = i64::from(folder_id);
        let (current_scope, selected_folder_is_deleted) = {
            let state = delete_folder_state.borrow();
            let selected_folder_id = match state.scope {
                Scope::Folder(id) => Some(id),
                _ => None,
            };
            let parents = state
                .mailboxes
                .iter()
                .filter(|mailbox| mailbox.folder_id >= 0)
                .map(|mailbox| (mailbox.folder_id, mailbox.parent_folder_id))
                .collect::<HashMap<_, _>>();
            let mut selected_folder_is_deleted = false;
            let mut candidate = selected_folder_id.unwrap_or(-1);
            let mut visited = HashSet::new();
            while candidate >= 0 && visited.insert(candidate) {
                if candidate == folder_id {
                    selected_folder_is_deleted = true;
                    break;
                }
                candidate = parents.get(&candidate).copied().unwrap_or(-1);
            }
            (state.scope, selected_folder_is_deleted)
        };
        let scope = if selected_folder_is_deleted {
            Scope::UNIFIED_INBOX
        } else {
            current_scope
        };
        let updates = delete_folder_updates.clone();
        delete_folder_runtime.spawn(async move {
            let result = core.delete_folder(folder_id).await;
            let metadata = if result.is_ok() {
                core.load_mail_metadata(scope).await.ok()
            } else {
                None
            };
            let message = match result {
                Ok(()) => UiMessage::plain("Folder deleted."),
                Err(error) => UiMessage::detail("Could not delete folder: {}", error),
            };
            let _ = updates
                .send(FolderMutationUpdate {
                    message,
                    metadata,
                    reveal_parent_id: None,
                })
                .await;
        });
    });
    let mail_update_state = Rc::clone(&state);
    let mail_update_runtime = Rc::clone(&runtime);
    let mail_update_app = app.as_weak();
    let pending_core_updates_for_ui = Arc::clone(&pending_core_updates);
    let calendar_for_core_updates = Rc::clone(&calendar_state);
    let mail_list_app = app.as_weak();
    let mail_list_refresh_in_progress_for_result = Rc::clone(&mail_list_refresh_in_progress);
    let mail_pagination_generation_for_result = Rc::clone(&mail_pagination_generation);
    let mail_pagination_in_progress_for_result = Rc::clone(&mail_pagination_in_progress);
    app.on_drain_mail_list_updates(move || {
        while let Ok(update) = mail_list_rx.borrow_mut().try_recv() {
            let current_scope = mail_update_state.borrow().scope;
            let current_query = mail_update_state.borrow().query.clone();
            let Some(app) = mail_update_app.upgrade() else {
                return;
            };
            match update.kind {
                MailListUpdateKind::Refresh => {
                    mail_list_refresh_in_progress_for_result.set(false);
                    if update.scope == current_scope
                        && update.query == current_query
                        && mail_work::accepts_background(
                            &mail_update_state.borrow(),
                            update.view_generation,
                        )
                    {
                        match update.result {
                            Ok(page) => apply_background_mail_page(
                                &app,
                                &mail_update_state,
                                &mail_update_runtime,
                                page,
                                &[],
                            ),
                            Err(error) => app.set_render_status(UiMessage::detail(
                                "Background mail refresh failed: {}",
                                error,
                            )),
                        }
                    }
                }
                MailListUpdateKind::Pagination { cursor, generation } => {
                    if generation != mail_pagination_generation_for_result.get() {
                        continue;
                    }
                    mail_pagination_in_progress_for_result.set(false);
                    let still_current = mail_work::accepts_background(
                        &mail_update_state.borrow(),
                        update.view_generation,
                    ) && update.scope == current_scope
                        && update.query == current_query
                        && mail_update_state.borrow().next_cursor == Some(cursor);
                    if still_current {
                        match update.result {
                            Ok(page) => {
                                match append_mail_page(
                                    &app,
                                    &mail_update_state,
                                    &mail_update_runtime,
                                    cursor,
                                    page,
                                ) {
                                    Ok(()) => {}
                                    Err(error) => app.set_render_status(UiMessage::detail(
                                        "Mail pagination failed: {}",
                                        error,
                                    )),
                                }
                            }
                            Err(error) => app.set_render_status(UiMessage::detail(
                                "Mail pagination failed: {}",
                                error,
                            )),
                        }
                    }
                    app.set_mail_loading_more(false);
                    if !still_current {
                        // A live refresh advanced the cursor while this page
                        // was in flight. Re-check the current viewport so it
                        // can immediately request the replacement cursor.
                        app.set_mail_list_revision(app.get_mail_list_revision().wrapping_add(1));
                    }
                }
            }
        }
        if let Some(app) = mail_list_app.upgrade() {
            // If another core event arrived during the query, this immediately
            // starts the one coalesced follow-up refresh.
            app.invoke_drain_core_updates();
        }
    });

    let mail_metadata_state = Rc::clone(&state);
    let mail_metadata_app = app.as_weak();
    let mail_metadata_refresh_in_progress_for_result =
        Rc::clone(&mail_metadata_refresh_in_progress);
    app.on_drain_mail_metadata_updates(move || {
        while let Ok(update) = mail_metadata_rx.borrow_mut().try_recv() {
            mail_metadata_refresh_in_progress_for_result.set(false);
            let Some(app) = mail_metadata_app.upgrade() else {
                return;
            };
            match update.result {
                Ok(metadata) => {
                    if !snapshot_is_current(&mail_metadata_state, metadata.account_revision) {
                        continue;
                    }
                    let mut state = mail_metadata_state.borrow_mut();
                    state.mailboxes = metadata.mailboxes;
                    state.unified_mailboxes = metadata.unified_mailboxes;
                    state.inbox_count = metadata.inbox_count;
                    drop(state);
                    refresh_list_metadata(&app, &mail_metadata_state);
                }
                Err(error) => {
                    eprintln!("mailbox badge refresh failed: {error}");
                }
            }
            // Start one coalesced follow-up if another mutation arrived while
            // the grouped count query was running.
            app.invoke_drain_core_updates();
        }
    });

    let mail_update_state = Rc::clone(&state);
    let mail_update_runtime = Rc::clone(&runtime);
    let mail_update_app = app.as_weak();
    let mail_list_refresh_requested_for_core = Rc::clone(&mail_list_refresh_requested);
    let mail_list_refresh_in_progress_for_core = Rc::clone(&mail_list_refresh_in_progress);
    let mail_list_tx_for_core = mail_list_tx.clone();
    let mail_metadata_refresh_requested_for_core = Rc::clone(&mail_metadata_refresh_requested);
    let mail_metadata_refresh_in_progress_for_core = Rc::clone(&mail_metadata_refresh_in_progress);
    let pending_body_for_events = body_pending.clone();
    let metadata_last_started = Cell::new(None::<std::time::Instant>);
    let metadata_refresh_timer = slint::Timer::default();
    let contacts_loaded_for_core = Rc::clone(&contacts_loaded);
    let contacts_loading_for_core = Rc::clone(&contacts_loading);
    let contact_state_for_core_updates = Rc::clone(&contact_state);
    app.on_drain_core_updates(move || {
        let pending = {
            let mut pending = pending_core_updates_for_ui
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut *pending)
        };
        if pending.all_mail_changed || !pending.changed_threads.is_empty() {
            mail_list_refresh_requested_for_core.set(true);
            mail_metadata_refresh_requested_for_core.set(true);
        }
        // A task change moves conversations in and out of the task folders.
        if pending.tasks_changed {
            mail_metadata_refresh_requested_for_core.set(true);
            // The open task folder lists exactly what the change affects.
            if matches!(mail_update_state.borrow().scope, mail_scope::Scope::Tasks(_)) {
                mail_list_refresh_requested_for_core.set(true);
            }
        }
        let mail_active = mail_update_app
            .upgrade()
            .is_some_and(|app| app.get_active_view() == "mail");
        let metadata_interval = Duration::from_millis(500);
        let metadata_delay = metadata_last_started
            .get()
            .and_then(|started| metadata_interval.checked_sub(started.elapsed()));
        if mail_active
            && mail_metadata_refresh_requested_for_core.get()
            && !mail_metadata_refresh_in_progress_for_core.get()
            && let Some(delay) = metadata_delay
            && !metadata_refresh_timer.running()
        {
            let app = mail_update_app.clone();
            metadata_refresh_timer.start(slint::TimerMode::SingleShot, delay, move || {
                if let Some(app) = app.upgrade() {
                    app.invoke_drain_core_updates();
                }
            });
        }
        if mail_active
            && mail_metadata_refresh_requested_for_core.get()
            && metadata_delay.is_none()
            && !mail_metadata_refresh_in_progress_for_core.get()
            && !mail_work::actions_pending(&mail_update_state.borrow())
        {
            let (using_core, core, scope) = {
                let state = mail_update_state.borrow();
                (state.using_core, state.core.clone(), state.scope)
            };
            if using_core && let Some(core) = core {
                mail_metadata_refresh_requested_for_core.set(false);
                mail_metadata_refresh_in_progress_for_core.set(true);
                metadata_last_started.set(Some(std::time::Instant::now()));
                let updates = mail_metadata_tx.clone();
                mail_update_runtime.spawn(async move {
                    let result = core.load_mail_metadata(scope).await;
                    let _ = updates.send(MailMetadataUpdate { result }).await;
                });
            }
        }
        if mail_active
            && mail_list_refresh_requested_for_core.get()
            && !mail_list_refresh_in_progress_for_core.get()
            && !mail_work::actions_pending(&mail_update_state.borrow())
        {
            let (using_core, core, scope, query) = {
                let state = mail_update_state.borrow();
                (
                    state.using_core,
                    state.core.clone(),
                    state.scope,
                    state.query.clone(),
                )
            };
            if using_core && let Some(core) = core {
                mail_list_refresh_requested_for_core.set(false);
                mail_list_refresh_in_progress_for_core.set(true);
                let view_generation = mail_work::generation(&mail_update_state.borrow());
                let updates = mail_list_tx_for_core.clone();
                mail_update_runtime.spawn(async move {
                    let result = core
                        .load_page(scope, &query, None, PAGE_SIZE as i64, false)
                        .await;
                    let _ = updates
                        .send(MailListUpdate {
                            view_generation,
                            scope,
                            query,
                            kind: MailListUpdateKind::Refresh,
                            result,
                        })
                        .await;
                });
            }
        }
        if !pending.account_states.is_empty()
            && let Some(app) = mail_update_app.upgrade()
        {
            apply_account_states(&app, &mail_update_state, &pending.account_states);
            account_controller::schedule_pending_counts(
                &app,
                &mail_update_state,
                &mail_update_runtime,
            );
        }
        if let Some(error) = pending.action_error
            && let Some(app) = mail_update_app.upgrade()
        {
            let message = UiMessage::detail("Message action failed: {}", error);
            app.set_render_status(message.clone());
            app.set_sync_status(message);
        }
        if let Some(notice) = pending.notice.clone()
            && let Some(app) = mail_update_app.upgrade()
        {
            app.set_sync_status(UiMessage::detail("Microsoft 365: {}", notice));
        }
        if pending.offline_check {
            let core = mail_update_state.borrow().core.clone();
            if let Some(core) = core {
                let app_weak = mail_update_app.clone();
                mail_update_runtime.spawn(async move {
                    let failed = core.failed_changes().await.unwrap_or(0);
                    let failed_reason = core.failed_change_reason().await;
                    let status = core.offline_status().await.ok();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = app_weak.upgrade() {
                            app.set_failed_changes(i32::try_from(failed).unwrap_or(i32::MAX));
                            app.set_failed_changes_reason(failed_reason.into());
                            if let Some((offline, waiting)) = status {
                                app.set_offline_active(offline);
                                app.set_offline_waiting(
                                    i32::try_from(waiting).unwrap_or(i32::MAX),
                                );
                            }
                        }
                    });
                });
            }
        }
        if let Some(sent) = pending.task_mail_sent.as_ref()
            && let Some(app) = mail_update_app.upgrade()
        {
            let compose = app.global::<TaskComposeUi>();
            compose.set_sent_moved(match sent.after {
                rustmail_core::tasks::AfterSend::Waiting => 1,
                rustmail_core::tasks::AfterSend::Done => 2,
                rustmail_core::tasks::AfterSend::Keep => 0,
            });
            compose.set_sent_follow_up_days(sent.follow_up_days.map_or(0, |days| days as i32));
            compose.set_sent_event(sent.event_booked);
            compose.set_sent_title(sent.title.clone().into());
            app.set_sync_status(UiMessage::detail(
                "Sent and linked to the task: {}",
                sent.title.clone(),
            ));
        }
        if !pending.task_replies.is_empty()
            && let Some(app) = mail_update_app.upgrade()
        {
            announce_task_replies(&app, &pending.task_replies);
        }
        if !pending.new_mail.is_empty()
            && let Some(app) = mail_update_app.upgrade()
        {
            let core = mail_update_state.borrow().core.clone();
            announce_new_mail(&app, &pending.new_mail, core, mail_update_runtime.handle());
        }
        if pending.calendar_changed
            && let Some(app) = mail_update_app.upgrade()
            && app.get_active_view() == "calendar"
            && let Some(core) = mail_update_state.borrow().core.clone()
        {
            let today = Local::now().date_naive();
            let mut calendar = calendar_for_core_updates.borrow_mut();
            if refresh_calendar_events(
                &core,
                &mail_update_runtime,
                &mut calendar,
                &mail_update_state.borrow().connected_accounts,
            )
            .is_ok()
            {
                apply_calendar(&app, &calendar, today);
            }
        }
        if pending.tasks_changed
            && let Some(app) = mail_update_app.upgrade()
        {
            crate::tasks_controller::refresh_due_badge(
                &app,
                &mail_update_state,
                mail_update_runtime.handle(),
            );
        }
        if pending.tasks_changed
            && let Some(app) = mail_update_app.upgrade()
            && app.get_active_view() == "tasks"
        {
            // Reload the open list; commands from the view reload it themselves.
            app.global::<TasksUi>()
                .invoke_command("refresh".into(), "".into(), "".into());
        }
        if pending.tasks_changed
            && let Some(app) = mail_update_app.upgrade()
            && app.get_active_view() == "mail"
        {
            crate::tasks_controller::show_linked_task(
                &app,
                &mail_update_state,
                &mail_update_runtime,
            );            crate::tasks_controller::refresh_task_chips(
                &app,
                &mail_update_state,
                &mail_update_runtime,
            );
        }
        if pending.contacts_changed
            && let Some(app) = mail_update_app.upgrade()
        {
            contacts_loaded_for_core.set(false);
            if app.get_active_view() == "contacts"
                && !contacts_loading_for_core.get()
                && !contacts::has_unsaved_edits(&app, &contact_state_for_core_updates.borrow())
            {
                app.invoke_load_contacts();
            }
        }
        if !mail_active {
            return;
        }
        let selected_thread = {
            let state = mail_update_state.borrow();
            let selected = state.selected_id.and_then(|selected_id| {
                state
                    .messages
                    .iter()
                    .find(|message| message.id == selected_id)
            });
            selected.and_then(|message| message.thread_id)
        };

        let selected_thread_changed =
            selected_thread.is_some_and(|thread_id| pending.changed_threads.contains(&thread_id));
        let selected_body_changed = pending.all_mail_changed || selected_thread_changed;
        if !selected_body_changed {
            return;
        }

        if mail_update_app.upgrade().is_none() {
            return;
        }
        let id = {
            let mut state = mail_update_state.borrow_mut();
            let id = state.selected_id;
            if let Some(row) = state.messages.iter_mut().find(|row| Some(row.id) == id) {
                row.body_pending = true;
            }
            id
        };
        if let Some(id) = id
            && let Some(app) = mail_update_app.upgrade()
        {
            // A completion may arrive while the previous database read is
            // still returning its pending snapshot. Queue a fresh read rather
            // than losing that only body-ready notification to deduplication.
            pending_body_for_events.set(None);
            app.global::<EmailReader>().invoke_ensure_body(id);
        }
    });

    // Loading the selected message includes database reads, CID image
    // expansion, and body-fetch scheduling. Apply its result on the UI thread,
    // but keep all of that work on Tokio so list input remains responsive.
    let message_load_rx = Rc::new(RefCell::new(message_load_rx));
    let message_load_state = Rc::clone(&state);
    let message_load_runtime = Rc::clone(&runtime);
    let message_load_pending_for_ui = body_pending.clone();
    let message_load_app = app.as_weak();
    app.on_drain_message_load_updates(move || {
        while let Ok(update) = message_load_rx.borrow_mut().try_recv() {
            if !message_load_pending_for_ui
                .get()
                .is_some_and(|(id, _, generation)| {
                    id == update.id && generation == update.generation
                })
            {
                continue;
            }
            message_load_pending_for_ui.set(None);
            let Some(app) = message_load_app.upgrade() else {
                return;
            };
            match update.result {
                Ok(conversation) => {
                    let is_selected = {
                        let mut state = message_load_state.borrow_mut();
                        let is_selected =
                            state.selected_id == Some(update.id) && !state.preview_closed;
                        if is_selected {
                            let selected_message_id = state
                                .conversation_messages
                                .get(state.conversation_selected_index)
                                .map(|message| message.id);
                            state.conversation_owner_id = Some(update.id);
                            state.conversation_messages = conversation.messages;
                            state.conversation_selected_index = selected_message_id
                                .and_then(|id| {
                                    state
                                        .conversation_messages
                                        .iter()
                                        .position(|message| message.id == id)
                                })
                                .unwrap_or_else(|| {
                                    state.conversation_messages.len().saturating_sub(1)
                                });
                            let any_body_pending = state
                                .conversation_messages
                                .iter()
                                .any(|message| message.body_pending);
                            if let Some(current) = state
                                .messages
                                .iter_mut()
                                .find(|current| current.id == update.id)
                            {
                                current.body_pending = any_body_pending;
                            }
                        }
                        is_selected
                    };
                    // A user may select another row while this load is in flight.
                    // Keep only the selected thread and project its metadata before
                    // rendering the one expanded body.
                    if is_selected
                        && let Err(error) =
                            render_current(&app, &message_load_state, &message_load_runtime)
                    {
                        app.set_render_status(UiMessage::detail(
                            "Message refresh failed: {}",
                            error,
                        ));
                    }
                }
                Err(error) => {
                    if message_load_state.borrow().selected_id == Some(update.id) {
                        app.set_render_status(UiMessage::detail("Message load failed: {}", error));
                    }
                }
            }
        }
    });

    // Network/image work wakes Slint only when a bounded result is ready. The
    // native UI state remains !Send and is touched only by this callback.
    let favicon_rx = Rc::new(RefCell::new(favicon_rx));
    let favicon_state = Rc::clone(&state);
    let favicon_runtime = Rc::clone(&runtime);
    let favicon_app = app.as_weak();
    app.on_drain_favicon_updates(move || {
        let mut changed = false;
        loop {
            let update = match favicon_rx.borrow_mut().try_recv() {
                Ok(update) => update,
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            };
            let mut state = favicon_state.borrow_mut();
            if update.generation != state.favicon_generation
                || update.pixel_sides != state.favicon_pixel_sides
            {
                continue;
            }
            state.favicon_pending.remove(&update.domain);
            if !state.remote_images_enabled {
                continue;
            }
            let retry = match update.result {
                Ok(icons) => {
                    state.favicon_retry.remove(&update.domain);
                    let state = &mut *state;
                    insert_bounded_favicon_result(
                        &mut state.favicon_icons,
                        &mut state.favicon_missing,
                        update.domain,
                        icons,
                    );
                    None
                }
                Err(error) => {
                    tracing::warn!(%error, "sender icon fetch failed; retry scheduled");
                    let attempts = state
                        .favicon_retry
                        .get(&update.domain)
                        .map_or(1, |retry| retry.attempts.saturating_add(1));
                    let delay = favicon_retry_delay(attempts);
                    let retry_at = Instant::now() + delay;
                    if state.favicon_retry.len() >= MAX_FAVICON_CACHE_ENTRIES
                        && !state.favicon_retry.contains_key(&update.domain)
                        && let Some(victim) = state
                            .favicon_retry
                            .iter()
                            .min_by_key(|(_, retry)| retry.retry_at)
                            .map(|(domain, _)| domain.clone())
                    {
                        state.favicon_retry.remove(&victim);
                    }
                    state
                        .favicon_retry
                        .insert(update.domain.clone(), FaviconRetry { attempts, retry_at });
                    Some((update.domain, retry_at, delay))
                }
            };
            changed = true;
            drop(state);
            if let Some((domain, retry_at, delay)) = retry {
                let retry_app = favicon_app.clone();
                let retry_state = Rc::downgrade(&favicon_state);
                let retry_runtime = Rc::downgrade(&favicon_runtime);
                Timer::single_shot(delay, move || {
                    let (Some(app), Some(state), Some(runtime)) = (
                        retry_app.upgrade(),
                        retry_state.upgrade(),
                        retry_runtime.upgrade(),
                    ) else {
                        return;
                    };
                    let still_current = state
                        .borrow()
                        .favicon_retry
                        .get(&domain)
                        .is_some_and(|retry| retry.retry_at == retry_at);
                    if still_current {
                        if let Some(retry) = state.borrow_mut().favicon_retry.get_mut(&domain) {
                            retry.retry_at = Instant::now();
                        }
                        refresh_rows_only(&app, &state, &runtime);
                    }
                });
            }
        }

        if let Some(app) = favicon_app.upgrade() {
            let pixel_sides = (
                physical_pixel_side(SENDER_AVATAR_SMALL_SIDE, app.window().scale_factor()),
                physical_pixel_side(SENDER_AVATAR_REGULAR_SIDE, app.window().scale_factor()),
            );
            {
                let mut state = favicon_state.borrow_mut();
                if state.favicon_pixel_sides != (0, 0) && state.favicon_pixel_sides != pixel_sides {
                    state.favicon_pixel_sides = pixel_sides;
                    state.favicon_generation = state.favicon_generation.wrapping_add(1);
                    state.favicon_icons.clear();
                    state.favicon_pending.clear();
                    state.favicon_missing.clear();
                    changed = true;
                }
            }
            if changed {
                refresh_rows_only(&app, &favicon_state, &favicon_runtime);
            }
        }
    });

    // OAuth profile photos are first-party account identity, so they are kept
    // separate from the opt-in sender/body remote-image switch. Like sender
    // marks, both sizes are rasterized for the current monitor before Slint's
    // software renderer sees them.
    let profile_avatar_rx = Rc::new(RefCell::new(profile_avatar_rx));
    let profile_avatar_state = Rc::clone(&state);
    let profile_avatar_runtime = Rc::clone(&runtime);
    let profile_avatar_app = app.as_weak();
    app.on_drain_profile_avatar_updates(move || {
        let mut changed = false;
        loop {
            let update = match profile_avatar_rx.borrow_mut().try_recv() {
                Ok(update) => update,
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            };
            let mut state = profile_avatar_state.borrow_mut();
            let still_current = state.profile_avatar_pixel_sides == update.pixel_sides
                && state.connected_accounts.iter().any(|account| {
                    account.id == update.account_id
                        && account.avatar_url.as_deref() == Some(update.source_url.as_str())
                });
            if !still_current {
                continue;
            }
            state.profile_avatar_pending.remove(&update.account_id);
            if let Some(images) = update.images {
                state.profile_avatar_missing.remove(&update.account_id);
                state
                    .profile_avatar_images
                    .insert(update.account_id, images);
            } else {
                state.profile_avatar_missing.insert(update.account_id);
            }
            changed = true;
        }

        let Some(app) = profile_avatar_app.upgrade() else {
            return;
        };
        let pixel_sides = (
            physical_pixel_side(ACCOUNT_AVATAR_SMALL_SIDE, app.window().scale_factor()),
            physical_pixel_side(ACCOUNT_AVATAR_REGULAR_SIDE, app.window().scale_factor()),
        );
        {
            let mut state = profile_avatar_state.borrow_mut();
            if state.profile_avatar_pixel_sides != (0, 0)
                && state.profile_avatar_pixel_sides != pixel_sides
            {
                state.profile_avatar_pixel_sides = pixel_sides;
                state.profile_avatar_images.clear();
                state.profile_avatar_pending.clear();
                state.profile_avatar_missing.clear();
                changed = true;
            }
        }
        if changed {
            refresh_connected_accounts(&app, &profile_avatar_state);
            refresh_list_metadata(&app, &profile_avatar_state);
        }
        schedule_profile_avatar_fetches(&app, &profile_avatar_state, &profile_avatar_runtime);
    });

    let (startup_raw_tx, startup_rx) = bounded_ui_channel::<StartupUpdate>();
    let startup_tx = UiSender::new(
        startup_raw_tx,
        UiWake::new(app.as_weak(), |app| app.invoke_drain_startup_updates()),
    );
    let product_generation = Rc::new(Cell::new(0_u64));
    let startup_product_generation = product_generation.clone();
    let startup_rx = Rc::new(RefCell::new(startup_rx));
    let startup_state = Rc::clone(&state);
    let startup_calendar = Rc::clone(&calendar_state);
    let startup_runtime = Rc::clone(&runtime);
    let startup_pending_core_updates = Arc::clone(&pending_core_updates);
    let startup_core_wake = core_updates_wake.clone();
    let startup_app = app.as_weak();
    let startup_paths_for_ui = platform.paths.clone();
    let startup_tray = tray.as_ref().map(|tray| tray.as_weak());
    let startup_metrics_for_ui = startup_metrics.clone();
    let startup_benchmark_disable_background = benchmark_disable_background;
    app.on_drain_startup_updates(move || {
        while let Ok(update) = startup_rx.borrow_mut().try_recv() {
            let Some(app) = startup_app.upgrade() else {
                return;
            };
            match update {
                StartupUpdate::Warm { snapshot, applied } => {
                    let snapshot = *snapshot;
                    let saved_at_ms = snapshot.saved_at_ms;
                    apply_warm_start_snapshot(&app, &startup_state, &startup_runtime, snapshot);
                    startup_metrics_for_ui.emit_once(
                        "warm_cache_applied",
                        serde_json::json!({
                            "saved_at_ms": saved_at_ms,
                            "accounts": app.get_connected_accounts().row_count(),
                            "rows": startup_state.borrow().messages.len(),
                        }),
                    );
                    startup_metrics_for_ui
                        .schedule_rendered_frame(app.as_weak(), "warm_cache_frame");
                    Timer::single_shot(Duration::from_millis(16), move || {
                        let _ = applied.send(());
                    });
                }
                StartupUpdate::Ready(result) => {
                    let snapshot = match result {
                        Ok(snapshot) => *snapshot,
                        Err(error) => {
                            let diagnostic_id = startup_diagnostic_id(&error);
                            tracing::error!(%diagnostic_id, error = %error, "mail core startup failed");
                            app.set_startup_diagnostic_id(diagnostic_id.clone().into());
                            app.set_startup_error(UiMessage::plain(
                                "Your local mailbox could not be opened. No account operation was started. Retry, or copy the diagnostics for support.",
                            ));
                            app.set_diagnostics_text(
                                startup_diagnostics(
                                    &startup_paths_for_ui,
                                    &diagnostic_id,
                                    &error,
                                )
                                .into(),
                            );
                            app.set_sync_status(UiMessage::plain(
                                "Local storage startup failed.",
                            ));
                            app.set_startup_failed(true);
                            app.set_startup_ready(false);
                            continue;
                        }
                    };

                    let StartupSnapshot {
                        core,
                        scope,
                        page,
                        remote_images_enabled,
                        accounts,
                        account_configs,
                        settings,
                    } = snapshot;

                    // A database restore staged before the last quit was
                    // applied (or refused) while the core started.
                    if let Some(outcome) = core.take_restore_outcome() {
                        let message = match outcome {
                            rustmail_core::RestoreOutcome::Applied {
                                created_at,
                                backup_dir,
                            } => UiMessage::arguments(
                                "Database restored from the snapshot of {}. The previous data is in {}.",
                                data_controller::snapshot_time(&created_at),
                                backup_dir.display(),
                            ),
                            rustmail_core::RestoreOutcome::Rejected { reason } => {
                                UiMessage::detail(
                                    "The staged database restore was not applied: {}",
                                    reason,
                                )
                            }
                        };
                        app.set_sync_status(message.clone());
                        app.set_toast(message);
                    }

                    let allow_remote_images = remote_images_enabled
                        && cfg!(feature = "remote-content")
                        && !startup_benchmark_disable_background;
                    {
                        let mut state = startup_state.borrow_mut();
                        state.core = Some(core.clone());
                        mcp_controller::start_at_launch(core.file_core());
                        // The startup scope was already validated for these
                        // accounts, which also become the source of truth.
                        let _ = state.set_connected_accounts(accounts);
                        state.account_configs = account_configs;
                        state.set_scope(scope);
                        state.remote_images_enabled = allow_remote_images;
                        state.mark_read_on_open = settings
                            .as_ref()
                            .is_none_or(|settings| settings.mark_read_on_open);
                        read_delay::set(
                            settings
                                .as_ref()
                                .map_or(0, |settings| settings.mark_read_delay_seconds),
                        );
                        if let Some(settings) = settings.as_ref() {
                            state.account_presentation =
                                AccountPresentationSettings::from_settings(settings);
                        }
                        state.favicon_loader = if allow_remote_images {
                            match FaviconLoader::new(&startup_paths_for_ui.cache_dir) {
                                Ok(loader) => Some(loader),
                                Err(error) => {
                                    eprintln!("sender icons unavailable: {error}");
                                    None
                                }
                            }
                        } else {
                            None
                        };
                        if let Some(page) = page.filter(|page| page.account_count > 0) {
                            state.using_core = true;
                            if state.scope == Scope::UNIFIED_INBOX {
                                state.inbox_count = page.messages.len();
                            }
                            state.messages = page.messages;
                            state.labels = page.labels;
                            state.mailboxes = page.mailboxes;
                            state.unified_mailboxes = page.unified_mailboxes;
                            state.next_cursor = page.next_cursor;
                            // Preparing the first HTML body can be much more
                            // expensive than projecting the mailbox rows. Let
                            // the shell and list paint first; body hydration is
                            // demand-driven when the user selects a message.
                            state.preview_closed = true;
                        } else {
                            state.using_core = true;
                            state.messages.clear();
                            state.labels.clear();
                            state.mailboxes.clear();
                            state.unified_mailboxes.clear();
                            state.inbox_count = 0;
                            state.next_cursor = None;
                            state.selected_id = None;
                            state.rendered_id = None;
                        }

                        let configure_result = state
                            .email_renderer
                            .borrow_mut()
                            .configure_resources(
                                startup_runtime.handle().clone(),
                                allow_remote_images,
                            );
                        if let Err(error) = configure_result {
                            eprintln!("email images unavailable: {error}");
                            state.remote_images_enabled = false;
                            state.favicon_loader = None;
                        }
                    }

                    if let Some(settings) = settings.as_ref() {
                        apply_settings(&app, settings);
                        #[cfg(feature = "flatpak")]
                        app.set_close_to_tray(false);
                        if let Some(tray) =
                            startup_tray.as_ref().and_then(|tray| tray.upgrade())
                        {
                            tray.set_enabled(app.get_close_to_tray());
                        }
                    }
                    app.set_remote_images_enabled(
                        startup_state.borrow().remote_images_enabled,
                    );

                    refresh_connected_accounts(&app, &startup_state);
                    refresh_rows_only(&app, &startup_state, &startup_runtime);
                    refresh_list_metadata(&app, &startup_state);
                    saved_searches::refresh(&app, &core, &startup_runtime);
                    app.set_startup_hydrated(true);
                    app.set_startup_ready(true);
                    app.invoke_product_changed(app.get_active_view());
                    app.global::<TabsUi>().invoke_restore_active();
                    app.set_startup_failed(false);
                    schedule_profile_avatar_fetches(
                        &app,
                        &startup_state,
                        &startup_runtime,
                    );
                    spawn_core_event_listener(
                        &startup_runtime,
                        core.clone(),
                        Arc::clone(&startup_pending_core_updates),
                        startup_core_wake.clone(),
                    );
                    if !startup_benchmark_disable_background {
                        core.notify_ui_ready();
                    }
                    app.set_sync_status(UiMessage::plain("Local data ready."));
                    startup_metrics_for_ui.emit_once(
                        "core_ready",
                        serde_json::json!({
                            "rows": startup_state.borrow().messages.len(),
                            "accounts": startup_state.borrow().connected_accounts.len(),
                        }),
                    );
                    startup_metrics_for_ui
                        .schedule_rendered_frame(app.as_weak(), "core_ready_frame");
                    startup_metrics_for_ui.schedule_benchmark_exit(app.as_weak());
                }
                StartupUpdate::MailMetadata(result) => match result {
                    Ok(metadata) => {
                        {
                            let mut state = startup_state.borrow_mut();
                            state.mailboxes = metadata.mailboxes;
                            state.unified_mailboxes = metadata.unified_mailboxes;
                            state.inbox_count = metadata.inbox_count;
                        }
                        refresh_list_metadata(&app, &startup_state);
                    }
                    Err(error) => {
                        eprintln!("mailbox totals unavailable: {error}");
                        refresh_list_metadata(&app, &startup_state);
                    }
                },
                StartupUpdate::Calendar { generation, month, snapshot: StartupCalendarSnapshot {
                    calendar_connections,
                    carddav_connections,
                    calendar_events,
                    calendar_accounts,
                    calendar_sources,
                }} => {
                    if generation != startup_product_generation.get()
                        || app.get_active_view() != "calendar"
                        || month != startup_calendar.borrow().visible_month
                    {
                        continue;
                    }
                    {
                        let mut state = startup_state.borrow_mut();
                        state.calendar_connections = calendar_connections;
                        state.carddav_connections = carddav_connections;
                    }
                    {
                        let mut calendar = startup_calendar.borrow_mut();
                        calendar.events = calendar_events;
                        calendar.accounts = calendar_accounts;
                        calendar.sources = calendar_sources;
                        apply_calendar(&app, &calendar, Local::now().date_naive());
                    }
                    refresh_connected_accounts(&app, &startup_state);
                }
                StartupUpdate::Connections { calendar, contacts } => {
                    let mut state = startup_state.borrow_mut();
                    state.calendar_connections = calendar;
                    state.carddav_connections = contacts;
                    drop(state);
                    refresh_connected_accounts(&app, &startup_state);
                }
            }
        }
        if let Some(app) = startup_app.upgrade() {
            window_controller::trim_while_hidden(&app);
        }
    });

    let product_app = app.as_weak();
    let product_state = state.clone();
    let product_calendar = calendar_state.clone();
    let product_runtime = runtime.clone();
    let product_updates = startup_tx.clone();
    let product_contacts = contact_state.clone();
    let product_contacts_loaded = contacts_loaded.clone();
    let product_contacts_loading = contacts_loading.clone();
    let product_contact_generation = contact_load_generation.clone();
    let product_body_generation = body_generation.clone();
    let product_body_pending = body_pending.clone();
    let product_body_requests = body_requests.clone();
    // Coming back to the window refreshes what the open view shows, and
    // losing focus stops the short polls (Microsoft 365 mail and calendars).
    {
        let focus_app = app.as_weak();
        let focus_state = state.clone();
        let focus_runtime = runtime.clone();
        app.global::<WindowChrome>().on_focus_changed(move |focused| {
            let Some(app) = focus_app.upgrade() else {
                return;
            };
            let Some(core) = focus_state.borrow().core.clone() else {
                return;
            };
            let view = app.get_active_view().to_string();
            let core = core.file_core();
            focus_runtime.spawn(async move {
                core.set_calendar_watching(focused && view == "calendar")
                    .await;
                core.set_mail_watching(focused && view == "mail").await;
            });
        });
    }
    let previous_product = Rc::new(RefCell::new(String::from("mail")));
    app.on_product_changed(move |view| {
        let Some(app) = product_app.upgrade() else {
            return;
        };
        let generation = product_generation.get().wrapping_add(1);
        product_generation.set(generation);
        let previous = previous_product.replace(view.to_string());
        if previous != view.as_str() {
            if previous == "mail" {
                product_body_generation.set(product_body_generation.get().wrapping_add(1));
                product_body_pending.set(None);
                product_body_requests.send_replace(None);
                let mut state = product_state.borrow_mut();
                state.email_renderer.borrow_mut().clear();
                release_unselected_bodies(&mut state.messages, None);
                clear_reader_projection(&app);
                app.set_selected_source("".into());
                app.set_selected_plain_text("".into());
            }
            if previous == "calendar" {
                let mut calendar = product_calendar.borrow_mut();
                calendar.events = Vec::new();
                calendar.sources = Vec::new();
                calendar.accounts = Vec::new();
                app.set_calendar_events(Default::default());
                app.set_calendar_month_days(Default::default());
                app.set_calendar_week_days(Default::default());
                calendar
                    .source_rows
                    .reconcile_by(Vec::new(), |row| row.id, |_, _| true);
            }
            if previous == "contacts" {
                // Invalidate pending pages even when keeping a dirty editor.
                product_contact_generation.set(product_contact_generation.get().wrapping_add(1));
                product_contacts_loading.set(false);
                app.set_contact_loading_more(false);
                if contacts::release_directory(&app, &mut product_contacts.borrow_mut()) {
                    product_contacts_loaded.set(false);
                }
            }
            if previous == "files" {
                app.global::<FilesUi>()
                    .invoke_command("release-view".into(), "".into(), "".into());
            }
        }
        let Some(core) = product_state.borrow().core.clone() else {
            return;
        };
        let store_core = core.file_core();
        let active = view.to_string();
        let watch_core = store_core.clone();
        let focused = app.global::<WindowChrome>().get_active();
        let watching_calendar = active == "calendar" && focused;
        let watching_mail = active == "mail" && focused;
        product_runtime.spawn(async move {
            watch_core.set_calendar_watching(watching_calendar).await;
            watch_core.set_mail_watching(watching_mail).await;
        });
        product_runtime.spawn(async move {
            if active != "calendar" {
                let _ = store_core.calendar_db.release_idle_connections().await;
            }
            if active != "files" {
                let _ = store_core.files_db.release_idle_connections().await;
            }
            if active != "mail" {
                let _ = store_core.db.release_idle_connections().await;
            }
        });
        if app.get_settings_open() {
            let updates = product_updates.clone();
            product_runtime.spawn(async move {
                let (calendar, contacts) = tokio::join!(
                    core.load_calendar_connections(),
                    core.load_carddav_connections()
                );
                let _ = updates
                    .send(StartupUpdate::Connections {
                        calendar: calendar.unwrap_or_default(),
                        contacts: contacts.unwrap_or_default(),
                    })
                    .await;
            });
        } else if view == "calendar" {
            let month = product_calendar.borrow().visible_month;
            let accounts = product_state.borrow().connected_accounts.clone();
            let updates = product_updates.clone();
            product_runtime.spawn(async move {
                let snapshot = load_startup_calendar_snapshot(&core, &accounts, month).await;
                let _ = updates
                    .send(StartupUpdate::Calendar {
                        generation,
                        month,
                        snapshot,
                    })
                    .await;
            });
        } else if view == "contacts" {
            if !contacts::has_unsaved_edits(&app, &product_contacts.borrow()) {
                app.invoke_load_contacts();
            }
        } else if view == "tasks" {
            app.global::<TasksUi>()
                .invoke_command("load".into(), "".into(), "".into());
            // Read the CalDAV task lists now (a no-op without a task sync).
            if let Some(core) = product_state.borrow().core.as_ref().map(|c| c.file_core()) {
                product_runtime.spawn(async move {
                    core.task_sync_now().await;
                    // Microsoft To Do and Google Tasks lists (no-op when off).
                    core.task_remote_now().await;
                });
            }
        } else if view == "files" {
            app.global::<FilesUi>()
                .invoke_command("load".into(), "".into(), "".into());
        } else if view == "mail" {
            app.invoke_drain_core_updates();
            let _ = render_current(&app, &product_state, &product_runtime);
        }
    });

    app.set_sync_status(UiMessage::plain("Loading local data…"));
    let retry_runtime = Rc::clone(&runtime);
    let retry_paths = platform.paths.clone();
    let retry_credentials = platform.credentials.clone();
    let retry_oauth_redirects = platform.oauth_redirects.clone();
    let retry_tx = startup_tx.clone();
    let retry_app = app.as_weak();
    let retry_metrics = startup_metrics.clone();
    app.on_retry_startup(move || {
        if let Some(app) = retry_app.upgrade() {
            app.set_startup_ready(false);
            app.set_startup_failed(false);
            app.set_sync_status(UiMessage::plain("Loading local data…"));
        }
        spawn_startup_load(
            &retry_runtime,
            retry_paths.clone(),
            retry_credentials.clone(),
            retry_oauth_redirects.clone(),
            retry_tx.clone(),
            retry_metrics.clone(),
        );
    });
    spawn_startup_load(
        &runtime,
        platform.paths.clone(),
        platform.credentials.clone(),
        platform.oauth_redirects.clone(),
        startup_tx,
        startup_metrics.clone(),
    );

    render_current(&app, &state, &runtime)?;

    // Long-running account and OAuth work always stays on Tokio. This bridge
    // applies only small, already-materialized results on the Slint thread.
    let (ui_task_raw_tx, ui_task_rx) = bounded_ui_channel::<UiTaskUpdate>();
    let ui_task_tx = UiSender::new(
        ui_task_raw_tx,
        UiWake::new(app.as_weak(), |app| app.invoke_drain_ui_task_updates()),
    );
    let ui_task_rx = Rc::new(RefCell::new(ui_task_rx));
    let ui_task_state = Rc::clone(&state);
    let ui_task_runtime = Rc::clone(&runtime);
    let ui_task_app = app.as_weak();
    let ui_task_tray = tray.as_ref().map(|tray| tray.as_weak());
    let removal_contacts = contact_state.clone();
    let removal_contact_generation = contact_load_generation.clone();
    let removal_contacts_loaded = contacts_loaded.clone();
    let removal_contacts_loading = contacts_loading.clone();
    let removal_calendar = calendar_state.clone();
    let removal_calendar_editing = calendar_editing_event_id.clone();
    let removal_body_pending = body_pending.clone();
    let removal_pagination_generation = mail_pagination_generation.clone();
    let removal_pagination_loading = mail_pagination_in_progress.clone();
    let removal_metadata_requested = mail_metadata_refresh_requested.clone();
    app.on_drain_ui_task_updates(move || {
        loop {
            let mut update = match ui_task_rx.borrow_mut().try_recv() {
                Ok(update) => update,
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            };
            let Some(app) = ui_task_app.upgrade() else {
                return;
            };
            if update.finishes_account_setup {
                app.set_account_setup_in_progress(false);
            }
            if update.finishes_oauth {
                app.set_oauth_in_progress(false);
                app.set_oauth_authorization_url("".into());
                app.set_oauth_browser_error(false);
            }
            if let Some(enabled) = update.close_to_tray {
                app.set_close_to_tray(enabled);
                if let Some(tray) = ui_task_tray.as_ref().and_then(|tray| tray.upgrade()) {
                    tray.set_enabled(enabled);
                }
            }
            let removed_account_id = update
                .account_removal
                .as_ref()
                .filter(|removal| removal.removed)
                .map(|removal| removal.account_id);
            if let Some(account_id) = removed_account_id {
                reconcile_removed_account(&mut ui_task_state.borrow_mut(), account_id);
                removal_body_pending.set(None);
                removal_pagination_generation
                    .set(removal_pagination_generation.get().wrapping_add(1));
                removal_pagination_loading.set(false);
                app.set_mail_loading_more(false);
                app.set_mail_page_loading(false);
                removal_contact_generation.set(removal_contact_generation.get().wrapping_add(1));
                removal_contacts_loaded.set(false);
                removal_contacts_loading.set(false);
                {
                    let mut contacts = removal_contacts.borrow_mut();
                    if contacts.scope == format!("Account:{account_id}") {
                        contacts.scope = "All contacts".into();
                    }
                    contacts.begin_core_query();
                    contacts.account_counts.remove(&account_id);
                    contacts.total_count = 0;
                    contacts.favorite_count = 0;
                }
                {
                    let mut calendar = removal_calendar.borrow_mut();
                    if removal_calendar_editing.get().is_some_and(|id| {
                        calendar.events.iter().any(|event| {
                            i64::from(event.id) == id && event.account_id == account_id
                        })
                    }) {
                        removal_calendar_editing.set(None);
                        app.set_calendar_editor_open(false);
                    }
                    calendar
                        .events
                        .retain(|event| event.account_id != account_id);
                    calendar
                        .sources
                        .retain(|source| source.account_id != account_id);
                    calendar
                        .accounts
                        .retain(|account| account.id != account_id);
                }
            }
            if let Some(snapshot) = update.accounts.filter(|snapshot| {
                ui_task_state
                    .borrow()
                    .core
                    .as_ref()
                    .is_some_and(|core| core.account_revision() == snapshot.revision)
            }) {
                ui_task_state.borrow_mut().using_core = true;
                update_connected_accounts(
                    &app,
                    &ui_task_state,
                    &ui_task_runtime,
                    snapshot.accounts,
                    snapshot.configs,
                );
            }
            let mut refresh_account_rows = false;
            if let Some(mut connections) = update.calendar_connections {
                let mut state = ui_task_state.borrow_mut();
                connections.retain(|connection| {
                    state
                        .connected_accounts
                        .iter()
                        .any(|account| account.id == connection.account_id)
                });
                state.calendar_connections = connections;
                refresh_account_rows = true;
            }
            if let Some(connections) = update.carddav_connections {
                ui_task_state.borrow_mut().carddav_connections = connections;
                refresh_account_rows = true;
            }
            if let Some((account_id, error)) = update.calendar_error {
                let mut state = ui_task_state.borrow_mut();
                match error.filter(|error| {
                    !error.trim().is_empty()
                        && state
                            .connected_accounts
                            .iter()
                            .any(|account| account.id == account_id)
                }) {
                    Some(error) => {
                        state.calendar_errors.insert(account_id, error);
                    }
                    None => {
                        state.calendar_errors.remove(&account_id);
                    }
                }
                refresh_account_rows = true;
            }
            if refresh_account_rows {
                refresh_connected_accounts(&app, &ui_task_state);
            }
            if update.clear_account_form {
                app.set_account_form_open(false);
                app.set_imap_security("auto".into());
                app.set_smtp_security("auto".into());
                app.set_trusted_certificate_pem("".into());
                app.set_advanced(AdvancedOptions::default());
                app.set_account_email("".into());
                app.set_account_username("".into());
                app.set_account_password("".into());
                app.set_account_protocol("imap".into());
                app.set_jmap_url("".into());
                app.set_imap_host("".into());
                app.set_smtp_host("".into());
            }
            if let Some(removal) = update.account_removal.as_mut().filter(|removal| removal.removed) {
                let current_page = {
                    let mut state = ui_task_state.borrow_mut();
                    if let Some(metadata) = removal
                        .metadata
                        .take()
                        .filter(|_| !state.connected_accounts.is_empty())
                    {
                        state.mailboxes = metadata.mailboxes;
                        state.unified_mailboxes = metadata.unified_mailboxes;
                        state.inbox_count = metadata.inbox_count;
                    }
                    let current = removal.scope == state.scope && removal.query == state.query;
                    let has_page = removal.page.is_some();
                    if current && let Some(mut page) = removal.page.take() {
                        let selected_id = state.selected_id;
                        mail_view_model::carry_selected_detail(
                            &mut state.messages,
                            &mut page.messages,
                            selected_id,
                        );
                        state.messages = page.messages;
                        state.labels = page.labels;
                        state.next_cursor = page.next_cursor;
                    }
                    current && has_page
                };
                refresh_connected_accounts(&app, &ui_task_state);
                apply_contact_directory(&app, &removal_contacts);
                if app.get_active_view() == "contacts" {
                    app.invoke_load_contacts();
                }
                app.set_contact_loading_more(false);
                clear_contact_form(&app);
                apply_calendar(&app, &removal_calendar.borrow(), Local::now().date_naive());
                let _ = render_current(&app, &ui_task_state, &ui_task_runtime);
                if !current_page && !ui_task_state.borrow().connected_accounts.is_empty() {
                    let _ = refresh_from_source(&app, &ui_task_state, &ui_task_runtime, false, &[]);
                }
                removal_metadata_requested.set(true);
                app.invoke_drain_core_updates();
            }
            if let Some(removal) = update.account_removal.as_ref() {
                let mut calendar = removal_calendar.borrow_mut();
                if calendar.visible_month == removal.calendar_month
                    && let Some(events) = removal.calendar_events.as_ref()
                {
                    calendar.events = events.clone();
                }
                if let Some(sources) = removal.calendar_sources.as_ref() {
                    calendar.sources = sources.clone();
                }
                calendar.accounts =
                    calendar::calendar_accounts(&ui_task_state.borrow().connected_accounts);
                if removal_calendar_editing.get().is_some_and(|id| {
                    !calendar
                        .events
                        .iter()
                        .any(|event| i64::from(event.id) == id)
                }) {
                    removal_calendar_editing.set(None);
                    app.set_calendar_editor_open(false);
                }
                apply_calendar(&app, &calendar, Local::now().date_naive());
            }
            app.set_sync_status(update.message);
        }
    });

    register_window_preference_callbacks(&app, tray.as_ref(), &state, &runtime, &ui_task_tx);
    tabs::register(
        &app,
        tabs::TabContext {
            app: app.as_weak(),
            state: Rc::clone(&state),
            runtime: Rc::clone(&runtime),
            calendar: Rc::clone(&calendar_state),
            mail_pagination_generation: Rc::clone(&mail_pagination_generation),
            mail_pagination_in_progress: Rc::clone(&mail_pagination_in_progress),
            path: tabs_path,
        },
    );

    app.on_make_account_transfer(DataTransfer::from);
    app.on_read_account_transfer(|data| data.plain_text().unwrap_or_default());

    let app_weak = app.as_weak();
    let state_for_account_order = Rc::clone(&state);
    let runtime_for_account_order = Rc::clone(&runtime);
    let ui_task_tx_for_account_order = ui_task_tx.clone();
    app.on_reorder_account(move |source, target, after| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Ok(source_id) = source.as_str().parse::<i64>() else {
            app.set_sync_status(UiMessage::plain("Could not identify the dragged account."));
            return;
        };
        let target_id = i64::from(target);
        if source_id == target_id {
            return;
        }
        let Some(core) = state_for_account_order.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain(
                "Account ordering requires local mail data.",
            ));
            return;
        };
        if !reorder_connected_account_rows(&app, source_id, target_id, after) {
            app.set_sync_status(UiMessage::plain("Could not find the account to reorder."));
            return;
        }

        app.set_sync_status(UiMessage::plain("Saving account order…"));
        let updates = ui_task_tx_for_account_order.clone();
        runtime_for_account_order.spawn(async move {
            let result = core.reorder_account(source_id, target_id, after).await;
            // Always reload the authoritative order. On failure this also
            // rolls back the optimistic drag shown by the Slint model.
            let accounts = core.load_account_snapshot().await.ok();
            let message = match result {
                Ok(()) => UiMessage::plain("Account order saved."),
                Err(error) => UiMessage::detail("Could not save account order: {}", error),
            };
            let _ = updates
                .send(UiTaskUpdate {
                    message,
                    accounts,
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
    });

    let app_weak = app.as_weak();
    let state_for_account_delete = Rc::clone(&state);
    let runtime_for_account_delete = Rc::clone(&runtime);
    let ui_task_tx_for_account_delete = ui_task_tx.clone();
    let calendar_for_account_delete = calendar_state.clone();
    app.on_delete_account(move |account_id| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if app.get_account_setup_in_progress()
            || app.get_oauth_in_progress()
            || app.get_oauth_settings_saving()
        {
            return;
        }
        let account_id = i64::from(account_id);
        let (core, scope, query, limit) = {
            let state = state_for_account_delete.borrow();
            let Some(core) = state.core.clone() else {
                return;
            };
            if !state
                .connected_accounts
                .iter()
                .any(|account| account.id == account_id)
            {
                return;
            }
            let scope = if account_owns_scope(&state, account_id) {
                Scope::UNIFIED_INBOX
            } else {
                state.scope
            };
            // Keep a surviving selection reachable after browsing past the
            // first page, including when deleting from a unified scope.
            let limit = state.messages.len().max(PAGE_SIZE) as i64;
            (core, scope, state.query.clone(), limit)
        };
        let calendar_month = calendar_for_account_delete.borrow().visible_month;
        app.set_account_setup_in_progress(true);
        app.set_sync_status(UiMessage::plain("Removing account…"));
        let updates = ui_task_tx_for_account_delete.clone();
        runtime_for_account_delete.spawn(async move {
            let result = core.remove_account(account_id).await;
            let accounts = core.load_account_snapshot().await.ok();
            // Core deletion is journaled across stores. A late cleanup error
            // can occur after the account row was deleted; reflect that fact.
            let removed = account_was_removed(account_id, &result, accounts.as_ref());
            // Match the selection `reconcile_removed_account` will leave.
            let scope = accounts
                .as_ref()
                .map_or(scope, |snapshot| scope.visible_for(&snapshot.accounts));
            let (metadata, page) = if removed {
                let (metadata, page) = tokio::join!(
                    core.load_mail_metadata(scope),
                    core.load_page(scope, &query, None, limit, false)
                );
                (metadata.ok(), page.ok())
            } else {
                (None, None)
            };
            let calendar_sources = core
                .load_calendars(None)
                .await
                .ok()
                .map(calendar::calendar_sources);
            let calendar_events =
                if let Ok((start, end)) = calendar::calendar_range_millis(calendar_month) {
                    core.load_events(start, end).await.ok().map(|events| {
                        events
                            .into_iter()
                            .map(calendar::core_calendar_event)
                            .collect()
                    })
                } else {
                    None
                };
            let message = match result {
                Ok(()) if metadata.is_none() || page.is_none() => {
                    UiMessage::plain("Account removed. Mail refresh will retry.")
                }
                Ok(()) => UiMessage::plain("Account removed from this device."),
                Err(error) if removed => {
                    UiMessage::detail("Account removed; local cleanup needs a retry: {}", error)
                }
                Err(error) => UiMessage::detail("Could not remove account: {}", error),
            };
            let _ = updates
                .send(UiTaskUpdate {
                    message,
                    accounts,
                    account_removal: Some(AccountRemovalUpdate {
                        account_id,
                        removed,
                        scope,
                        query,
                        metadata,
                        page,
                        calendar_month,
                        calendar_events,
                        calendar_sources,
                    }),
                    calendar_connections: core.load_calendar_connections().await.ok(),
                    carddav_connections: core.load_carddav_connections().await.ok(),
                    calendar_error: None,
                    clear_account_form: false,
                    finishes_account_setup: true,
                    finishes_oauth: false,
                    close_to_tray: None,
                })
                .await;
        });
    });

    let app_weak = app.as_weak();
    let state_for_mail_history = Rc::clone(&state);
    let runtime_for_mail_history = Rc::clone(&runtime);
    let ui_task_tx_for_mail_history = ui_task_tx.clone();
    app.on_save_account_mail_history(move |account_id, value| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(core) = state_for_mail_history.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain("Mail history requires local mail data."));
            return;
        };
        let account_id = i64::from(account_id);
        let value = value.to_string();
        app.set_sync_status(UiMessage::plain("Updating mail history…"));
        let updates = ui_task_tx_for_mail_history.clone();
        runtime_for_mail_history.spawn(async move {
            let message = match core.set_account_mail_history(account_id, &value).await {
                Ok(_) => {
                    UiMessage::plain("Mail history updated. Background sync is adjusting now.")
                }
                Err(error) => UiMessage::detail("Could not update mail history: {}", error),
            };
            // Reload on both success and failure so the selector always shows
            // the authoritative persisted value.
            let accounts = core.load_account_snapshot().await.ok();
            let _ = updates
                .send(UiTaskUpdate {
                    message,
                    accounts,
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
    });

    let app_weak = app.as_weak();
    let state_for_sent_copy_policy = Rc::clone(&state);
    let runtime_for_sent_copy_policy = Rc::clone(&runtime);
    let ui_task_tx_for_sent_copy_policy = ui_task_tx.clone();
    app.on_save_account_sent_copy_policy(move |account_id, value| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(core) = state_for_sent_copy_policy.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain("Sent copy settings require local mail data."));
            return;
        };
        let account_id = i64::from(account_id);
        let value = value.to_string();
        app.set_sync_status(UiMessage::plain("Updating Sent copy settings…"));
        let updates = ui_task_tx_for_sent_copy_policy.clone();
        runtime_for_sent_copy_policy.spawn(async move {
            let message = match core.set_account_sent_copy_policy(account_id, &value).await {
                Ok(_) => {
                    UiMessage::plain("Sent copy settings updated.")
                }
                Err(error) => UiMessage::detail("Could not update Sent copy settings: {}", error),
            };
            // Reload on both success and failure so the selector always shows
            // the authoritative persisted value.
            let accounts = core.load_account_snapshot().await.ok();
            let _ = updates
                .send(UiTaskUpdate {
                    message,
                    accounts,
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
    });

    // The two choices of an account about the copy kept on this computer.
    for keep_missing in [true, false] {
        let app_weak = app.as_weak();
        let state_for_choice = Rc::clone(&state);
        let runtime_for_choice = Rc::clone(&runtime);
        let updates_for_choice = ui_task_tx.clone();
        let save = move |account_id: i32, value: bool| {
            let Some(app) = app_weak.upgrade() else {
                return;
            };
            let Some(core) = state_for_choice.borrow().core.clone() else {
                app.set_sync_status(UiMessage::plain("This setting needs local mail data."));
                return;
            };
            let account_id = i64::from(account_id);
            let updates = updates_for_choice.clone();
            runtime_for_choice.spawn(async move {
                let result = if keep_missing {
                    core.set_account_keep_missing(account_id, value).await
                } else {
                    core.set_account_search_server(account_id, value).await
                };
                let message = match result {
                    Ok(()) => UiMessage::plain("Account setting saved."),
                    Err(error) => UiMessage::detail("Could not save the account setting: {}", error),
                };
                // Reload either way so the selector shows what is stored.
                let accounts = core.load_account_snapshot().await.ok();
                let _ = updates
                    .send(UiTaskUpdate {
                        message,
                        accounts,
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
        };
        if keep_missing {
            app.on_save_account_keep_missing(save);
        } else {
            app.on_save_account_search_server(save);
        }
    }

    let app_weak = app.as_weak();
    let state_for_remote_images = Rc::clone(&state);
    let runtime_for_remote_images = Rc::clone(&runtime);
    let remote_images_cache_dir = platform.paths.cache_dir.clone();
    app.on_set_remote_images(move |enabled| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if !cfg!(feature = "remote-content") {
            app.set_sync_status(UiMessage::plain(
                "Remote images are unavailable in this minimal build.",
            ));
            app.set_remote_images_enabled(false);
            return;
        }

        if enabled && rustmail_core::qubes::tor_mode() {
            app.set_sync_status(UiMessage::plain(
                "Remote content stays off while the Tor-friendly mode is on (Settings, Qubes OS features).",
            ));
            app.set_remote_images_enabled(false);
            return;
        }
        let core = state_for_remote_images.borrow().core.clone();
        if let Some(core) = core.as_ref()
            && let Err(error) =
                runtime_for_remote_images.block_on(core.set_load_remote_images(enabled))
        {
            app.set_sync_status(UiMessage::detail(
                "Could not save remote-image setting: {}",
                error,
            ));
            return;
        }

        let mut sender_icon_error = None;
        {
            let mut state = state_for_remote_images.borrow_mut();
            state.remote_images_enabled = enabled;
            state.remote_images_override_id = None;
            state.favicon_icons.clear();
            state.favicon_pending.clear();
            state.favicon_missing.clear();
            state.favicon_retry.clear();
            state.favicon_generation = state.favicon_generation.wrapping_add(1);
            state.favicon_loader = if enabled {
                match FaviconLoader::new(&remote_images_cache_dir) {
                    Ok(loader) => Some(loader),
                    Err(error) => {
                        sender_icon_error = Some(error);
                        None
                    }
                }
            } else {
                None
            };

            let renderer = Rc::clone(&state.email_renderer);
            let configure_result = renderer
                .borrow_mut()
                .configure_resources(runtime_for_remote_images.handle().clone(), enabled);
            if let Err(error) = configure_result {
                state.remote_images_enabled = false;
                state.favicon_loader = None;
                if let Some(core) = core.as_ref() {
                    let _ = runtime_for_remote_images.block_on(core.set_load_remote_images(false));
                }
                let _ = renderer
                    .borrow_mut()
                    .configure_resources(runtime_for_remote_images.handle().clone(), false);
                app.set_remote_images_enabled(false);
                app.set_sync_status(UiMessage::detail("Remote images unavailable: {}", error));
                return;
            }
        }

        app.set_remote_images_enabled(enabled);
        app.set_sync_status(if let Some(error) = sender_icon_error {
            UiMessage::detail("Remote sender icons unavailable: {}", error)
        } else if enabled {
            UiMessage::plain("Remote body images and sender favicons enabled.")
        } else {
            UiMessage::plain("Remote images blocked.")
        });
        if let Err(error) =
            render_current(&app, &state_for_remote_images, &runtime_for_remote_images)
        {
            app.set_render_status(UiMessage::detail(
                "Could not refresh message images: {}",
                error,
            ));
        }
    });

    let retry_app = app.as_weak();
    let retry_state = Rc::clone(&state);
    let retry_runtime = Rc::clone(&runtime);
    app.global::<EmailReader>().on_retry_images(move || {
        let Some(app) = retry_app.upgrade() else {
            return;
        };
        retry_state.borrow().email_renderer.borrow_mut().loaded_key = None;
        if let Err(error) = render_current(&app, &retry_state, &retry_runtime) {
            app.set_render_status(UiMessage::detail(
                "Could not load message images: {}",
                error,
            ));
        }
    });

    let app_weak = app.as_weak();
    let state_for_message_images = Rc::clone(&state);
    let runtime_for_message_images = Rc::clone(&runtime);
    app.on_load_remote_images_for_message(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if !cfg!(feature = "remote-content") {
            app.set_render_status(UiMessage::plain("Remote-image loading is disabled."));
            return;
        }
        if rustmail_core::qubes::tor_mode() {
            app.set_render_status(UiMessage::plain(
                "Remote content stays off while the Tor-friendly mode is on (Settings, Qubes OS features).",
            ));
            return;
        }
        {
            state_for_message_images
                .borrow()
                .email_renderer
                .borrow_mut()
                .loaded_key = None;
            let mut state = state_for_message_images.borrow_mut();
            state.remote_images_override_id = state.selected_id;
        }
        if let Err(error) =
            render_current(&app, &state_for_message_images, &runtime_for_message_images)
        {
            app.set_render_status(UiMessage::detail(
                "Could not load message images: {}",
                error,
            ));
        }
    });

    // Sync is network-bound and may take many seconds. Run it (including the
    // expensive exact sidebar recount) on Tokio, then wake Slint once the small
    // result is ready.
    let (sync_raw_tx, sync_rx) = bounded_ui_channel::<SyncUpdate>();
    let sync_tx = UiSender::new(
        sync_raw_tx,
        UiWake::new(app.as_weak(), |app| app.invoke_drain_sync_updates()),
    );
    let sync_in_progress = Rc::new(Cell::new(false));
    let sync_cooldown = Rc::new(refresh_cooldown::Cooldown::default());
    let sync_rx = Rc::new(RefCell::new(sync_rx));
    let sync_state = Rc::clone(&state);
    let sync_runtime = Rc::clone(&runtime);
    let sync_progress = Rc::clone(&sync_in_progress);
    let sync_cooldown_done = Rc::clone(&sync_cooldown);
    let sync_app = app.as_weak();
    let sync_tx_for_all = sync_tx.clone();
    app.on_drain_sync_updates(move || {
        while let Ok(update) = sync_rx.borrow_mut().try_recv() {
            sync_progress.set(false);
            sync_cooldown_done.finished();
            let Some(app) = sync_app.upgrade() else {
                return;
            };
            app.set_sync_in_progress(false);
            match update.result {
                Ok(()) => {
                    {
                        let mut state = sync_state.borrow_mut();
                        state.using_core = true;
                        if let Some(metadata) = update.metadata.filter(|metadata| {
                            state.core.as_ref().is_some_and(|core| {
                                core.account_revision() == metadata.account_revision
                            })
                        }) {
                            state.mailboxes = metadata.mailboxes;
                            state.unified_mailboxes = metadata.unified_mailboxes;
                            state.inbox_count = metadata.inbox_count;
                        }
                    }
                    if let Err(error) =
                        refresh_from_source(&app, &sync_state, &sync_runtime, true, &[])
                    {
                        app.set_sync_status(UiMessage::detail(
                            "Sync finished, refresh failed: {}",
                            error,
                        ));
                    } else {
                        app.set_sync_status(UiMessage::plain("Sync complete."));
                    }
                }
                Err(error) => app.set_sync_status(UiMessage::detail("Sync failed: {}", error)),
            }
        }
    });

    let app_weak = app.as_weak();
    let state_for_sync = Rc::clone(&state);
    let runtime_for_sync = Rc::clone(&runtime);
    let sync_progress_for_click = Rc::clone(&sync_in_progress);
    let sync_cooldown_for_click = Rc::clone(&sync_cooldown);
    let sync_cooldown_for_account_click = Rc::clone(&sync_cooldown);
    // Retry or discard the mail changes the server refused.
    for retry in [true, false] {
        let app_weak = app.as_weak();
        let state_for_failed = Rc::clone(&state);
        let runtime_for_failed = Rc::clone(&runtime);
        let handler = move || {
            let Some(core) = state_for_failed.borrow().core.clone() else {
                return;
            };
            let app_weak = app_weak.clone();
            runtime_for_failed.spawn(async move {
                let done = if retry {
                    core.retry_failed_changes().await
                } else {
                    core.discard_failed_changes().await
                };
                let remaining = core.failed_changes().await.unwrap_or(0);
                let reason = core.failed_change_reason().await;
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(app) = app_weak.upgrade() else {
                        return;
                    };
                    app.set_failed_changes(i32::try_from(remaining).unwrap_or(i32::MAX));
                    app.set_failed_changes_reason(reason.into());
                    match done {
                        Ok(_) if retry => {
                            app.set_sync_status(UiMessage::plain("Trying the failed changes again…"));
                        }
                        Ok(_) => {
                            app.set_sync_status(UiMessage::plain("Failed changes discarded."));
                        }
                        Err(error) => {
                            app.set_sync_status(UiMessage::detail("Message action failed: {}", error));
                        }
                    }
                });
            });
        };
        if retry {
            app.on_retry_failed_changes(handler);
        } else {
            app.on_discard_failed_changes(handler);
        }
    }

    // The same, one change at a time, from the list the "Details" button opens.
    {
        let failed_ui = app.global::<FailedChangesUi>();
        let rows_for = |app_weak: slint::Weak<AppWindow>,
                        core: CoreMailSource,
                        decision: Option<(i64, bool)>| {
            async move {
                let done = match decision {
                    Some((id, retry)) => core
                        .decide_failed_change(id, retry)
                        .await
                        .map(|answer| (!retry).then_some(answer)),
                    None => Ok(None),
                };
                let rows = core.failed_change_rows().await;
                let remaining = core.failed_changes().await.unwrap_or(0);
                let reason = core.failed_change_reason().await;
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(app) = app_weak.upgrade() else {
                        return;
                    };
                    let model: Vec<FailedChangeRow> = rows
                        .into_iter()
                        .map(|row| FailedChangeRow {
                            id: i32::try_from(row.id).unwrap_or(i32::MAX),
                            kind: row.kind.into(),
                            subject: row.subject.into(),
                            reason: row.reason.into(),
                        })
                        .collect();
                    app.global::<FailedChangesUi>()
                        .set_rows(slint::ModelRc::new(slint::VecModel::from(model)));
                    app.set_failed_changes(i32::try_from(remaining).unwrap_or(i32::MAX));
                    app.set_failed_changes_reason(reason.into());
                    match done {
                        Err(error) => app
                            .set_sync_status(UiMessage::detail("Message action failed: {}", error)),
                        Ok(Some(true)) => app.set_sync_status(UiMessage::plain(
                            "Change discarded and undone on this device.",
                        )),
                        Ok(Some(false)) => app.set_sync_status(UiMessage::plain(
                            "Change discarded; the message still shows it.",
                        )),
                        Ok(None) => {}
                    }
                });
            }
        };
        let rows_for = Rc::new(rows_for);
        for (kind, retry) in [("refresh", None), ("retry", Some(true)), ("discard", Some(false))] {
            let app_weak = app.as_weak();
            let state_for_failed = Rc::clone(&state);
            let runtime_for_failed = Rc::clone(&runtime);
            let rows_for = Rc::clone(&rows_for);
            let handler = move |id: i32| {
                let Some(core) = state_for_failed.borrow().core.clone() else {
                    return;
                };
                let decision = retry.map(|retry| (i64::from(id), retry));
                runtime_for_failed.spawn(rows_for(app_weak.clone(), core, decision));
            };
            match kind {
                "retry" => failed_ui.on_retry(handler),
                "discard" => failed_ui.on_discard(handler),
                _ => failed_ui.on_refresh(move || handler(0)),
            }
        }
    }

    // "Copy to / Move to local folder…" from a message's menu: list the folders
    // of Local accounts, then copy the message into the one that is chosen.
    {
        let picker = app.global::<LocalFolderPickerUi>();
        let app_weak_refresh = app.as_weak();
        let state_for_refresh = Rc::clone(&state);
        let runtime_for_refresh = Rc::clone(&runtime);
        picker.on_refresh(move || {
            let Some(core) = state_for_refresh.borrow().core.clone() else {
                return;
            };
            let app_weak = app_weak_refresh.clone();
            runtime_for_refresh.spawn(async move {
                let targets = core.local_copy_targets().await;
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(app) = app_weak.upgrade() else {
                        return;
                    };
                    let rows: Vec<LocalFolderRow> = targets
                        .into_iter()
                        .map(|target| LocalFolderRow {
                            id: i32::try_from(target.folder_id).unwrap_or(i32::MAX),
                            label: target.label.into(),
                        })
                        .collect();
                    app.global::<LocalFolderPickerUi>()
                        .set_rows(slint::ModelRc::new(slint::VecModel::from(rows)));
                });
            });
        });
        // What "Undo" after a move to another account's folder needs.
        let move_undo_slot = Arc::clone(&state.borrow().move_undo);
        {
            let app_weak_undo = app.as_weak();
            let state_for_undo = Rc::clone(&state);
            let runtime_for_undo = Rc::clone(&runtime);
            let slot_for_undo = Arc::clone(&move_undo_slot);
            app.global::<MoveUndoUi>().on_undo(move || {
                let Some(app) = app_weak_undo.upgrade() else {
                    return;
                };
                app.global::<MoveUndoUi>().set_active(false);
                let last_action = app.global::<MoveUndoUi>().get_kind() == "last";
                let undo = slot_for_undo.lock().ok().and_then(|mut slot| slot.take());
                let Some(core) = state_for_undo.borrow().core.clone() else {
                    return;
                };
                if last_action {
                    // The last trash, archive or spam: put it back.
                    let weak = app.as_weak();
                    runtime_for_undo.spawn(async move {
                        let result = core.undo_last_action().await;
                        let _ = slint::invoke_from_event_loop(move || {
                            let Some(app) = weak.upgrade() else {
                                return;
                            };
                            app.set_sync_status(match result {
                                Ok(true) => UiMessage::plain("Action undone."),
                                Ok(false) => UiMessage::plain("There was nothing left to undo."),
                                Err(error) => UiMessage::detail("Could not undo: {}", error),
                            });
                        });
                    });
                    return;
                }
                let Some(undo) = undo else {
                    return;
                };
                let weak = app.as_weak();
                runtime_for_undo.spawn(async move {
                    let result = core.undo_move(undo).await;
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(app) = weak.upgrade() else {
                            return;
                        };
                        app.set_sync_status(match result {
                            Ok(()) => UiMessage::plain(
                                "Move undone. The originals are back and the copies are in Trash.",
                            ),
                            Err(error) => {
                                UiMessage::detail("Could not undo the move: {}", error)
                            }
                        });
                    });
                });
            });
        }
        let app_weak_choose = app.as_weak();
        let state_for_choose = Rc::clone(&state);
        let runtime_for_choose = Rc::clone(&runtime);
        picker.on_choose(move |folder_id| {
            let Some(app) = app_weak_choose.upgrade() else {
                return;
            };
            let picker = app.global::<LocalFolderPickerUi>();
            let message_id = picker.get_thread_key();
            let moves = picker.get_moving();
            let bulk = picker.get_bulk();
            let (core, thread_ids) = {
                let state = state_for_choose.borrow();
                let ids = if bulk {
                    mail_operation_ids(&state.messages, &state.checked_ids, message_id)
                } else {
                    vec![message_id]
                };
                let mut threads: Vec<i64> = Vec::new();
                for id in ids {
                    if let Some(thread) = state
                        .messages
                        .iter()
                        .find(|message| message.id == id)
                        .and_then(|message| message.thread_id)
                        && !threads.contains(&thread)
                    {
                        threads.push(thread);
                    }
                }
                (state.core.clone(), threads)
            };
            let Some(core) = core.filter(|_| !thread_ids.is_empty()) else {
                app.set_render_status(UiMessage::detail(
                    "Message action failed: {}",
                    "the message is no longer in the list",
                ));
                return;
            };
            let app_weak = app.as_weak();
            let move_undo_slot_for_result = Arc::clone(&move_undo_slot);
            runtime_for_choose.spawn(async move {
                let result = core
                    .copy_threads(thread_ids, i64::from(folder_id), moves)
                    .await;
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(app) = app_weak.upgrade() else {
                        return;
                    };
                    match result {
                        Ok(undo) if moves => {
                            let message = UiMessage::plain("Moved to the local folder.");
                            app.set_sync_status(message.clone());
                            if let Some(undo) = undo {
                                if let Ok(mut slot) = move_undo_slot_for_result.lock() {
                                    *slot = Some(undo);
                                }
                                let undo_ui = app.global::<MoveUndoUi>();
                                undo_ui.set_text(translated(&app, &message));
                                undo_ui.set_active(true);
                            }
                        }
                        Ok(_) => {
                            app.set_sync_status(UiMessage::plain("Copied to the local folder."));
                        }
                        Err(error) => {
                            app.set_render_status(UiMessage::detail(
                                "Message action failed: {}",
                                error,
                            ));
                        }
                    }
                });
            });
        });
    }

    app.on_sync_mail(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if sync_cooldown_for_click.active() {
            app.set_sync_status(UiMessage::plain("Mail was fetched a moment ago."));
            return;
        }
        if sync_progress_for_click.replace(true) {
            return;
        }
        let (core, scope) = {
            let state = state_for_sync.borrow();
            (state.core.clone(), state.scope)
        };
        let Some(core) = core else {
            sync_progress_for_click.set(false);
            app.set_sync_status(UiMessage::plain(
                "Local mail data is unavailable; preview data is read-only.",
            ));
            return;
        };
        app.set_sync_in_progress(true);
        app.set_sync_status(UiMessage::plain("Synchronizing accounts…"));
        let sync_tx = sync_tx.clone();
        runtime_for_sync.spawn(async move {
            let result = core.sync_now(None).await;
            let metadata = if result.is_ok() {
                core.load_mail_metadata(scope).await.ok()
            } else {
                None
            };
            let _ = sync_tx.send(SyncUpdate { result, metadata }).await;
        });
    });

    let app_weak = app.as_weak();
    let state_for_account_sync = Rc::clone(&state);
    let runtime_for_account_sync = Rc::clone(&runtime);
    let sync_progress_for_account_click = Rc::clone(&sync_in_progress);
    app.on_sync_account(move |account_id| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if sync_cooldown_for_account_click.active() {
            app.set_sync_status(UiMessage::plain("Mail was fetched a moment ago."));
            return;
        }
        if sync_progress_for_account_click.replace(true) {
            return;
        }
        let (core, scope) = {
            let state = state_for_account_sync.borrow();
            (state.core.clone(), state.scope)
        };
        let Some(core) = core else {
            sync_progress_for_account_click.set(false);
            app.set_sync_status(UiMessage::plain(
                "Local mail data is unavailable; preview data is read-only.",
            ));
            return;
        };
        app.set_sync_in_progress(true);
        app.set_sync_status(UiMessage::plain("Synchronizing account…"));
        let sync_tx = sync_tx_for_all.clone();
        let account_id = i64::from(account_id);
        runtime_for_account_sync.spawn(async move {
            let result = core.sync_now(Some(account_id)).await;
            let metadata = if result.is_ok() {
                core.load_mail_metadata(scope).await.ok()
            } else {
                None
            };
            let _ = sync_tx.send(SyncUpdate { result, metadata }).await;
        });
    });

    let app_weak = app.as_weak();
    let state_for_check = Rc::clone(&state);
    let runtime_for_check = Rc::clone(&runtime);
    app.on_set_email_checked(move |id, checked| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let rows = Rc::clone(&state_for_check.borrow().email_rows);
        let is_visible = (0..rows.row_count())
            .filter_map(|index| rows.row_data(index))
            .any(|row| row.id == id);
        if !is_visible {
            return;
        }
        if checked {
            state_for_check.borrow_mut().checked_ids.insert(id);
        } else {
            state_for_check.borrow_mut().checked_ids.remove(&id);
        }
        refresh_rows_only(&app, &state_for_check, &runtime_for_check);
    });

    let app_weak = app.as_weak();
    let state_for_check_all = Rc::clone(&state);
    let runtime_for_check_all = Rc::clone(&runtime);
    app.on_set_all_emails_checked(move |checked| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let rows = Rc::clone(&state_for_check_all.borrow().email_rows);
        let visible_ids = (0..rows.row_count())
            .filter_map(|index| rows.row_data(index))
            .map(|row| row.id)
            .collect::<Vec<_>>();
        {
            let mut state = state_for_check_all.borrow_mut();
            if checked {
                state.checked_ids.extend(visible_ids);
            } else {
                for id in visible_ids {
                    state.checked_ids.remove(&id);
                }
            }
        }
        refresh_rows_only(&app, &state_for_check_all, &runtime_for_check_all);
    });

    let app_weak = app.as_weak();
    let state_for_mail_group = Rc::clone(&state);
    let runtime_for_mail_group = Rc::clone(&runtime);
    app.on_toggle_mail_group(move |key| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if !app.get_group_mail_by_date() {
            return;
        }
        let key = key.to_string();
        let header_exists = state_for_mail_group
            .borrow()
            .mail_list_entries
            .iter()
            .any(|entry| entry.is_header && entry.group_key.as_str() == key);
        if !header_exists {
            return;
        }
        let motion_enabled = app.global::<MotionSettings>().get_enabled();
        let generation = {
            let mut state = state_for_mail_group.borrow_mut();
            let (generation, _) = state.mail_groups.toggle(&key);
            if !motion_enabled {
                state.mail_groups.finish_transition(&key, generation);
            }
            generation
        };
        refresh_rows_only(&app, &state_for_mail_group, &runtime_for_mail_group);
        if motion_enabled {
            let state = Rc::clone(&state_for_mail_group);
            let runtime = Rc::clone(&runtime_for_mail_group);
            let app_weak = app.as_weak();
            Timer::single_shot(Duration::from_millis(330), move || {
                if state.borrow_mut().mail_groups.finish_transition(&key, generation)
                    && let Some(app) = app_weak.upgrade()
                {
                    refresh_rows_only(&app, &state, &runtime);
                }
            });
        }
    });

    let app_weak = app.as_weak();
    let state_for_action = Rc::clone(&state);
    let runtime_for_action = Rc::clone(&runtime);
    app.on_message_action(move |action| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if matches!(action.as_str(), "copy_local" | "move_local") {
            let selected = state_for_action.borrow().selected_id;
            match selected {
                Some(id) => open_local_folder_picker(&app, id, action == "move_local", false),
                None => app.set_render_status(UiMessage::detail(
                    "Message action failed: {}",
                    "no message is selected",
                )),
            }
            return;
        }
        if let Err(error) =
            perform_selected_action(&app, &state_for_action, &runtime_for_action, &action)
        {
            app.set_render_status(UiMessage::detail("Message action failed: {}", error));
        }
    });

    let app_weak = app.as_weak();
    let state_for_row_action = Rc::clone(&state);
    let runtime_for_row_action = Rc::clone(&runtime);
    app.on_message_action_for_email(move |id, action| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        // Reply and forward keys on a list row: show the message, then write.
        if matches!(action.as_str(), "reply" | "reply_all" | "forward") {
            app.invoke_select_email(id);
            app.invoke_compose_message_action(action);
            return;
        }
        if let Err(error) = perform_mail_list_action(
            &app,
            &state_for_row_action,
            &runtime_for_row_action,
            id,
            &action,
            action != "delete_permanently",
        ) {
            app.set_render_status(UiMessage::detail("Message action failed: {}", error));
        }
    });

    let app_weak = app.as_weak();
    let state_for_bulk_action = Rc::clone(&state);
    let runtime_for_bulk_action = Rc::clone(&runtime);
    app.on_bulk_message_action(move |action| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(trigger_id) = state_for_bulk_action
            .borrow()
            .checked_ids
            .iter()
            .next()
            .copied()
        else {
            return;
        };
        if matches!(action.as_str(), "copy_local" | "move_local") {
            open_local_folder_picker(&app, trigger_id, action == "move_local", true);
            return;
        }
        if let Err(error) = perform_mail_list_action(
            &app,
            &state_for_bulk_action,
            &runtime_for_bulk_action,
            trigger_id,
            &action,
            true,
        ) {
            app.set_render_status(UiMessage::detail("Message action failed: {}", error));
        }
    });

    let app_weak = app.as_weak();
    let state_for_empty_trash = Rc::clone(&state);
    app.on_empty_trash(move |requested_account_id| {
        let Some(app) = app_weak.upgrade() else { return; };
        let request = {
            let state = state_for_empty_trash.borrow();
            if !state.using_core { return; }
            // A negative id empties the trash currently shown.
            let account_id = match (requested_account_id, state.scope) {
                (0, _) | (..0, Scope::Unified(StandardMailbox::Trash)) => None,
                (1.., _) => Some(i64::from(requested_account_id)),
                (_, Scope::Account { account_id, mailbox: StandardMailbox::Trash }) => Some(account_id),
                _ => return,
            };
            state.core.clone().map(|core| (core, account_id))
        };
        let Some((core, account_id)) = request else {
            return;
        };
        if let Err(error) = mail_work::enqueue(
            &state_for_empty_trash,
            core,
            vec![(
                -1,
                mail::MailTarget::Thread(0),
                mail_work::Operation::EmptyTrash(account_id),
            )],
        ) {
            app.set_render_status(UiMessage::detail("Message action failed: {}", error));
        }
    });

    let app_weak = app.as_weak();
    let state_for_block = Rc::clone(&state);
    let runtime_for_block = Rc::clone(&runtime);
    app.on_block_sender(move || {
        let Some(app) = app_weak.upgrade() else { return; };
        let (core, row, conversation_message_id) = {
            let state = state_for_block.borrow();
            let row = state
                .selected_id
                .and_then(|id| state.messages.iter().find(|message| message.id == id))
                .cloned();
            let conversation_message_id = row.as_ref().and_then(|row| {
                (state.conversation_owner_id == Some(row.id))
                    .then(|| {
                        state
                            .conversation_messages
                            .get(state.conversation_selected_index)
                            .map(|message| i64::from(message.id))
                    })
                    .flatten()
            });
            (state.core.clone(), row, conversation_message_id)
        };
        let (Some(core), Some(row)) = (core, row) else {
            app.set_render_status(UiMessage::plain("Choose a message first."));
            return;
        };
        let result = runtime_for_block.block_on(async {
            let source = core.load_compose_source(&row, conversation_message_id).await?;
            core.block_sender(source.message_id).await
        });
        match result {
            Ok(address) => {
                app.set_sync_status(UiMessage::detail(
                    "Blocked {}. Their mail now goes to Spam.",
                    address,
                ));
                let _ = refresh_from_source(&app, &state_for_block, &runtime_for_block, true, &[]);
            }
            Err(error) => app.set_render_status(UiMessage::detail(
                "Could not block the sender: {}",
                error,
            )),
        }
    });

    // "Ignore conversation" in the message menu.
    {
        let app_weak = app.as_weak();
        let state_for_look = Rc::clone(&state);
        let runtime_for_look = Rc::clone(&runtime);
        app.global::<IgnoreUi>().on_look(move || {
            let Some(app) = app_weak.upgrade() else {
                return;
            };
            let ignored = selected_source(&state_for_look)
                .map(|(core, row, message)| {
                    runtime_for_look.block_on(async {
                        match core.load_compose_source(&row, message).await {
                            Ok(source) => core.conversation_ignored(source.message_id).await,
                            Err(_) => false,
                        }
                    })
                })
                .unwrap_or(false);
            app.global::<IgnoreUi>().set_ignored(ignored);
        });
        let app_weak = app.as_weak();
        let state_for_ignore = Rc::clone(&state);
        let runtime_for_ignore = Rc::clone(&runtime);
        app.global::<IgnoreUi>().on_set(move |ignored| {
            let Some(app) = app_weak.upgrade() else {
                return;
            };
            let Some((core, row, message)) = selected_source(&state_for_ignore) else {
                app.set_render_status(UiMessage::plain("Choose a message first."));
                return;
            };
            let result = runtime_for_ignore.block_on(async {
                let source = core.load_compose_source(&row, message).await?;
                core.set_conversation_ignored(source.message_id, ignored)
                    .await
            });
            match result {
                Ok(()) => {
                    app.global::<IgnoreUi>().set_ignored(ignored);
                    app.set_sync_status(if ignored {
                        UiMessage::plain("New mail in this conversation will be marked as read.")
                    } else {
                        UiMessage::plain("This conversation is no longer ignored.")
                    });
                    let _ = refresh_from_source(
                        &app,
                        &state_for_ignore,
                        &runtime_for_ignore,
                        true,
                        &[],
                    );
                }
                Err(error) => app.set_render_status(UiMessage::detail(
                    "Could not change the conversation: {}",
                    error,
                )),
            }
        });
    }

    // "Import attached key" in the message menu.
    {
        let app_weak = app.as_weak();
        let state_for_import = Rc::clone(&state);
        let runtime_for_import = Rc::clone(&runtime);
        app.global::<KeyImportUi>().on_import_attached(move || {
            let Some(app) = app_weak.upgrade() else {
                return;
            };
            let Some((core, row, message)) = selected_source(&state_for_import) else {
                app.set_render_status(UiMessage::plain("Choose a message first."));
                return;
            };
            let result = runtime_for_import.block_on(async {
                let source = core.load_compose_source(&row, message).await?;
                core.import_attached_keys(source.message_id).await
            });
            match result {
                Ok(keys) if keys.is_empty() => app.set_render_status(UiMessage::plain(
                    "No public key is attached to this message.",
                )),
                Ok(keys) => app.set_sync_status(UiMessage::detail(
                    "Imported keys: {}. Check each fingerprint with its owner.",
                    keys.join(", "),
                )),
                Err(error) => app.set_render_status(UiMessage::detail(
                    "Could not import the key: {}",
                    error,
                )),
            }
        });
    }

    // "Unsubscribe…" in the message menu.
    {
        let app_weak = app.as_weak();
        let state_for_unsubscribe = Rc::clone(&state);
        let runtime_for_unsubscribe = Rc::clone(&runtime);
        let opener = platform.external_urls.clone();
        app.global::<UnsubscribeUi>().on_unsubscribe(move || {
            let Some(app) = app_weak.upgrade() else {
                return;
            };
            let (core, row, conversation_message_id) = {
                let state = state_for_unsubscribe.borrow();
                let row = state
                    .selected_id
                    .and_then(|id| state.messages.iter().find(|message| message.id == id))
                    .cloned();
                let conversation_message_id = row.as_ref().and_then(|row| {
                    (state.conversation_owner_id == Some(row.id))
                        .then(|| {
                            state
                                .conversation_messages
                                .get(state.conversation_selected_index)
                                .map(|message| i64::from(message.id))
                        })
                        .flatten()
                });
                (state.core.clone(), row, conversation_message_id)
            };
            let (Some(core), Some(row)) = (core, row) else {
                app.set_render_status(UiMessage::plain("Choose a message first."));
                return;
            };
            let result = runtime_for_unsubscribe.block_on(async {
                let source = core.load_compose_source(&row, conversation_message_id).await?;
                let profile = core
                    .file_core()
                    .trust_target(source.message_id)
                    .await
                    .map_err(|error| error.to_string())?;
                core.unsubscribe_message(source.message_id)
                    .await
                    .map(|outcome| (outcome, profile))
            });
            let (result, profile) = match result {
                Ok((outcome, profile)) => (Ok(outcome), profile),
                Err(error) => (Err(error), None),
            };
            match result {
                Ok(rustmail_core::models::UnsubscribeOutcome::OneClick) => app.set_sync_status(
                    UiMessage::plain("Unsubscribed: the sender accepted the request."),
                ),
                Ok(rustmail_core::models::UnsubscribeOutcome::MailtoSent) => app.set_sync_status(
                    UiMessage::plain("Unsubscribe request sent by email to the sender."),
                ),
                Ok(rustmail_core::models::UnsubscribeOutcome::NeedsBrowser { url }) => {
                    match opener.open_external_for(&url, profile) {
                        Ok(()) => app.set_sync_status(UiMessage::plain(
                            "Opening the sender's unsubscribe page in your browser.",
                        )),
                        Err(error) => app.set_render_status(UiMessage::detail(
                            "Could not unsubscribe: {}",
                            error,
                        )),
                    }
                }
                Err(error) if error.contains("no List-Unsubscribe") => app.set_render_status(
                    UiMessage::plain("This message has no unsubscribe link."),
                ),
                Err(error) => {
                    app.set_render_status(UiMessage::detail("Could not unsubscribe: {}", error))
                }
            }
        });
    }

    let app_weak = app.as_weak();
    let state_for_mark_read = Rc::clone(&state);
    let runtime_for_mark_read = Rc::clone(&runtime);
    app.on_mark_folder_read(move |folder_id| {
        let Some(app) = app_weak.upgrade() else { return; };
        let core = {
            let state = state_for_mark_read.borrow();
            if !state.using_core || folder_id < 0 { return; }
            state.core.clone()
        };
        let Some(core) = core else { return; };
        match runtime_for_mark_read.block_on(core.mark_folder_read(i64::from(folder_id))) {
            Ok(0) => app.set_sync_status(UiMessage::plain("There is no unread mail in this folder.")),
            Ok(_) => {
                app.set_sync_status(UiMessage::plain("Marked the folder as read."));
                let _ = refresh_from_source(&app, &state_for_mark_read, &runtime_for_mark_read, true, &[]);
            }
            Err(error) => app.set_render_status(UiMessage::detail("Message action failed: {}", error)),
        }
    });

    let app_weak = app.as_weak();
    let state_for_skip_sync = Rc::clone(&state);
    let runtime_for_skip_sync = Rc::clone(&runtime);
    app.on_skip_folder_sync(move |folder_id| {
        let Some(app) = app_weak.upgrade() else { return; };
        let core = {
            let state = state_for_skip_sync.borrow();
            if !state.using_core || folder_id < 0 { return; }
            state.core.clone()
        };
        let Some(core) = core else { return; };
        match runtime_for_skip_sync.block_on(core.set_folder_synced(i64::from(folder_id), false)) {
            Ok(()) => {
                app.set_sync_status(UiMessage::plain("The folder is left out of the sync. Put it back in Settings, Accounts, Folders."));
                let _ = refresh_from_source(&app, &state_for_skip_sync, &runtime_for_skip_sync, true, &[]);
            }
            Err(error) => app.set_render_status(UiMessage::detail("Could not leave the folder out: {}", error)),
        }
    });

    let app_weak = app.as_weak();
    let state_for_mark_scope = Rc::clone(&state);
    let runtime_for_mark_scope = Rc::clone(&runtime);
    app.on_mark_scope_read(move |scope| {
        let Some(app) = app_weak.upgrade() else { return; };
        let Ok(scope) = scope.as_str().parse::<mail_scope::Scope>() else { return; };
        let core = {
            let state = state_for_mark_scope.borrow();
            if !state.using_core { return; }
            state.core.clone()
        };
        let Some(core) = core else { return; };
        match runtime_for_mark_scope.block_on(core.mark_scope_read(scope)) {
            Ok(0) => app.set_sync_status(UiMessage::plain("There is no unread mail in this folder.")),
            Ok(_) => {
                app.set_sync_status(UiMessage::plain("Marked the folder as read."));
                let _ = refresh_from_source(&app, &state_for_mark_scope, &runtime_for_mark_scope, true, &[]);
            }
            Err(error) => app.set_render_status(UiMessage::detail("Message action failed: {}", error)),
        }
    });

    let app_weak = app.as_weak();
    let state_for_import_mail = Rc::clone(&state);
    let runtime_for_import_mail = Rc::clone(&runtime);
    // The import that is running, so "Stop importing" can reach it.
    let running_import: Rc<std::cell::RefCell<Option<rustmail_core::mail_import::ImportControl>>> =
        Rc::new(std::cell::RefCell::new(None));
    let running_import_for_start = Rc::clone(&running_import);
    app.on_import_mail_files(move |folder_id| {
        let Some(app) = app_weak.upgrade() else { return; };
        if running_import_for_start.borrow().is_some() {
            // One import at a time: show the one that is running.
            app.set_import_dialog_open(true);
            return;
        }
        let core = {
            let state = state_for_import_mail.borrow();
            if !state.using_core || folder_id < 0 { return; }
            state.core.clone()
        };
        let Some(core) = core else { return; };
        let title = ui_message::translated(&app, &UiMessage::plain("Import mail files"));
        let mut dialog = rfd::FileDialog::new()
            .set_title(title.to_string())
            .add_filter("Mail files", &["eml", "emlx", "mbox", "mbx", "zip", "tar", "tgz", "gz"]);
        if let Some(dir) = rustmail_core::qubes::incoming_dir() {
            dialog = dialog.set_directory(dir);
        }
        let Some(paths) = dialog.pick_files()
        else {
            return;
        };
        let progress_text = |app: &AppWindow, imported: usize, there: usize, skipped: usize| {
            ui_message::translated(
                app,
                &UiMessage::three_arguments(
                    "Imported {} messages; {} were already in the folder and {} could not be used.",
                    imported,
                    there,
                    skipped,
                ),
            )
        };
        let weak_for_progress = app_weak.clone();
        let control = rustmail_core::mail_import::ImportControl::new().with_progress(move |report| {
            let (imported, there, skipped) =
                (report.imported, report.already_there, report.skipped.len());
            let _ = weak_for_progress.upgrade_in_event_loop(move |app| {
                app.set_import_progress(progress_text(&app, imported, there, skipped));
            });
        });
        *running_import_for_start.borrow_mut() = Some(control.clone());
        app.set_import_progress(progress_text(&app, 0, 0, 0));
        app.set_import_dialog_open(true);
        let core = core.file_core();
        let handle = runtime_for_import_mail.spawn(async move {
            core.import_mail_files_controlled(i64::from(folder_id), paths, &control)
                .await
                .map_err(|error| error.to_string())
        });
        let weak = app_weak.clone();
        let state = Rc::clone(&state_for_import_mail);
        let runtime = Rc::clone(&runtime_for_import_mail);
        let running = Rc::clone(&running_import_for_start);
        let _ = slint::spawn_local(async move {
            let result = handle.await.map_err(|error| error.to_string()).and_then(|result| result);
            *running.borrow_mut() = None;
            let Some(app) = weak.upgrade() else { return; };
            app.set_import_dialog_open(false);
            match result {
                Ok(report) => {
                    if report.cancelled {
                        app.set_sync_status(UiMessage::plain(
                            "Import stopped. What was filed stays in the folder.",
                        ));
                    } else if report.waiting > 0 {
                        app.set_sync_status(UiMessage::plain(
                            "The messages are still being filed; they will appear shortly.",
                        ));
                    } else {
                        app.set_sync_status(UiMessage::three_arguments(
                            "Imported {} messages; {} were already in the folder and {} could not be used.",
                            report.imported,
                            report.already_there,
                            report.skipped.len(),
                        ));
                    }
                    let _ = refresh_from_source(&app, &state, &runtime, true, &[]);
                }
                Err(error) => app.set_render_status(UiMessage::detail("Could not import mail: {}", error)),
            }
        });
    });
    let running_import_for_stop = Rc::clone(&running_import);
    app.on_stop_import(move || {
        if let Some(control) = running_import_for_stop.borrow().as_ref() {
            control.cancel();
        }
    });

    let app_weak = app.as_weak();
    let state_for_label = Rc::clone(&state);
    app.on_toggle_mail_label(move |label_id, applied| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let (core, selected_id, thread_id) = {
            let state = state_for_label.borrow();
            let thread_id = state
                .selected_id
                .and_then(|id| state.messages.iter().find(|message| message.id == id))
                .and_then(|message| message.target());
            (state.core.clone(), state.selected_id, thread_id)
        };
        let result = (|| {
            let core = core.ok_or_else(|| "mail core is unavailable".to_owned())?;
            let thread_id = thread_id.ok_or_else(|| "no message is selected".to_owned())?;
            mail_work::enqueue(
                &state_for_label,
                core,
                vec![(
                    selected_id.unwrap(),
                    thread_id,
                    mail_work::Operation::Label(i64::from(label_id), applied),
                )],
            )
        })();
        if let Err(error) = result {
            app.set_render_status(UiMessage::detail("Could not update label: {}", error));
        }
    });

    let app_weak = app.as_weak();
    let state_for_save_label = Rc::clone(&state);
    let runtime_for_save_label = Rc::clone(&runtime);
    app.on_save_mail_label(
        move |label_id, owner_account_id, name, color, global, parent_label_id| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let (core, thread_id, selected_account_id, parent_path) = {
            let state = state_for_save_label.borrow();
            let selected = state
                .selected_id
                .and_then(|id| state.messages.iter().find(|message| message.id == id));
            (
                state.core.clone(),
                selected.and_then(|message| message.target()),
                selected.map(|message| message.account_id),
                if parent_label_id >= 0 {
                    state
                        .labels
                        .iter()
                        .find(|label| {
                            label.id == i64::from(parent_label_id)
                                && !label.is_auto
                                && label.owner_account_id == Some(i64::from(owner_account_id))
                        })
                        .map(|label| label.name.clone())
                        .ok_or_else(|| "the parent label no longer exists".to_owned())
                        .map(Some)
                } else {
                    Ok(None)
                },
            )
        };
        let existing_id = (label_id >= 0).then_some(i64::from(label_id));
        let color = format!(
            "#{:02x}{:02x}{:02x}",
            color.red(),
            color.green(),
            color.blue()
        );
        let result: Result<bool, String> = (|| {
            let core = core.ok_or_else(|| "mail core is unavailable".to_owned())?;
            let parent_path = parent_path?;
            let leaf = name.trim();
            if existing_id.is_none() && owner_account_id >= 0 && leaf.contains('/') {
                return Err(
                    "label names cannot contain '/'; create each nesting level separately"
                        .to_owned(),
                );
            }
            let full_name = if existing_id.is_none()
                && let Some(parent_path) = parent_path
            {
                format!("{}/{leaf}", parent_path.trim_end_matches('/'))
            } else {
                leaf.to_owned()
            };
            let label = runtime_for_save_label.block_on(core.save_label(
                existing_id,
                &full_name,
                color.as_str(),
                if existing_id.is_none() && !global {
                    Some(if owner_account_id >= 0 {
                        i64::from(owner_account_id)
                    } else {
                        selected_account_id.ok_or_else(|| {
                            "select a message before creating an account label".to_owned()
                        })?
                    })
                } else {
                    None
                },
            ))?;
            if existing_id.is_none() && owner_account_id < 0 {
                let thread_id = thread_id.ok_or_else(|| "no message is selected".to_owned())?;
                runtime_for_save_label
                    .block_on(core.perform_target_label(thread_id, label.id, true))?;
            }
            refresh_from_source(
                &app,
                &state_for_save_label,
                &runtime_for_save_label,
                true,
                &[],
            )?;
            Ok(existing_id.is_some())
        })();
        match result {
            Ok(true) => app.set_render_status(UiMessage::plain("Label updated.")),
            Ok(false) if owner_account_id >= 0 => {
                app.set_render_status(UiMessage::plain("Label created."))
            }
            Ok(false) => app.set_render_status(UiMessage::plain("Label created and added.")),
            Err(error) => {
                app.set_render_status(UiMessage::detail("Could not save label: {}", error))
            }
        }
    },
    );

    let app_weak = app.as_weak();
    let state_for_delete_label = Rc::clone(&state);
    let runtime_for_delete_label = Rc::clone(&runtime);
    app.on_delete_mail_label(move |label_id| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let label_id = i64::from(label_id);
        let result = (|| {
            let core = {
                let state = state_for_delete_label.borrow();
                let label = state
                    .labels
                    .iter()
                    .find(|label| label.id == label_id)
                    .ok_or_else(|| "label no longer exists".to_owned())?;
                if label.is_auto {
                    return Err("automatic categories cannot be deleted".to_owned());
                }
                state
                    .core
                    .clone()
                    .ok_or_else(|| "mail core is unavailable".to_owned())?
            };
            runtime_for_delete_label.block_on(core.delete_label(label_id))?;
            {
                let mut state = state_for_delete_label.borrow_mut();
                if state.scope.label_id() == Some(label_id) {
                    state.set_scope(Scope::UNIFIED_INBOX);
                    state.page = 1;
                    state.next_cursor = None;
                    state.selected_id = None;
                    state.preview_closed = false;
                }
            }
            refresh_from_source(
                &app,
                &state_for_delete_label,
                &runtime_for_delete_label,
                true,
                &[],
            )
        })();
        match result {
            Ok(()) => app.set_render_status(UiMessage::plain("Label deleted.")),
            Err(error) => {
                app.set_render_status(UiMessage::detail("Could not delete label: {}", error))
            }
        }
    });

    let app_weak = app.as_weak();
    let state_for_label_search = Rc::clone(&state);
    app.on_search_mail_labels(move |query| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let state = state_for_label_search.borrow();
        let selected = state
            .selected_id
            .and_then(|id| state.messages.iter().find(|message| message.id == id));
        app.set_mail_label_results(ModelRc::new(VecModel::from(make_label_rows(
            &state.labels,
            selected,
            query.as_str(),
        ))));
    });

    let app_weak = app.as_weak();
    let state_for_close_preview = Rc::clone(&state);
    let runtime_for_close_preview = Rc::clone(&runtime);
    app.on_close_preview(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        {
            let mut state = state_for_close_preview.borrow_mut();
            state.selected_id = None;
            state.preview_closed = true;
        }
        if let Err(error) =
            render_current(&app, &state_for_close_preview, &runtime_for_close_preview)
        {
            app.set_render_status(UiMessage::detail("Could not close preview: {}", error));
        }
    });

    let app_weak = app.as_weak();
    let state_for_print = Rc::clone(&state);
    app.on_print_message(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        match print_selected_message(&state_for_print) {
            Ok(()) => app.set_render_status(UiMessage::plain("Opened the system print view.")),
            Err(error) => {
                app.set_render_status(UiMessage::detail("Could not print message: {}", error))
            }
        }
    });

    let app_weak = app.as_weak();
    let state_for_browser = Rc::clone(&state);
    app.on_open_message_in_browser(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        match open_selected_message_in_browser(&state_for_browser) {
            Ok(()) => {
                app.set_render_status(UiMessage::plain("Opened the message in your browser."))
            }
            Err(error) => app.set_render_status(UiMessage::detail(
                "Could not open message in browser: {}",
                error,
            )),
        }
    });

    register_settings_preference_callbacks(&app, &state, &runtime);
    task_cloud_sync::register(&app, &state, &runtime, platform.external_urls.clone());

    let compose_files = Rc::new(RefCell::new(Vec::<ComposeFile>::new()));
    let compose_session = Rc::new(Cell::new(0u64));
    let compose_document = Rc::new(RefCell::new(RichComposeDocument::default()));
    let compose_editor = Rc::new(RefCell::new(LazyComposeEditor::default()));
    spelling::install(&app, Rc::clone(&compose_document), Rc::clone(&compose_editor));
    let compose_contacts = Rc::new(RefCell::new(
        Vec::<rustmail_core::models::Address>::new(),
    ));
    let compose_intent = Rc::new(RefCell::new(ComposeIntent::default()));
    let compose_send_action = Rc::new(Cell::new(None::<i64>));
    let (compose_send_raw_tx, compose_send_rx) = bounded_ui_channel::<ComposeSendUpdate>();
    let compose_send_tx = UiSender::new(
        compose_send_raw_tx,
        UiWake::new(app.as_weak(), |app| app.invoke_drain_compose_send_updates()),
    );
    let compose_templates = Rc::new(RefCell::new(Vec::<Snippet>::new()));
    composer_quote::register(&app, &runtime, &compose_intent, &compose_document, &compose_editor);
    account_mail_preferences::register(
        &app,
        &state,
        &runtime,
        &compose_document,
        &compose_editor,
        &platform.documents,
    );
    user_actions_controller::register(&app, &state, &runtime, &compose_document, &compose_editor);
    filter_rules_controller::register(&app, &state, &runtime);
    apply_compose_files(&app, &compose_files.borrow());
    apply_compose_contacts(&app, &[]);
    apply_email_templates(&app, &[]);

    let app_weak = app.as_weak();
    let state_for_templates = Rc::clone(&state);
    let runtime_for_templates = Rc::clone(&runtime);
    let templates_for_refresh = Rc::clone(&compose_templates);
    app.on_refresh_email_templates(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(core) = state_for_templates.borrow().core.clone() else {
            app.set_compose_notice(UiMessage::plain(
                "Connect an account before managing email templates.",
            ));
            app.set_compose_notice_is_error(true);
            return;
        };
        match runtime_for_templates.block_on(core.list_email_templates()) {
            Ok(templates) => {
                apply_email_templates(&app, &templates);
                *templates_for_refresh.borrow_mut() = templates;
                app.set_compose_notice(UiMessage::EMPTY);
                app.set_compose_notice_is_error(false);
            }
            Err(error) => {
                app.set_compose_notice(UiMessage::detail(
                    "Could not load email templates: {}",
                    error,
                ));
                app.set_compose_notice_is_error(true);
            }
        }
    });

    let app_weak = app.as_weak();
    let state_for_template_save = Rc::clone(&state);
    let runtime_for_template_save = Rc::clone(&runtime);
    let templates_for_save = Rc::clone(&compose_templates);
    app.on_save_email_template(move |id, name, shortcut, subject, body| {
        let Some(app) = app_weak.upgrade() else {
            return false;
        };
        let name = name.trim();
        let subject = subject.trim();
        if name.is_empty() {
            app.set_compose_notice(UiMessage::plain("Enter a template name."));
            app.set_compose_notice_is_error(true);
            return false;
        }
        if subject.is_empty() && body.trim().is_empty() {
            app.set_compose_notice(UiMessage::plain(
                "Add a subject or message to the template.",
            ));
            app.set_compose_notice_is_error(true);
            return false;
        }
        let Some(core) = state_for_template_save.borrow().core.clone() else {
            app.set_compose_notice(UiMessage::plain(
                "Connect an account before managing email templates.",
            ));
            app.set_compose_notice_is_error(true);
            return false;
        };
        let shortcut = shortcut.trim().trim_start_matches('/').trim();
        let result = runtime_for_template_save.block_on(core.save_email_template(
            (id >= 0).then_some(i64::from(id)),
            name.to_owned(),
            (!shortcut.is_empty()).then(|| shortcut.to_owned()),
            (!subject.is_empty()).then(|| subject.to_owned()),
            body.to_string(),
        ));
        match result {
            Ok(saved) => {
                let mut templates = templates_for_save.borrow_mut();
                if let Some(existing) = templates.iter_mut().find(|item| item.id == saved.id) {
                    *existing = saved;
                } else {
                    templates.push(saved);
                }
                templates.sort_by(|left, right| {
                    right
                        .usage_count
                        .cmp(&left.usage_count)
                        .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
                });
                apply_email_templates(&app, &templates);
                app.set_compose_notice(UiMessage::plain("Email template saved."));
                app.set_compose_notice_is_error(false);
                true
            }
            Err(error) => {
                app.set_compose_notice(UiMessage::detail(
                    "Could not save email template: {}",
                    error,
                ));
                app.set_compose_notice_is_error(true);
                false
            }
        }
    });

    let app_weak = app.as_weak();
    let state_for_template_delete = Rc::clone(&state);
    let runtime_for_template_delete = Rc::clone(&runtime);
    let templates_for_delete = Rc::clone(&compose_templates);
    app.on_delete_email_template(move |id| {
        let Some(app) = app_weak.upgrade() else {
            return false;
        };
        let Some(core) = state_for_template_delete.borrow().core.clone() else {
            app.set_compose_notice(UiMessage::plain(
                "Connect an account before managing email templates.",
            ));
            app.set_compose_notice_is_error(true);
            return false;
        };
        match runtime_for_template_delete.block_on(core.delete_email_template(i64::from(id))) {
            Ok(()) => {
                let mut templates = templates_for_delete.borrow_mut();
                templates.retain(|template| template.id != i64::from(id));
                apply_email_templates(&app, &templates);
                app.set_compose_notice(UiMessage::plain("Email template deleted."));
                app.set_compose_notice_is_error(false);
                true
            }
            Err(error) => {
                app.set_compose_notice(UiMessage::detail(
                    "Could not delete email template: {}",
                    error,
                ));
                app.set_compose_notice_is_error(true);
                false
            }
        }
    });

    let app_weak = app.as_weak();
    let state_for_template_use = Rc::clone(&state);
    let runtime_for_template_use = Rc::clone(&runtime);
    let templates_for_use = Rc::clone(&compose_templates);
    let document_for_template_use = Rc::clone(&compose_document);
    let editor_for_template_use = Rc::clone(&compose_editor);
    app.on_use_email_template(move |id| {
        let Some(app) = app_weak.upgrade() else {
            return false;
        };
        let Some(template) = templates_for_use
            .borrow()
            .iter()
            .find(|template| template.id == i64::from(id))
            .cloned()
        else {
            app.set_compose_notice(UiMessage::plain("Email template is no longer available."));
            app.set_compose_notice_is_error(true);
            return false;
        };

        // {{name}}, {{date}} and the other variables, from this message.
        let variables = {
            let recipient = template_variables::first_recipient(app.get_compose_to().as_str());
            let sender_email = app
                .global::<AccountMailPreferences>()
                .get_composer_sender_email()
                .to_string();
            let account_id = i64::from(app.get_compose_account_id());
            let sender_name = state_for_template_use
                .borrow()
                .connected_accounts
                .iter()
                .find(|account| account.id == account_id)
                .and_then(|account| account.display_name.clone());
            template_variables::Variables {
                recipient_name: recipient.as_ref().and_then(|(name, _)| name.clone()),
                recipient_email: recipient.map(|(_, email)| email),
                sender_name,
                sender_email: Some(sender_email).filter(|email| !email.is_empty()),
            }
        };
        let now = Local::now();
        let body_text = template_variables::expand(&template.body_text, &variables, &now);
        if app.get_compose_subject().trim().is_empty()
            && let Some(subject) = template.subject.as_deref()
            && !subject.trim().is_empty()
        {
            app.set_compose_subject(template_variables::expand(subject, &variables, &now).into());
        }
        {
            let mut document = document_for_template_use.borrow_mut();
            let selection = document.insert_text(&body_text);
            apply_rich_compose(
                &app,
                &document,
                selection,
                &mut editor_for_template_use.borrow_mut(),
            );
        }

        let usage_result =
            state_for_template_use.borrow().core.clone().map(|core| {
                runtime_for_template_use.block_on(core.use_email_template(template.id))
            });
        if matches!(usage_result, Some(Ok(()))) {
            let mut templates = templates_for_use.borrow_mut();
            if let Some(used) = templates.iter_mut().find(|item| item.id == template.id) {
                used.usage_count = used.usage_count.saturating_add(1);
            }
            templates.sort_by(|left, right| {
                right
                    .usage_count
                    .cmp(&left.usage_count)
                    .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
            });
            apply_email_templates(&app, &templates);
            app.set_compose_notice(UiMessage::plain("Email template inserted."));
            app.set_compose_notice_is_error(false);
        } else if let Some(Err(error)) = usage_result {
            app.set_compose_notice(UiMessage::detail(
                "Email template inserted, but its usage could not be saved: {}",
                error,
            ));
            app.set_compose_notice_is_error(true);
        } else {
            app.set_compose_notice(UiMessage::plain("Email template inserted."));
            app.set_compose_notice_is_error(false);
        }
        true
    });

    let app_weak = app.as_weak();
    let intent_for_open = Rc::clone(&compose_intent);
    let document_for_open = Rc::clone(&compose_document);
    let editor_for_open = Rc::clone(&compose_editor);
    app.on_open_compose(move || {
        if let Some(app) = app_weak.upgrade() {
            if app.get_compose_open() {
                crate::composer_window::raise();
                return;
            }
            *intent_for_open.borrow_mut() = ComposeIntent::default();
            app.set_compose_mode("new".into());
            app.global::<AccountMailPreferences>()
                .invoke_composer_reset();
            app.global::<AccountMailPreferences>()
                .invoke_composer_account_changed(app.get_compose_account_id());
            app.set_compose_notice(UiMessage::EMPTY);
            app.set_compose_notice_is_error(false);
            app.set_compose_open(true);
            let document = document_for_open.borrow();
            apply_rich_compose(
                &app,
                &document,
                document.selection(),
                &mut editor_for_open.borrow_mut(),
            );
        }
    });

    for follow_up in [false, true] {
        let app_weak = app.as_weak();
        let intent_for_options = Rc::clone(&compose_intent);
        let apply = move |choice: i32| {
            let Some(app) = app_weak.upgrade() else {
                return;
            };
            let options = app.global::<TaskComposeUi>();
            let mut intent = intent_for_options.borrow_mut();
            let Some(task) = intent.task else {
                return;
            };
            let (after, follow) = if follow_up {
                (options.get_after(), choice.clamp(0, 3))
            } else {
                (choice.clamp(0, 2), options.get_follow_up())
            };
            options.set_after(after);
            options.set_follow_up(follow);
            options.set_follow_up_date(TaskSend::follow_up_date_label(follow).into());
            intent.task = Some(TaskSend {
                follow_up_event: task.follow_up_event,
                ..TaskSend::from_choices(task.task_id, after, follow)
            });
        };
        let options = app.global::<TaskComposeUi>();
        if follow_up {
            options.on_choose_follow_up(apply);
        } else {
            options.on_choose_after(apply);
        }
    }

    {
        let app_weak = app.as_weak();
        app.global::<TaskComposeUi>().on_choose_tick(move |id| {
            let Some(app) = app_weak.upgrade() else {
                return;
            };
            let options = app.global::<TaskComposeUi>();
            let menu = options.get_checklist_menu();
            match menu.iter().find(|entry| entry.id == id) {
                Some(entry) => {
                    options.set_tick_item(id.parse().unwrap_or(-1));
                    options.set_tick_name(entry.title);
                }
                None => {
                    options.set_tick_item(-1);
                    options.set_tick_name("".into());
                }
            }
        });
    }

    {
        let app_weak = app.as_weak();
        app.global::<TaskComposeUi>().on_choose_calendar(move |id| {
            let Some(app) = app_weak.upgrade() else {
                return;
            };
            let options = app.global::<TaskComposeUi>();
            let menu = options.get_calendar_menu();
            if let Some(entry) = menu.iter().find(|entry| entry.id == id) {
                options.set_calendar_id(id);
                options.set_calendar_name(entry.title);
            }
        });
    }

    let app_weak = app.as_weak();
    let intent_for_task = Rc::clone(&compose_intent);
    let document_for_task = Rc::clone(&compose_document);
    let editor_for_task = Rc::clone(&compose_editor);
    app.global::<TasksUi>().on_email_task(move |task_id, title| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if app.get_compose_open() {
            // A message is already open. When it is a task mail docked on a page
            // that is not on screen, bring it back instead of doing nothing.
            crate::composer_window::raise();
            let options = app.global::<TaskComposeUi>();
            if options.get_active() && options.get_docked() {
                if options.get_docked_task() == task_id {
                    TaskSend::dock(&app, i64::from(task_id), title.as_str());
                } else {
                    options.set_docked(false);
                }
            }
            return;
        }
        *intent_for_task.borrow_mut() = ComposeIntent {
            task: Some(TaskSend::from_choices(
                i64::from(task_id),
                0,
                app.global::<TaskSettingsUi>().get_follow_up(),
            )),
            ..ComposeIntent::default()
        };
        app.set_compose_mode("new".into());
        app.set_compose_subject(title.clone());
        app.global::<AccountMailPreferences>()
            .invoke_composer_reset();
        app.global::<AccountMailPreferences>()
            .invoke_composer_account_changed(app.get_compose_account_id());
        let options = app.global::<TaskComposeUi>();
        options.set_after(0);
        let follow_up = app.global::<TaskSettingsUi>().get_follow_up();
        options.set_follow_up(follow_up);
        options.set_follow_up_date(TaskSend::follow_up_date_label(follow_up).into());
        options.set_active(true);
        options.set_follow_up_event(false);
        TaskSend::offer_checklist(&app, i64::from(task_id));
        TaskSend::dock(&app, i64::from(task_id), title.as_str());
        app.set_compose_notice_is_error(false);
        app.set_compose_open(true);
        let document = document_for_task.borrow();
        apply_rich_compose(
            &app,
            &document,
            document.selection(),
            &mut editor_for_task.borrow_mut(),
        );
    });

    let app_weak = app.as_weak();
    let state_for_message_compose = Rc::clone(&state);
    let runtime_for_message_compose = Rc::clone(&runtime);
    let files_for_message_compose = Rc::clone(&compose_files);
    let session_for_message_compose = Rc::clone(&compose_session);
    let document_for_message_compose = Rc::clone(&compose_document);
    let editor_for_message_compose = Rc::clone(&compose_editor);
    let contacts_for_message_compose = Rc::clone(&compose_contacts);
    let intent_for_message_compose = Rc::clone(&compose_intent);
    app.on_compose_message_action(move |action| {
        // Taken first, so it never waits for a later, unrelated action.
        let window_target = message_window::take_target();
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        // With the composer in its own window the main one stays usable, and a
        // reply must not write over what is being written there.
        // Saving or reading the original does not touch the composer.
        let reads_only = matches!(
            action.as_str(),
            "save_eml" | "view_original" | "create_filter" | "add_contact" | "redirect"
        );
        if !reads_only && app.get_compose_open() && app.global::<ComposerWindowUi>().get_detached() {
            state_for_message_compose.borrow_mut().pending_reply_task = None;
            composer_window::keep_writing(&app);
            return;
        }
        // Set by "Reply from task": the sent reply is linked to that task.
        let reply_task = state_for_message_compose.borrow_mut().pending_reply_task.take();
        let (core, row, conversation_message_id) = {
            let state = state_for_message_compose.borrow();
            let row = state
                .selected_id
                .and_then(|id| state.messages.iter().find(|message| message.id == id))
                .cloned();
            let conversation_message_id = row.as_ref().and_then(|row| {
                (state.conversation_owner_id == Some(row.id))
                    .then(|| {
                        state
                            .conversation_messages
                            .get(state.conversation_selected_index)
                            .map(|message| i64::from(message.id))
                    })
                    .flatten()
            });
            match window_target {
                Some((row, message)) => (state.core.clone(), Some(row), message),
                None => (state.core.clone(), row, conversation_message_id),
            }
        };
        let Some(core) = core else {
            app.set_render_status(UiMessage::plain(
                "Connect an account before replying or forwarding.",
            ));
            return;
        };
        let Some(row) = row else {
            app.set_render_status(UiMessage::plain("Choose a message first."));
            return;
        };

        if action.as_str() == "edit_draft" {
            if row.folder != "Drafts" && row.label != "DRAFT" {
                app.set_render_status(UiMessage::plain("Only drafts can be reopened for editing."));
                return;
            }
            let draft = match runtime_for_message_compose.block_on(core.load_draft(&row)) {
                Ok(draft) => draft,
                Err(error) => {
                    app.set_render_status(UiMessage::detail("Could not open draft: {}", error));
                    return;
                }
            };
            let Ok(account_id) = i32::try_from(draft.account_id) else {
                app.set_render_status(UiMessage::plain(
                    "Could not open draft: invalid account identifier",
                ));
                return;
            };
            let account_label = state_for_message_compose
                .borrow()
                .connected_accounts
                .iter()
                .find(|account| account.id == draft.account_id)
                .map(|account| {
                    let name = account
                        .display_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|name| !name.is_empty());
                    match name {
                        Some(name) if name != account.email => {
                            format!("{name}  <{}>", account.email)
                        }
                        _ => account.email.clone(),
                    }
                })
                .unwrap_or_else(|| {
                    translated(&app, &UiMessage::plain("Connected account")).to_string()
                });

            let draft_sender_email = draft
                .from
                .as_ref()
                .map(|address| address.email.clone())
                .unwrap_or_default();
            clear_compose(
                &app,
                &files_for_message_compose,
                &session_for_message_compose,
                &document_for_message_compose,
                &editor_for_message_compose,
                &contacts_for_message_compose,
            );
            app.set_compose_account_id(account_id);
            app.set_compose_from_label(account_label.into());
            app.set_compose_to(compose_addresses(&draft.to).into());
            app.set_compose_cc(compose_addresses(&draft.cc).into());
            app.set_compose_bcc(compose_addresses(&draft.bcc).into());
            app.set_compose_subject(draft.subject.clone().into());

            let loaded_files = draft
                .attachments
                .iter()
                .map(|attachment| {
                    let path = PathBuf::from(&attachment.file_path);
                    let size = std::fs::metadata(&path)
                        .map(|metadata| {
                            rustmail_core::vault::file_len(&path, metadata.len())
                        })
                        .unwrap_or_default();
                    ComposeFile {
                        path,
                        filename: attachment.filename.clone(),
                        size,
                        _import: None,
                    }
                })
                .collect::<Vec<_>>();
            *files_for_message_compose.borrow_mut() = loaded_files;
            apply_compose_files(&app, &files_for_message_compose.borrow());

            let reopened_quote;
            {
                let mut document = document_for_message_compose.borrow_mut();
                let cursor = i32::try_from(draft.body_text.len()).unwrap_or(i32::MAX);
                // The draft's formatting comes back when its HTML is what the
                // composer writes and says the same words as the saved text.
                // A saved reply is opened as what was typed plus the original
                // under the editor, as it was written.
                let split = draft.body_html.as_deref().and_then(|html| {
                    let (typed_html, mut quote) =
                        compose_controller::split_quoted_draft(html, &draft.body_text)?;
                    let mut candidate = RichComposeDocument::default();
                    let typed_text = if typed_html.is_empty() {
                        String::new()
                    } else {
                        candidate.load_html(&typed_html)?;
                        rich_compose::plain_text_of(candidate.text())
                    };
                    quote.text = compose_controller::reply_quote_text(
                        &draft.body_text,
                        &typed_text,
                        &quote.attribution,
                    )?;
                    let end = i32::try_from(candidate.text().len()).unwrap_or(i32::MAX);
                    let selection = candidate.update_selection(end, end);
                    Some((candidate, selection, quote))
                });
                reopened_quote = split.as_ref().map(|(_, _, quote)| quote.clone());
                let reopened = split.map(|(candidate, selection, _)| (candidate, selection)).or_else(|| draft.body_html.as_deref().and_then(|html| {
                    let mut candidate = RichComposeDocument::default();
                    let selection = candidate.load_html(html)?;
                    let same_words = rich_compose::plain_text_of(candidate.text())
                        .trim_end()
                        == draft.body_text.trim_end();
                    same_words.then_some((candidate, selection))
                }));
                let selection = match reopened {
                    Some((candidate, selection)) => {
                        *document = candidate;
                        selection
                    }
                    None => document.synchronize(&draft.body_text, cursor, cursor),
                };
                editor_for_message_compose.borrow_mut().reset();
                apply_rich_compose(
                    &app,
                    &document,
                    selection,
                    &mut editor_for_message_compose.borrow_mut(),
                );
            }
            *intent_for_message_compose.borrow_mut() = ComposeIntent {
                mode: draft.mode,
                in_reply_to_message_id: draft.in_reply_to_message_id,
                draft_id: draft.draft_id,
                task: None,
                quote: reopened_quote.clone(),
                removed_quote: None,
            };
            match reopened_quote.as_ref() {
                Some(quote) => composer_quote::show(&app, quote),
                None => composer_quote::clear(&app),
            }
            app.set_compose_mode("draft".into());
            // The importance the writer chose is part of the draft.
            let saved_importance = match draft.draft_id {
                Some(id) => runtime_for_message_compose.block_on(core.draft_importance(id)),
                None => Default::default(),
            };
            app.global::<ComposeScheduleUi>().set_importance(
                match saved_importance {
                    rustmail_core::mime::MailImportance::High => "high",
                    rustmail_core::mime::MailImportance::Low => "low",
                    rustmail_core::mime::MailImportance::Normal => "",
                }
                .into(),
            );
            app.global::<AccountMailPreferences>()
                .invoke_composer_reset();
            app.global::<AccountMailPreferences>()
                .set_composer_sender_email(draft_sender_email.into());
            app.global::<AccountMailPreferences>()
                .invoke_composer_account_changed(account_id);
            app.set_compose_open(true);
            return;
        }

        if matches!(action.as_str(), "create_filter" | "add_contact" | "redirect") {
            let source = runtime_for_message_compose
                .block_on(core.load_compose_source(&row, conversation_message_id));
            let source = match source {
                Ok(source) if !source.from.email.trim().is_empty() => source,
                Ok(_) => {
                    app.set_render_status(UiMessage::plain("This message has no sender address."));
                    return;
                }
                Err(error) => {
                    app.set_render_status(UiMessage::detail(
                        "Could not read the message: {}",
                        error,
                    ));
                    return;
                }
            };
            if action.as_str() == "redirect" {
                let Ok(message_id) = i32::try_from(source.message_id) else {
                    return;
                };
                let ui = app.global::<RedirectUi>();
                ui.set_message_id(message_id);
                ui.set_subject(source.subject.into());
                ui.set_address("".into());
                ui.set_status("".into());
                ui.set_open(true);
                return;
            }
            if action.as_str() == "create_filter" {
                filter_rules_controller::new_rule_for_sender(&app, &source.from);
                return;
            }
            match runtime_for_message_compose
                .block_on(core.add_sender_contact(&source.from, source.account_id))
            {
                Ok(true) => app.set_sync_status(UiMessage::detail(
                    "Added {} to contacts.",
                    source.from.email,
                )),
                Ok(false) => app.set_sync_status(UiMessage::detail(
                    "{} is already in contacts.",
                    source.from.email,
                )),
                Err(error) => app.set_render_status(UiMessage::detail(
                    "Could not add the contact: {}",
                    error,
                )),
            }
            return;
        }

        let source = match runtime_for_message_compose
            .block_on(core.load_compose_source(&row, conversation_message_id))
        {
            Ok(source) => source,
            Err(error) => {
                app.set_render_status(UiMessage::detail("Could not open composer: {}", error));
                return;
            }
        };
        let account_name = state_for_message_compose
            .borrow()
            .connected_accounts
            .iter()
            .find(|account| account.id == source.account_id)
            .map(|account| {
                account
                    .display_name
                    .clone()
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or_else(|| account.email.clone())
            });
        if reads_only {
            let original =
                runtime_for_message_compose.block_on(core.forwardable_original(source.message_id));
            match original {
                Ok(bytes) if action == "view_original" => message_window::show_original(
                    &source.subject,
                    rustmail_core::message_window::original_text(&bytes),
                ),
                Ok(bytes) => save_original(&app, &source.subject, bytes),
                Err(error) => app.set_render_status(UiMessage::detail(
                    "Could not read the original message: {}",
                    error,
                )),
            }
            return;
        }
        // "Reply to list" is a reply addressed to the list alone.
        let list_address = if action.as_str() == "reply_list" {
            let found = runtime_for_message_compose
                .block_on(core.forwardable_original(source.message_id))
                .map(|bytes| rustmail_core::message_window::list_post_address(&bytes));
            match found {
                Ok(Some(address)) => Some(address),
                Ok(None) => {
                    app.set_render_status(UiMessage::plain(
                        "This message does not give a mailing list address.",
                    ));
                    return;
                }
                Err(error) => {
                    app.set_render_status(UiMessage::detail(
                        "Could not read the original message: {}",
                        error,
                    ));
                    return;
                }
            }
        } else {
            None
        };
        let action: slint::SharedString = if list_address.is_some() {
            "reply".into()
        } else {
            action
        };
        let as_new = action.as_str() == "edit_as_new";
        // "Forward as attachment" is a forward whose body is left empty and
        // whose attachment is the original message.
        let as_attachment = action.as_str() == "forward_attachment";
        let action: slint::SharedString = if as_attachment { "forward".into() } else { action };
        let original = if as_attachment {
            match runtime_for_message_compose.block_on(core.forwardable_original(source.message_id)) {
                Ok(bytes) => Some(bytes),
                Err(error) => {
                    app.set_render_status(UiMessage::detail(
                        "Could not forward as attachment: {}",
                        error,
                    ));
                    return;
                }
            }
        } else {
            None
        };
        // The reader knows a lone message by its row id and one of a
        // conversation by its message id.
        let shown_id = conversation_message_id.unwrap_or_else(|| i64::from(row.id));
        let prepared = if action == "supersede" {
            runtime_for_message_compose
                .block_on(core.file_core().news_supersede_source(source.message_id))
                .map(compose_controller::prepare_supersede)
                .map_err(|error| error.to_string())
                .map(|mut prepared| {
                    prepared.intent.in_reply_to_message_id = Some(source.message_id);
                    prepared
                })
        } else if as_new {
            Ok(compose_controller::prepare_edit_as_new(&source))
        } else {
            prepare_message_compose(
                &source,
                action.as_str(),
                highlighted_to_quote(&app, shown_id).as_str(),
            )
            .map_err(|error| error.to_string())
        };
        let mut prepared = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                app.set_render_status(UiMessage::detail("Could not open composer: {}", error));
                return;
            }
        };
        // On a news account a reply is posted to the article's groups, unless
        // the author asked for mail.
        if matches!(action.as_str(), "reply" | "reply_all") {
            match runtime_for_message_compose
                .block_on(core.file_core().news_reply_groups(source.message_id))
            {
                Ok(Some(groups)) => {
                    prepared.to = groups
                        .iter()
                        .map(|group| format!("{group}@news"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    prepared.cc = String::new();
                }
                Ok(None) => {}
                Err(error) => tracing::warn!(%error, "newsgroups of the reply not read"),
            }
        }
        if let Some(address) = list_address {
            prepared.to = address;
            prepared.cc = String::new();
        }
        if as_attachment {
            prepared.body = String::new();
            // The original travels as the attached file, not as a quote.
            prepared.intent.quote = None;
        }
        let Ok(account_id) = i32::try_from(prepared.account_id) else {
            app.set_render_status(UiMessage::plain(
                "Could not open composer: invalid account identifier",
            ));
            return;
        };
        let prepared_sender_email = prepared.sender_email.clone();

        clear_compose(
            &app,
            &files_for_message_compose,
            &session_for_message_compose,
            &document_for_message_compose,
            &editor_for_message_compose,
            &contacts_for_message_compose,
        );
        app.set_compose_account_id(account_id);
        let display_name = account_name.unwrap_or_else(|| source.account_email.clone());
        app.set_compose_from_label(if display_name == source.account_email {
            source.account_email.clone().into()
        } else {
            format!("{display_name}  <{}>", source.account_email).into()
        });
        if let Some(bytes) = original {
            match forwarded_message_file(&bytes, &source.subject) {
                Ok(file) => {
                    files_for_message_compose.borrow_mut().push(file);
                    apply_compose_files(&app, &files_for_message_compose.borrow());
                }
                Err(error) => app.set_compose_notice(UiMessage::detail(
                    "Could not attach the original message: {}",
                    error,
                )),
            }
        }
        app.set_compose_to(prepared.to.into());
        app.set_compose_cc(prepared.cc.into());
        app.set_compose_bcc("".into());
        app.set_compose_subject(prepared.subject.into());
        {
            let mut document = document_for_message_compose.borrow_mut();
            // A reply's original is held under the editor, not in its text.
            let editor_body = if prepared.intent.quote.is_some() {
                ""
            } else {
                prepared.body.as_str()
            };
            let mut selection = document.synchronize(editor_body, 0, 0);
            // A message written again keeps the formatting the editor knows.
            if as_new
                && let Some(html) = source.html_body.as_deref()
                && let Some(formatted) =
                    document.load_html(&rustmail_core::mime::quotable_html(html))
            {
                selection = formatted;
            }
            editor_for_message_compose.borrow_mut().reset();
            apply_rich_compose(
                &app,
                &document,
                selection,
                &mut editor_for_message_compose.borrow_mut(),
            );
        }
        match prepared.intent.quote.as_ref() {
            Some(quote) => composer_quote::show(&app, quote),
            None => composer_quote::clear(&app),
        }
        // A forward brings along the files of the message it forwards.
        if (prepared.intent.mode == "forward" && !as_attachment) || as_new {
            let ids = compose_controller::attachments_to_forward(&source.attachments);
            if !ids.is_empty() {
                let core = core.file_core();
                let handle = runtime_for_message_compose.handle().clone();
                let files = Rc::clone(&files_for_message_compose);
                let session = Rc::clone(&session_for_message_compose);
                let opened = session.get();
                let weak = app.as_weak();
                let _ = slint::spawn_local(async move {
                    let wanted = ids.len();
                    let fetched = handle
                        .spawn(async move {
                            let mut paths = Vec::new();
                            for id in ids {
                                if let Ok(path) = core.get_attachment(id).await {
                                    paths.push(PathBuf::from(path));
                                }
                            }
                            paths
                        })
                        .await
                        .unwrap_or_default();
                    let Some(app) = weak.upgrade() else {
                        return;
                    };
                    // The composer was closed or replaced while they came.
                    if session.get() != opened {
                        return;
                    }
                    let fetched_count = fetched.len();
                    let mut compose_files = files.borrow_mut();
                    let (added, skipped) = compose_controller::admit_compose_files(
                        &mut compose_files,
                        fetched.into_iter().map(|path| (path, None)).collect(),
                    );
                    apply_compose_files(&app, &compose_files);
                    if added > 0 || skipped > 0 {
                        compose_controller::announce_added_files(&app, added, skipped);
                    }
                    if fetched_count < wanted {
                        app.set_compose_notice(UiMessage::plain(
                            "Some attachments of the original message could not be added.",
                        ));
                        app.set_compose_notice_is_error(true);
                    }
                });
            }
        }
        *intent_for_message_compose.borrow_mut() = prepared.intent;
        if let Some(task_id) = reply_task {
            let follow_up = app.global::<TaskSettingsUi>().get_follow_up();
            intent_for_message_compose.borrow_mut().task =
                Some(TaskSend::from_choices(task_id, 0, follow_up));
            let options = app.global::<TaskComposeUi>();
            options.set_after(0);
            options.set_follow_up(follow_up);
            options.set_follow_up_date(TaskSend::follow_up_date_label(follow_up).into());
            options.set_active(true);
            options.set_follow_up_event(false);
            let title = app.global::<TasksUi>().get_detail().title;
            TaskSend::offer_checklist(&app, task_id);
            TaskSend::dock(&app, task_id, title.as_str());
        }
        app.set_compose_mode(if as_new { "new".into() } else { action });
        app.global::<AccountMailPreferences>()
            .invoke_composer_reset();
        app.global::<AccountMailPreferences>()
            .set_composer_sender_email(prepared_sender_email.into());
        app.global::<AccountMailPreferences>()
            .invoke_composer_account_changed(account_id);
        app.set_compose_open(true);
    });

    compose_security::register(
        &app,
        compose_security::Context::new(
            Rc::clone(&state),
            Rc::clone(&runtime),
            Rc::clone(&compose_files),
            Rc::clone(&compose_intent),
        ),
    );
    let autosave = Rc::new(compose_autosave::Autosave {
        app: app.as_weak(),
        state: Rc::clone(&state),
        runtime: Rc::clone(&runtime),
        files: Rc::clone(&compose_files),
        document: Rc::clone(&compose_document),
        intent: Rc::clone(&compose_intent),
        session: Rc::clone(&compose_session),
        sending: Rc::clone(&compose_send_action),
        pace: Default::default(),
        copy: Default::default(),
    });
    let _autosave_timer = autosave.watch();
    let app_weak = app.as_weak();
    let files_for_close = Rc::clone(&compose_files);
    let session_for_close = Rc::clone(&compose_session);
    let document_for_close = Rc::clone(&compose_document);
    let editor_for_close = Rc::clone(&compose_editor);
    let contacts_for_close = Rc::clone(&compose_contacts);
    let intent_for_close = Rc::clone(&compose_intent);
    let send_action_for_close = Rc::clone(&compose_send_action);
    let autosave_for_close = Rc::clone(&autosave);
    app.on_close_compose(move || {
        if let Some(app) = app_weak.upgrade() {
            if send_action_for_close.get().is_some() {
                return;
            }
            autosave_for_close.drop_copy();
            clear_compose(
                &app,
                &files_for_close,
                &session_for_close,
                &document_for_close,
                &editor_for_close,
                &contacts_for_close,
            );
            *intent_for_close.borrow_mut() = ComposeIntent::default();
        }
    });

    let app_weak = app.as_weak();
    let files_for_picker = Rc::clone(&compose_files);
    let session_for_picker = Rc::clone(&compose_session);
    let documents_for_picker = platform.documents.clone();
    let runtime_for_picker = Rc::clone(&runtime);
    let picking_for_picker = Rc::new(Cell::new(false));
    app.on_pick_compose_attachments(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if picking_for_picker.replace(true) {
            return;
        }
        let dialog = documents::DocumentDialog::titled(translated(
            &app,
            &UiMessage::plain("Attach files to this email"),
        ));
        let request = documents_for_picker.import_many(MAX_COMPOSE_ATTACHMENT_FILES, dialog);
        let app_weak = app.as_weak();
        let files = Rc::clone(&files_for_picker);
        let session = Rc::clone(&session_for_picker);
        let picked_in = session.get();
        let picking = Rc::clone(&picking_for_picker);
        documents::run_request(&runtime_for_picker, request, move |imported| {
            picking.set(false);
            let Some(app) = app_weak.upgrade() else {
                return;
            };
            // The composer was sent, discarded or replaced while the picker
            // was open; dropping the documents releases their copies.
            if session.get() != picked_in {
                return;
            }
            let documents = match imported {
                Ok(documents) => documents,
                Err(error) => {
                    tracing::warn!(%error, "compose attachment picker failed");
                    app.set_compose_notice(UiMessage::detail(
                        "Could not add attachments: {}",
                        error,
                    ));
                    app.set_compose_notice_is_error(true);
                    return;
                }
            };
            if documents.is_empty() {
                return;
            }
            let mut compose_files = files.borrow_mut();
            let (added, skipped) = compose_controller::admit_compose_files(
                &mut compose_files,
                documents
                    .into_iter()
                    .map(|document| (document.path().to_path_buf(), Some(Rc::new(document))))
                    .collect(),
            );
            apply_compose_files(&app, &compose_files);
            compose_controller::announce_added_files(&app, added, skipped);
        });
    });

    // "Insert picture…": a PNG, JPEG, GIF or WebP file goes into the text at
    // the caret (the editor shows its label; the message carries the picture).
    let app_weak = app.as_weak();
    let documents_for_picture = platform.documents.clone();
    let runtime_for_picture = Rc::clone(&runtime);
    let document_for_picture = Rc::clone(&compose_document);
    let editor_for_picture = Rc::clone(&compose_editor);
    let session_for_picture = Rc::clone(&compose_session);
    let picking_picture = Rc::new(Cell::new(false));
    app.global::<ComposeMode>().on_insert_picture(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if picking_picture.replace(true) {
            return;
        }
        let dialog = documents::DocumentDialog {
            title: translated(&app, &UiMessage::plain("Choose a picture to put in the message")).to_string(),
            filter: Some(("Pictures".to_owned(), &["png", "jpg", "jpeg", "gif", "webp"])),
        };
        let request = documents_for_picture.import_with(dialog);
        let app_weak = app.as_weak();
        let document = Rc::clone(&document_for_picture);
        let editor = Rc::clone(&editor_for_picture);
        let session = Rc::clone(&session_for_picture);
        let picked_in = session.get();
        let picking = Rc::clone(&picking_picture);
        documents::run_request(&runtime_for_picture, request, move |imported| {
            picking.set(false);
            let Some(app) = app_weak.upgrade() else {
                return;
            };
            if session.get() != picked_in {
                return;
            }
            let notice = |message: UiMessage| {
                app.set_compose_notice(message);
                app.set_compose_notice_is_error(true);
            };
            let picked = match imported {
                Ok(Some(picked)) => picked,
                Ok(None) => return,
                Err(error) => {
                    notice(UiMessage::detail("Could not add the picture: {}", error));
                    return;
                }
            };
            let name = picked
                .path()
                .file_stem()
                .and_then(|name| name.to_str())
                .unwrap_or("picture")
                .to_owned();
            let bytes = {
                use std::io::Read;
                let mut bytes = Vec::new();
                std::fs::File::open(picked.path())
                    .and_then(|file| {
                        file.take(rich_compose::MAX_INLINE_IMAGE_BYTES as u64 + 1)
                            .read_to_end(&mut bytes)
                    })
                    .map(|_| bytes)
            };
            let bytes = match bytes {
                Ok(bytes) => bytes,
                Err(error) => {
                    notice(UiMessage::detail("Could not add the picture: {}", error));
                    return;
                }
            };
            let mut document = document.borrow_mut();
            match document.insert_image(&name, bytes) {
                Ok(selection) => {
                    apply_rich_compose(&app, &document, selection, &mut editor.borrow_mut())
                }
                Err(rich_compose::InlineImageError::NotAPicture) => notice(UiMessage::plain(
                    "That file is not a PNG, JPEG, GIF or WebP picture.",
                )),
                Err(rich_compose::InlineImageError::TooLarge) => {
                    notice(UiMessage::plain("The picture is larger than 2 MB."))
                }
                Err(rich_compose::InlineImageError::TooMany) => {
                    notice(UiMessage::plain("A message can hold up to 10 pictures."))
                }
            }
        });
    });

    // Files dropped on the window while the composer is open are attached the
    // same way (the window event hook collects them and calls this once).
    let app_weak = app.as_weak();
    let files_for_drop = Rc::clone(&compose_files);
    app.on_drop_compose_attachments(move |paths| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if !app.get_compose_open() {
            return;
        }
        let items: Vec<_> = paths
            .split('\n')
            .filter(|path| !path.is_empty())
            .map(|path| (PathBuf::from(path), None))
            .collect();
        let mut compose_files = files_for_drop.borrow_mut();
        let (added, skipped) = compose_controller::admit_compose_files(&mut compose_files, items);
        apply_compose_files(&app, &compose_files);
        compose_controller::announce_added_files(&app, added, skipped);
    });

    // The same with Shift held: a PNG, JPEG, GIF or WebP picture goes into the
    // text at the caret (like "Insert picture…"); anything else, and every
    // file when the message is plain text, is attached.
    let app_weak = app.as_weak();
    let files_for_pictures = Rc::clone(&compose_files);
    let document_for_pictures = Rc::clone(&compose_document);
    let editor_for_pictures = Rc::clone(&compose_editor);
    app.on_drop_compose_pictures(move |paths| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if !app.get_compose_open() {
            return;
        }
        let plain = app.global::<ComposeMode>().get_plain();
        let mut to_attach: Vec<(PathBuf, Option<Rc<documents::ImportedDocument>>)> = Vec::new();
        let mut put_in = 0usize;
        let mut notice: Option<UiMessage> = None;
        for path in paths.split('\n').filter(|path| !path.is_empty()) {
            let path = PathBuf::from(path);
            if plain {
                to_attach.push((path, None));
                continue;
            }
            let bytes = {
                use std::io::Read;
                let mut bytes = Vec::new();
                std::fs::File::open(&path)
                    .and_then(|file| {
                        file.take(rich_compose::MAX_INLINE_IMAGE_BYTES as u64 + 1)
                            .read_to_end(&mut bytes)
                    })
                    .map(|_| bytes)
            };
            let name = path
                .file_stem()
                .and_then(|name| name.to_str())
                .unwrap_or("picture")
                .to_owned();
            let mut document = document_for_pictures.borrow_mut();
            match bytes.map(|bytes| document.insert_image(&name, bytes)) {
                Ok(Ok(selection)) => {
                    apply_rich_compose(&app, &document, selection, &mut editor_for_pictures.borrow_mut());
                    put_in += 1;
                }
                Ok(Err(rich_compose::InlineImageError::TooMany)) => {
                    notice = Some(UiMessage::plain("A message can hold up to 10 pictures."));
                    to_attach.push((path, None));
                }
                // Not a picture, or too large for the text: a file to attach.
                _ => to_attach.push((path, None)),
            }
        }
        if !to_attach.is_empty() {
            let mut compose_files = files_for_pictures.borrow_mut();
            let (added, skipped) = compose_controller::admit_compose_files(&mut compose_files, to_attach);
            apply_compose_files(&app, &compose_files);
            compose_controller::announce_added_files(&app, added, skipped);
        }
        if let Some(message) = notice {
            app.set_compose_notice(message);
            app.set_compose_notice_is_error(true);
        } else if put_in > 0 {
            app.set_compose_notice(UiMessage::EMPTY);
            app.set_compose_notice_is_error(false);
        }
    });

    share_links::register(&app, &state, &runtime, &compose_document, &compose_editor);

    let app_weak = app.as_weak();
    let files_for_remove = Rc::clone(&compose_files);
    app.on_remove_compose_attachment(move |index| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Ok(index) = usize::try_from(index) else {
            return;
        };
        let mut files = files_for_remove.borrow_mut();
        if index < files.len() {
            files.remove(index);
            apply_compose_files(&app, &files);
            app.set_compose_notice(UiMessage::plain("Attachment removed."));
            app.set_compose_notice_is_error(false);
        }
    });

    let app_weak = app.as_weak();
    let document_for_edit = Rc::clone(&compose_document);
    let editor_for_edit = Rc::clone(&compose_editor);
    app.on_edit_compose_body(move |body, anchor, cursor, key_text| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let mut document = document_for_edit.borrow_mut();
        let selection =
            document.synchronize_key_edit(body.as_str(), anchor, cursor, key_text.as_str());
        apply_rich_compose(
            &app,
            &document,
            selection,
            &mut editor_for_edit.borrow_mut(),
        );
    });

    let app_weak = app.as_weak();
    let document_for_selection = Rc::clone(&compose_document);
    let editor_for_selection = Rc::clone(&compose_editor);
    app.on_update_compose_selection(move |body, anchor, cursor| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let mut document = document_for_selection.borrow_mut();
        // Slint emits the new caret position before `edited`. The document
        // still has the old text at that point, so wait for the edit callback
        // to update both text and selection together.
        if body.as_str() != document.text() {
            return;
        }
        let selection = document.update_selection(anchor, cursor);
        apply_rich_compose_state(&app, &document, selection);
        apply_compose_editor_surface(
            &app,
            &document,
            selection,
            &mut editor_for_selection.borrow_mut(),
        );
    });

    let app_weak = app.as_weak();
    let document_for_format = Rc::clone(&compose_document);
    let editor_for_format = Rc::clone(&compose_editor);
    app.on_format_compose(move |kind, body, anchor, cursor| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        // Plain text has no formatting to apply, also from the keyboard.
        if app.global::<ComposeMode>().get_plain() {
            return;
        }
        let mut document = document_for_format.borrow_mut();
        let selection = document.format(kind.as_str(), body.as_str(), anchor, cursor);
        apply_rich_compose(
            &app,
            &document,
            selection,
            &mut editor_for_format.borrow_mut(),
        );
    });

    let app_weak = app.as_weak();
    let document_for_link = Rc::clone(&compose_document);
    let editor_for_link = Rc::clone(&compose_editor);
    app.on_link_compose(move |url, body, anchor, cursor| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let mut document = document_for_link.borrow_mut();
        let selection = document.set_link(url.as_str(), body.as_str(), anchor, cursor);
        apply_rich_compose(
            &app,
            &document,
            selection,
            &mut editor_for_link.borrow_mut(),
        );
    });

    let app_weak = app.as_weak();
    let document_for_history = Rc::clone(&compose_document);
    let editor_for_history = Rc::clone(&compose_editor);
    app.on_compose_history(move |direction| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let mut document = document_for_history.borrow_mut();
        if let Some(selection) = document.history(direction.as_str()) {
            apply_rich_compose(
                &app,
                &document,
                selection,
                &mut editor_for_history.borrow_mut(),
            );
        }
    });

    let app_weak = app.as_weak();
    let document_for_editor_pointer = Rc::clone(&compose_document);
    let editor_for_pointer = Rc::clone(&compose_editor);
    app.on_compose_editor_pointer_event(move |x, y, kind, _control, shift, _alt, _meta| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let width = app.get_compose_editor_width().max(1.0);
        let scale_factor = app.window().scale_factor();
        let style = compose_editor_style(&app);
        let preedit_text = app.get_compose_editor_preedit_text();
        let next_selection = {
            let document = document_for_editor_pointer.borrow();
            editor_for_pointer.borrow_mut().handle_pointer(
                &document,
                document.selection(),
                width,
                scale_factor,
                style,
                preedit_text.as_str(),
                x,
                y,
                kind.as_str(),
                shift,
            )
        };
        let Some(next_selection) = next_selection else {
            return;
        };
        let mut document = document_for_editor_pointer.borrow_mut();
        let selection = document.update_selection(next_selection.start, next_selection.end);
        apply_rich_compose_state(&app, &document, selection);
        apply_compose_editor_surface(
            &app,
            &document,
            selection,
            &mut editor_for_pointer.borrow_mut(),
        );
    });

    let app_weak = app.as_weak();
    let document_for_editor_key = Rc::clone(&compose_document);
    let editor_for_key = Rc::clone(&compose_editor);
    app.on_compose_editor_key_event(move |key, control, shift, alt, meta| {
        let Some(app) = app_weak.upgrade() else {
            return false;
        };
        let width = app.get_compose_editor_width().max(1.0);
        let scale_factor = app.window().scale_factor();
        let style = compose_editor_style(&app);
        let preedit_text = app.get_compose_editor_preedit_text();
        let next_selection = {
            let document = document_for_editor_key.borrow();
            editor_for_key.borrow_mut().handle_navigation(
                &document,
                document.selection(),
                width,
                scale_factor,
                style,
                preedit_text.as_str(),
                key.as_str(),
                control,
                shift,
                alt,
                meta,
            )
        };
        let Some(next_selection) = next_selection else {
            return false;
        };
        let mut document = document_for_editor_key.borrow_mut();
        let selection = document.update_selection(next_selection.start, next_selection.end);
        apply_rich_compose_state(&app, &document, selection);
        apply_compose_editor_surface(&app, &document, selection, &mut editor_for_key.borrow_mut());
        true
    });

    let app_weak = app.as_weak();
    let document_for_editor_layout = Rc::clone(&compose_document);
    let editor_for_layout = Rc::clone(&compose_editor);
    app.on_compose_editor_layout_changed(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if !app.get_compose_open()
            || (app.get_render_suspended() && !app.global::<ComposerWindowUi>().get_detached())
        {
            return;
        }
        let Ok(document) = document_for_editor_layout.try_borrow() else {
            return;
        };
        let Ok(mut editor) = editor_for_layout.try_borrow_mut() else {
            return;
        };
        apply_compose_editor_surface(&app, &document, document.selection(), &mut editor);
    });

    let app_weak = app.as_weak();
    let state_for_contacts = Rc::clone(&state);
    let runtime_for_contacts = Rc::clone(&runtime);
    let contacts_for_search = Rc::clone(&compose_contacts);
    app.on_search_compose_contacts(move |recipients, account_id| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let query = compose_recipient_query(recipients.as_str());
        if query.is_empty() {
            contacts_for_search.borrow_mut().clear();
            apply_compose_contacts(&app, &[]);
            return;
        }
        let Some(core) = state_for_contacts.borrow().core.clone() else {
            contacts_for_search.borrow_mut().clear();
            apply_compose_contacts(&app, &[]);
            return;
        };
        let compose_account = account_id;
        let account_id = (account_id > 0).then_some(i64::from(account_id));
        let directory_query = query.clone();
        match runtime_for_contacts.block_on(core.list_contacts(query, account_id, 6)) {
            Ok(mut contacts) => {
                let existing = recipients.to_lowercase();
                // People the organization directory of a Microsoft 365 account
                // answered earlier (read only; see the lookup below).
                for (name, email) in core.directory_suggestions(account_id, &directory_query, 4) {
                    if !contacts
                        .iter()
                        .any(|contact| contact.email.eq_ignore_ascii_case(&email))
                    {
                        contacts.push(rustmail_core::models::Address {
                            name: (!name.is_empty()).then_some(name),
                            email,
                        });
                    }
                }
                contacts.retain(|contact| !existing.contains(&contact.email.to_lowercase()));
                *contacts_for_search.borrow_mut() = contacts;
                apply_compose_contacts(&app, &contacts_for_search.borrow());
                // Ask the organization directory in the background; when it
                // knows people not seen before, the lookup runs again so they
                // show up without another keystroke.
                if let Some(id) = account_id
                    && directory_query.chars().count() >= 3
                {
                    let weak = app.as_weak();
                    let recipients = recipients.clone();
                    runtime_for_contacts.spawn(async move {
                        if !core.has_directory_search(id).await {
                            return;
                        }
                        let before = core.directory_suggestions(Some(id), &directory_query, 50).len();
                        let asked = tokio::time::timeout(
                            std::time::Duration::from_secs(4),
                            core.directory_search(id, &directory_query, 6),
                        )
                        .await;
                        if !matches!(asked, Ok(Ok(_)))
                            || core.directory_suggestions(Some(id), &directory_query, 50).len()
                                <= before
                        {
                            return;
                        }
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(app) = weak.upgrade() {
                                app.invoke_search_compose_contacts(recipients, compose_account);
                            }
                        });
                    });
                }
            }
            Err(error) => {
                contacts_for_search.borrow_mut().clear();
                apply_compose_contacts(&app, &[]);
                app.set_compose_notice(UiMessage::detail("Could not load contacts: {}", error));
                app.set_compose_notice_is_error(true);
            }
        }
    });

    let app_weak = app.as_weak();
    let contacts_for_select = Rc::clone(&compose_contacts);
    app.on_select_compose_contact(move |index, current_recipients| {
        let Some(app) = app_weak.upgrade() else {
            return "".into();
        };
        let Ok(index) = usize::try_from(index) else {
            return current_recipients;
        };
        let Some(contact) = contacts_for_select.borrow().get(index).cloned() else {
            return current_recipients;
        };
        let recipients = complete_compose_recipient(current_recipients.as_str(), &contact);
        contacts_for_select.borrow_mut().clear();
        apply_compose_contacts(&app, &[]);
        recipients.into()
    });

    let app_weak = app.as_weak();
    let state_for_compose = Rc::clone(&state);
    let runtime_for_compose = Rc::clone(&runtime);
    let files_for_save = Rc::clone(&compose_files);
    let session_for_save = Rc::clone(&compose_session);
    let autosave_for_save = Rc::clone(&autosave);
    let document_for_save = Rc::clone(&compose_document);
    let editor_for_save = Rc::clone(&compose_editor);
    let contacts_for_save = Rc::clone(&compose_contacts);
    let intent_for_save = Rc::clone(&compose_intent);
    let send_action_for_save = Rc::clone(&compose_send_action);
    let send_updates_for_save = compose_send_tx.clone();
    let send_warned_for_save = Rc::new(Cell::new(None::<u64>));
    let guard_warned_for_save = Rc::new(Cell::new(None::<(u64, usize)>));
    app.on_save_compose(move |account_id, to, cc, bcc, subject, body, send| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if send_action_for_save.get().is_some() || app.get_compose_sending() {
            return;
        }
        if send
            && !app
                .global::<AccountMailPreferences>()
                .get_composer_preferences_ready()
        {
            return;
        }
        if account_id <= 0 {
            app.set_compose_notice(UiMessage::plain(
                "Choose the account this message should be sent from.",
            ));
            app.set_compose_notice_is_error(true);
            return;
        }
        let Some(core) = state_for_compose.borrow().core.clone() else {
            let message = UiMessage::plain("Connect an account before saving or sending mail.");
            app.set_compose_notice(message.clone());
            app.set_compose_notice_is_error(true);
            app.set_sync_status(message);
            return;
        };
        let attachments = files_for_save
            .borrow()
            .iter()
            .map(|file| DraftAttachmentIn {
                file_path: file.path.to_string_lossy().into_owned(),
                filename: file.filename.clone(),
            })
            .collect::<Vec<_>>();
        let body_html = {
            let mut document = document_for_save.borrow_mut();
            if document.text() != body.as_str() {
                document.synchronize(body.as_str(), body.len() as i32, body.len() as i32);
            }
            // A message written as plain text goes out, and saves, without HTML.
            if app.global::<ComposeMode>().get_plain() {
                None
            } else {
                compose_controller::html_to_send(
                    &document,
                    &intent_for_save.borrow(),
                    app.global::<AccountMailPreferences>()
                        .get_composer_signature_picture()
                        .as_str(),
                )
            }
        };
        // A news account's Newsgroups field is sent as group addresses.
        let news = app.global::<ComposeNews>();
        // A post is not mailed, so an address beside it would be dropped.
        if send
            && news.get_news_account()
            && !news.get_newsgroups().trim().is_empty()
            && [&to, &cc, &bcc].iter().any(|field| !field.trim().is_empty())
        {
            app.set_compose_notice(UiMessage::plain(
                "A newsgroup post is not sent by email. Clear To, Cc and Bcc to post it, or clear Groups to reply by email.",
            ));
            app.set_compose_notice_is_error(true);
            return;
        }
        let to: slint::SharedString = if news.get_news_account() {
            match composer_news::with_groups(&to, &news.get_newsgroups()) {
                Ok(to) => to.into(),
                Err(group) => {
                    app.set_compose_notice(UiMessage::detail(
                        "\"{}\" is not a newsgroup name.",
                        group,
                    ));
                    app.set_compose_notice_is_error(true);
                    return;
                }
            }
        } else {
            to
        };
        let intent = intent_for_save.borrow().clone();
        // The invisible alignment marks belong to the editor, not to the text;
        // a reply's quote follows what was typed.
        let plain_body = compose_controller::text_to_send(
            &rich_compose::plain_text_of(body.as_str()),
            &intent,
        );
        let sender_email = app
            .global::<AccountMailPreferences>()
            .get_composer_sender_email();
        if sender_email.is_empty() {
            app.set_compose_notice(UiMessage::plain(
                "Choose a verified sender identity for this message.",
            ));
            app.set_compose_notice_is_error(true);
            return;
        }
        if send {
            // Ask once before a message goes out with no subject, or with no
            // file although its own words mention one. A second Send of the
            // same message goes through.
            let warning = send_warning(subject.as_str(), body.as_str(), attachments.is_empty());
            if let Some(warning) = warning {
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                std::hash::Hash::hash(&(subject.as_str(), body.as_str(), attachments.len()), &mut hasher);
                let seen = std::hash::Hasher::finish(&hasher);
                if send_warned_for_save.get() != Some(seen) {
                    send_warned_for_save.set(Some(seen));
                    app.set_compose_notice(match warning {
                        SendWarning::NoSubject => UiMessage::plain(
                            "This message has no subject. Press Send again to send it anyway.",
                        ),
                        SendWarning::NoAttachment => UiMessage::plain(
                            "The message mentions an attachment, but none is attached. Press Send again to send it anyway.",
                        ),
                    });
                    app.set_compose_notice_is_error(true);
                    return;
                }
            }
            if app.global::<SafetyUi>().get_send_guard() {
                let addresses = |value: &str| {
                    mail::parse_recipients(value)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|a| a.email)
                        .collect::<Vec<_>>()
                };
                let mut to_cc = addresses(to.as_str());
                to_cc.extend(addresses(cc.as_str()));
                let blind = addresses(bcc.as_str());
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                std::hash::Hash::hash(&(&to_cc, &blind), &mut hasher);
                let seen = std::hash::Hasher::finish(&hasher);
                // One question per press of Send; each finding is asked once.
                let asked = match guard_warned_for_save.get() {
                    Some((recipients, asked)) if recipients == seen => asked,
                    _ => 0,
                };
                let warnings = runtime_for_compose
                    .block_on(core.file_core().send_warnings(
                        i64::from(account_id),
                        to_cc,
                        blind,
                        intent_for_save.borrow().in_reply_to_message_id,
                        compose_security::choice(&app).map(|chosen| chosen.encrypt),
                    ))
                    .unwrap_or_else(|error| {
                        tracing::warn!(%error, "recipient check failed");
                        Vec::new()
                    });
                if let Some(warning) = warnings.into_iter().nth(asked) {
                    guard_warned_for_save.set(Some((seen, asked + 1)));
                    app.set_compose_notice(guard_message(warning));
                    app.set_compose_notice_is_error(true);
                    return;
                }
            }
            guard_warned_for_save.set(None);
            send_warned_for_save.set(None);
            // "Send later": the menu choice, read once.
            let schedule = app.global::<ComposeScheduleUi>();
            // A typed time that cannot be used must not send the message now.
            if let Some(typed) = schedule.get_when().strip_prefix("at:") {
                match custom_send_time(typed, Local::now()) {
                    Ok(_) => {}
                    Err(true) => {
                        app.set_compose_notice(UiMessage::plain(
                            "Enter the send date as YYYY-MM-DD and the time as HH:MM.",
                        ));
                        app.set_compose_notice_is_error(true);
                        schedule.set_when("".into());
                        return;
                    }
                    Err(false) => {
                        app.set_compose_notice(UiMessage::plain("That time has already passed."));
                        app.set_compose_notice_is_error(true);
                        schedule.set_when("".into());
                        return;
                    }
                }
            }
            let send_at = schedule_send_time(schedule.get_when().as_str(), Local::now())
                .map(|at| at.timestamp_millis());
            schedule.set_when("".into());
            let importance =
                rustmail_core::mime::MailImportance::parse(schedule.get_importance().as_str());
            let scheduled_for = send_at;
            // The task-link waiter spawns onto the ambient runtime, and this
            // handler runs on the UI thread, which has none.
            let _runtime_guard = runtime_for_compose.enter();
            match runtime_for_compose.block_on(core.send_new_message_at(ComposeMessage {
                draft_id: intent.draft_id,
                account_id: i64::from(account_id),
                sender_email: Some(sender_email.as_str()),
                to: to.as_str(),
                cc: cc.as_str(),
                bcc: bcc.as_str(),
                subject: subject.as_str(),
                body: plain_body.as_str(),
                body_html: body_html.as_deref(),
                attachments: &attachments,
                mode: intent.mode.as_str(),
                in_reply_to_message_id: intent.in_reply_to_message_id,
            }, send_at, importance, compose_security::choice(&app))) {
                Ok(queued) if scheduled_for.is_some() => {
                    autosave_for_save.drop_copy();
                    // A message held for hours cannot freeze the composer:
                    // the queue owns it now, so the composer clears at once.
                    if let Some(task) = intent.task {
                        core.file_core().task_link_after_send(
                            &queued,
                            task.task_id,
                            task.after,
                            task.follow_up_days,
                            TaskSend {
                                follow_up_event: app.global::<TaskComposeUi>().get_follow_up_event(),
                                ..task
                            }
                            .follow_up_event_target(
                                app.global::<TaskComposeUi>().get_calendar_id().as_str(),
                            ),
                            Some(app.global::<TaskComposeUi>().get_tick_item())
                                .filter(|item| *item >= 0)
                                .map(i64::from),
                        );
                    }
                    clear_compose(
                        &app,
                        &files_for_save,
                        &session_for_save,
                        &document_for_save,
                        &editor_for_save,
                        &contacts_for_save,
                    );
                    *intent_for_save.borrow_mut() = ComposeIntent::default();
                    let when = Local
                        .timestamp_millis_opt(queued.dispatch_at)
                        .single()
                        .map(|t| crate::date_style::detail(&t))
                        .unwrap_or_default();
                    app.set_sync_status(UiMessage::detail("Message scheduled for {}.", when));
                    let _ = refresh_from_source(
                        &app,
                        &state_for_compose,
                        &runtime_for_compose,
                        true,
                        &[],
                    );
                }
                Ok(queued) => {
                    autosave_for_save.drop_copy();
                    // Keep the exact saved draft attached to this composer so
                    // a failed submission can be edited and retried in place.
                    intent_for_save.borrow_mut().draft_id = Some(queued.draft_id);
                    if let Some(task) = intent.task {
                        core.file_core().task_link_after_send(
                            &queued,
                            task.task_id,
                            task.after,
                            task.follow_up_days,
                            TaskSend {
                                follow_up_event: app.global::<TaskComposeUi>().get_follow_up_event(),
                                ..task
                            }
                            .follow_up_event_target(
                                app.global::<TaskComposeUi>().get_calendar_id().as_str(),
                            ),
                            Some(app.global::<TaskComposeUi>().get_tick_item())
                                .filter(|item| *item >= 0)
                                .map(i64::from),
                        );
                    }
                    send_action_for_save.set(Some(queued.action_id));
                    let window_ms = queued.dispatch_at - rustmail_core::models::now_ms();
                    if window_ms > 0 {
                        app.global::<SendUndoUi>().set_can_undo(true);
                        app.global::<SendUndoUi>()
                            .set_remaining(((window_ms + 999) / 1000) as i32);
                        let undo_app = app_weak.clone();
                        Timer::single_shot(
                            Duration::from_millis(window_ms.unsigned_abs()),
                            move || {
                                if let Some(app) = undo_app.upgrade() {
                                    app.global::<SendUndoUi>().set_can_undo(false);
                                }
                            },
                        );
                    }
                    app.set_compose_sending(true);
                    app.set_compose_notice(UiMessage::plain("Sending message…"));
                    app.set_compose_notice_is_error(false);
                    app.set_sync_status(UiMessage::plain("Sending message…"));

                    let monitor = core.clone();
                    let updates = send_updates_for_save.clone();
                    let action_id = queued.action_id;
                    runtime_for_compose.spawn(async move {
                        let result = monitor.wait_for_send(action_id).await;
                        let _ = updates.send(ComposeSendUpdate { action_id, result }).await;
                    });
                }
                Err(error) => {
                    let message = UiMessage::detail("Compose failed: {}", error);
                    app.set_compose_notice(message.clone());
                    app.set_compose_notice_is_error(true);
                    app.set_sync_status(message);
                }
            }
            return;
        }

        let draft_importance = rustmail_core::mime::MailImportance::parse(
            app.global::<ComposeScheduleUi>().get_importance().as_str(),
        );
        let result = runtime_for_compose
            .block_on(core.save_new_draft(ComposeMessage {
                draft_id: intent.draft_id,
                account_id: i64::from(account_id),
                sender_email: Some(sender_email.as_str()),
                to: to.as_str(),
                cc: cc.as_str(),
                bcc: bcc.as_str(),
                subject: subject.as_str(),
                body: plain_body.as_str(),
                body_html: body_html.as_deref(),
                attachments: &attachments,
                mode: intent.mode.as_str(),
                in_reply_to_message_id: intent.in_reply_to_message_id,
            }, draft_importance, compose_security::choice(&app)))
            .map(|draft_id| UiMessage::detail("Draft saved locally (#{}).", draft_id));
        match result {
            Ok(message) => {
                autosave_for_save.drop_copy();
                clear_compose(
                    &app,
                    &files_for_save,
                    &session_for_save,
                    &document_for_save,
                    &editor_for_save,
                    &contacts_for_save,
                );
                *intent_for_save.borrow_mut() = ComposeIntent::default();
                app.set_sync_status(message);
                let _ =
                    refresh_from_source(&app, &state_for_compose, &runtime_for_compose, true, &[]);
            }
            Err(error) => {
                let message = UiMessage::detail("Compose failed: {}", error);
                app.set_compose_notice(message.clone());
                app.set_compose_notice_is_error(true);
                app.set_sync_status(message);
            }
        }
    });

    let compose_send_rx = Rc::new(RefCell::new(compose_send_rx));
    let app_weak = app.as_weak();
    let state_for_send_result = Rc::clone(&state);
    let runtime_for_send_result = Rc::clone(&runtime);
    let files_for_send_result = Rc::clone(&compose_files);
    let session_for_send_result = Rc::clone(&compose_session);
    let document_for_send_result = Rc::clone(&compose_document);
    let editor_for_send_result = Rc::clone(&compose_editor);
    let contacts_for_send_result = Rc::clone(&compose_contacts);
    let intent_for_send_result = Rc::clone(&compose_intent);
    let send_action_for_result = Rc::clone(&compose_send_action);
    app.on_drain_compose_send_updates(move || {
        while let Ok(update) = compose_send_rx.borrow_mut().try_recv() {
            if send_action_for_result.get() != Some(update.action_id) {
                continue;
            }
            let Some(app) = app_weak.upgrade() else {
                return;
            };
            send_action_for_result.set(None);
            app.set_compose_sending(false);
            app.global::<SendUndoUi>().set_can_undo(false);
            match update.result {
                Ok(()) => {
                    clear_compose(
                        &app,
                        &files_for_send_result,
                        &session_for_send_result,
                        &document_for_send_result,
                        &editor_for_send_result,
                        &contacts_for_send_result,
                    );
                    *intent_for_send_result.borrow_mut() = ComposeIntent::default();
                    app.set_sync_status(UiMessage::plain("Message sent."));
                    let _ = refresh_from_source(
                        &app,
                        &state_for_send_result,
                        &runtime_for_send_result,
                        true,
                        &[],
                    );
                }
                Err(error) => {
                    let message = UiMessage::detail(
                        "Message was not sent: {} Your draft is preserved.",
                        error,
                    );
                    app.set_compose_notice(message.clone());
                    app.set_compose_notice_is_error(true);
                    app.set_sync_status(message);
                }
            }
        }
    });

    let app_weak = app.as_weak();
    let state_for_undo = Rc::clone(&state);
    let runtime_for_undo = Rc::clone(&runtime);
    let send_action_for_undo = Rc::clone(&compose_send_action);
    app.global::<SendUndoUi>().on_undo_send(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let (Some(action_id), Some(core)) = (
            send_action_for_undo.get(),
            state_for_undo.borrow().core.clone(),
        ) else {
            return;
        };
        match runtime_for_undo.block_on(core.file_core().cancel_send(action_id)) {
            Ok(true) => {
                // The late result of the cancelled wait is ignored: its
                // action id no longer matches.
                send_action_for_undo.set(None);
                app.global::<SendUndoUi>().set_can_undo(false);
                app.set_compose_sending(false);
                app.set_compose_notice(UiMessage::plain(
                    "Send cancelled. Your message is back in the editor.",
                ));
                app.set_compose_notice_is_error(false);
                app.set_sync_status(UiMessage::plain("Send cancelled."));
            }
            // Already delivering: nothing to undo any more.
            Ok(false) => app.global::<SendUndoUi>().set_can_undo(false),
            Err(error) => app.set_sync_status(UiMessage::detail("Undo send failed: {}", error)),
        }
    });

    let app_weak = app.as_weak();
    let state_for_account = Rc::clone(&state);
    let runtime_for_account = Rc::clone(&runtime);
    let ui_task_tx_for_account = ui_task_tx.clone();
    oauth_browser::register(
        &app,
        platform.oauth_redirects.clone(),
        platform.external_urls.clone(),
    );
    mail_setup::register(&app, &runtime);
    mail_setup::register_local_folder(&app, &runtime);
    news_groups::register(&app, &state, &runtime);
    ai_controller::register(&app, &state, &runtime);
    mcp_controller::register(&app, &state, &runtime);
    read_delay::register(&app, &state, &runtime);
    attachment_open::register(&app, &state, &runtime);
    risk_controller::register(&app, &state, &runtime);
    qubes_settings::register(&app, &state, &runtime);
    profile_lock::register(&app, &state, &runtime, lock_paths.data_dir.clone());
    list_density::register(&app, &state, &runtime);
    default_mail_app::register(&app);
    contact_directory::register(&app, &state, &runtime);
    thunderbird_import::register(&app, &state, &runtime);
    claws_import::register(&app, &state, &runtime);
    mail_stats::register(&app, &state, &runtime);
    window_sizes::register(&state, &runtime);
    // A notification's Open button: the conversation, listed or not.
    {
        let (weak, state, runtime) = (app.as_weak(), Rc::clone(&state), Rc::clone(&runtime));
        app.global::<NewMailUi>().on_open_thread(move |thread_id| {
            if let Some(app) = weak.upgrade() {
                tasks_controller::open_linked_mail(
                    &app, &state, &runtime, thread_id, "", None,
                );
            }
        });
    }
    message_window::register(&app, &state, &runtime);
    composer_window::register(&app);
    folder_sync::register(&app, &state, &runtime);
    contact_import::register(&app, &state, &runtime);
    gpg_keys::register(&app, &state, &runtime);
    dav_detect::register(&app, &state, &runtime);
    auto_replies::register(&app, &state, &runtime, platform.external_urls.clone());
    let begin_exchange = exchange_controller::register(
        &app,
        &state,
        &runtime,
        &ui_task_tx,
        &platform.external_urls,
    );

    let suggestion_app = app.as_weak();
    let suggestion_state = Rc::clone(&state);
    let last_suggested_transport = Rc::new(RefCell::new(None::<AccountConfig>));
    app.on_suggest_account_settings(move |email| {
        let Some(app) = suggestion_app.upgrade() else {
            return;
        };
        let transport_matches_last_suggestion = last_suggested_transport
            .borrow()
            .as_ref()
            .is_some_and(|config| {
                app.get_imap_host().as_str() == config.imap_host
                    && app.get_imap_port().as_str() == config.imap_port.to_string()
                    && app.get_smtp_host().as_str() == config.smtp_host
                    && app.get_smtp_port().as_str() == config.smtp_port.to_string()
                    && app.get_imap_security().as_str()
                        == config.settings.connection.imap_security.as_str()
                    && app.get_smtp_security().as_str()
                        == config.settings.connection.smtp_security.as_str()
                    && app.get_trusted_certificate_pem().as_str()
                        == config.settings.connection.trusted_certificate_pem
                    && app.get_advanced() == account_controller::advanced_options(&config.settings.connection, None)
            });
        let transport_is_pristine = app.get_imap_host().trim().is_empty()
            && app.get_smtp_host().trim().is_empty()
            && app.get_imap_port().as_str() == "993"
            && app.get_smtp_port().as_str() == "465"
            && app.get_imap_security().as_str() == "auto"
            && app.get_smtp_security().as_str() == "auto"
            && app.get_trusted_certificate_pem().trim().is_empty()
            && app.get_advanced() == AdvancedOptions::default();
        if !transport_is_pristine && !transport_matches_last_suggestion {
            last_suggested_transport.borrow_mut().take();
            return;
        }
        let suggestion = {
            let state = suggestion_state.borrow();
            reusable_mail_transport(&state.account_configs, email.as_str()).cloned()
        };
        let Some(config) = suggestion else {
            if transport_matches_last_suggestion {
                app.set_imap_host("".into());
                app.set_imap_port("993".into());
                app.set_smtp_host("".into());
                app.set_smtp_port("465".into());
                app.set_imap_security("auto".into());
                app.set_smtp_security("auto".into());
                app.set_trusted_certificate_pem("".into());
                app.set_advanced(AdvancedOptions::default());
            }
            last_suggested_transport.borrow_mut().take();
            return;
        };
        app.set_imap_host(config.imap_host.clone().into());
        app.set_imap_port(config.imap_port.to_string().into());
        app.set_smtp_host(config.smtp_host.clone().into());
        app.set_smtp_port(config.smtp_port.to_string().into());
        app.set_imap_security(config.settings.connection.imap_security.as_str().into());
        app.set_smtp_security(config.settings.connection.smtp_security.as_str().into());
        app.set_trusted_certificate_pem(
            config
                .settings
                .connection
                .trusted_certificate_pem
                .clone()
                .into(),
        );
        app.set_advanced(account_controller::advanced_options(
            &config.settings.connection,
            None,
        ));
        *last_suggested_transport.borrow_mut() = Some(config);
    });

    // "Detect settings": ask the email's own domain for its server settings,
    // when the person presses the button (never while typing).
    {
        let detect_app = app.as_weak();
        let detect_state = Rc::clone(&state);
        let detect_runtime = Rc::clone(&runtime);
        // "Import from Thunderbird…": pick a profile's prefs.js and fill the
        // form from one of its accounts; pressing again takes the next one.
        {
            let import_app = app.as_weak();
            let import_runtime = Rc::clone(&runtime);
            let documents = platform.documents.clone();
            let found = Rc::new(RefCell::new((
                Vec::<rustmail_core::thunderbird::ThunderbirdAccount>::new(),
                0usize,
            )));
            app.global::<ThunderbirdImportUi>().on_import(move || {
                let Some(app) = import_app.upgrade() else {
                    return;
                };
                let ui = app.global::<ThunderbirdImportUi>();
                if ui.get_busy() {
                    return;
                }
                let fill = |app: &AppWindow, found: &(Vec<rustmail_core::thunderbird::ThunderbirdAccount>, usize)| {
                    let (accounts, index) = found;
                    let Some(account) = accounts.get(*index) else {
                        return;
                    };
                    app.set_account_protocol(account.protocol.as_str().into());
                    if app.get_account_email().trim().is_empty() {
                        app.set_account_email(account.email.clone().into());
                    }
                    app.set_account_username(account.username.clone().into());
                    app.set_imap_host(account.host.clone().into());
                    app.set_imap_port(account.port.to_string().into());
                    app.set_imap_security(account.security.as_str().into());
                    // Thunderbird's check interval and, for POP3, how long it
                    // leaves mail on the server.
                    {
                        let mut advanced = app.get_advanced();
                        if let Some(method) = account.imap_auth {
                            advanced.imap_auth = method.as_str().into();
                        }
                        if let Some(method) = account.smtp_auth {
                            advanced.smtp_auth = method.as_str().into();
                        }
                        if let Some(minutes) = account.check_minutes {
                            advanced.sync_interval = minutes.to_string().into();
                        }
                        if account.protocol == rustmail_core::thunderbird::Protocol::Pop3 {
                            advanced.pop3_leave_on_server = account.pop3_leave_days.is_some();
                            advanced.pop3_delete_after_days = match account.pop3_leave_days {
                                Some(days) if days > 0 => days.to_string().into(),
                                _ => "".into(),
                            };
                            if let Some(kb) = account.pop3_max_size_kb {
                                advanced.pop3_max_size_kb = kb.to_string().into();
                            }
                        }
                        app.set_advanced(advanced);
                    }
                    if let Some(outgoing) = &account.outgoing {
                        app.set_smtp_host(outgoing.host.clone().into());
                        app.set_smtp_port(outgoing.port.to_string().into());
                        app.set_smtp_security(outgoing.security.as_str().into());
                    }
                    let more = if accounts.len() > 1 {
                        format!(
                            " ({} / {}) {}",
                            index + 1,
                            accounts.len(),
                            app.global::<ThunderbirdImportUi>().get_next_text()
                        )
                    } else {
                        String::new()
                    };
                    app.global::<MailDetectUi>().set_status(
                        format!(
                            "{} {}{more}",
                            app.global::<ThunderbirdImportUi>().get_filled_text(),
                            if account.name.is_empty() { &account.email } else { &account.name }
                        )
                        .into(),
                    );
                };
                // More than one account in the file already read: the next one.
                {
                    let mut state = found.borrow_mut();
                    if state.0.len() > 1 && state.1 + 1 < state.0.len() {
                        state.1 += 1;
                        fill(&app, &state);
                        return;
                    }
                    *state = (Vec::new(), 0);
                }
                ui.set_busy(true);
                let request = documents.import_with(documents::DocumentDialog {
                    title: ui.get_title_text().to_string(),
                    // Claws Mail's `accountrc` has no extension, so no filter.
                    filter: None,
                });
                let weak = app.as_weak();
                let found = Rc::clone(&found);
                documents::run_request(&import_runtime, request, move |picked| {
                    let Some(app) = weak.upgrade() else {
                        return;
                    };
                    let ui = app.global::<ThunderbirdImportUi>();
                    ui.set_busy(false);
                    let picked = match picked {
                        Ok(Some(picked)) => picked,
                        Ok(None) => return,
                        Err(error) => {
                            app.global::<MailDetectUi>().set_status(error.into());
                            return;
                        }
                    };
                    let text = {
                        use std::io::Read;
                        let mut bytes = Vec::new();
                        std::fs::File::open(picked.path())
                            .and_then(|file| {
                                file.take(rustmail_core::thunderbird::MAX_PREFS_BYTES + 1)
                                    .read_to_end(&mut bytes)
                            })
                            .map(|_| bytes)
                    };
                    let detect = app.global::<MailDetectUi>();
                    match text {
                        Err(error) => detect.set_status(error.to_string().into()),
                        Ok(bytes) if bytes.len() as u64 > rustmail_core::thunderbird::MAX_PREFS_BYTES => {
                            detect.set_status(ui.get_large_text());
                        }
                        Ok(bytes) => {
                            let text = String::from_utf8_lossy(&bytes);
                            // A K-9 Mail export is XML; Thunderbird's file is not.
                            let accounts = if text.trim_start().starts_with('<') {
                                rustmail_core::thunderbird::parse_k9_settings(&text)
                            } else if text.contains("[Mail Account]") {
                                // An Evolution account file: its identity and
                                // transport are in the files beside it.
                                rustmail_core::thunderbird::parse_evolution_accounts(
                                    &rustmail_core::thunderbird::read_evolution_sources(picked.path()),
                                )
                            } else if text.contains("[Account:") {
                                // Claws Mail's accountrc.
                                rustmail_core::thunderbird::parse_claws_accounts(&text)
                            } else {
                                rustmail_core::thunderbird::parse_prefs(&text)
                            };
                            if accounts.is_empty() {
                                detect.set_status(ui.get_none_text());
                            } else {
                                let mut state = found.borrow_mut();
                                *state = (accounts, 0);
                                fill(&app, &state);
                            }
                        }
                    }
                });
            });
        }
        app.global::<MailDetectUi>().on_detect(move |email| {
            let Some(app) = detect_app.upgrade() else {
                return;
            };
            let ui = app.global::<MailDetectUi>();
            if ui.get_busy() {
                return;
            }
            let Some(core) = detect_state.borrow().core.clone() else {
                return;
            };
            ui.set_busy(true);
            ui.set_status("".into());
            let core = core.file_core();
            let email = email.to_string();
            let weak = detect_app.clone();
            let pop3 = app.get_account_protocol().as_str() == "pop3";
            detect_runtime.spawn(async move {
                let result = core.detect_mail_settings_for(&email, pop3).await;
                let _ = weak.upgrade_in_event_loop(move |app| {
                    let ui = app.global::<MailDetectUi>();
                    ui.set_busy(false);
                    match result {
                        Ok(Some(found)) => {
                            app.set_imap_host(found.imap_host.into());
                            app.set_imap_port(found.imap_port.to_string().into());
                            app.set_imap_security(found.imap_security.as_str().into());
                            app.set_smtp_host(found.smtp_host.into());
                            app.set_smtp_port(found.smtp_port.to_string().into());
                            app.set_smtp_security(found.smtp_security.as_str().into());
                            if let Some(username) = found.username
                                && app.get_account_username().trim().is_empty()
                            {
                                app.set_account_username(username.into());
                            }
                            ui.set_status(ui.get_found_text());
                        }
                        Ok(None) => ui.set_status(ui.get_not_found_text()),
                        Err(_) => ui.set_status(ui.get_invalid_text()),
                    }
                });
            });
        });
    }

    app.on_add_password_account(
        move |protocol,
              email,
              username,
              password,
              jmap_url,
              imap_host,
              imap_port,
              smtp_host,
              smtp_port| {
            let Some(app) = app_weak.upgrade() else {
                return;
            };
            if app.get_account_setup_in_progress() {
                return;
            }
            if protocol.as_str() == "exchange" {
                begin_exchange(&app, email.as_str());
                return;
            }
            let mail_protocol = MailProtocol::from_storage(protocol.as_str());
            let is_local = mail_protocol == MailProtocol::Local;
            let is_news = mail_protocol == MailProtocol::News;
            let is_pop3 = mail_protocol == MailProtocol::Pop3;
            let imap_port = if mail_protocol == MailProtocol::Jmap || is_local {
                993
            } else {
                match imap_port.trim().parse::<u16>() {
                    Ok(port) if port > 0 => port,
                    _ => {
                        app.set_sync_status(if is_news {
                            UiMessage::plain("News server port must be between 1 and 65535.")
                        } else if is_pop3 {
                            UiMessage::plain("POP3 server port must be between 1 and 65535.")
                        } else {
                            UiMessage::plain("IMAP port must be between 1 and 65535.")
                        });
                        return;
                    }
                }
            };
            let smtp_port = if mail_protocol == MailProtocol::Jmap {
                465
            } else if (is_news || is_local || is_pop3) && smtp_host.trim().is_empty() {
                0
            } else {
                match smtp_port.trim().parse::<u16>() {
                    Ok(port) if port > 0 => port,
                    _ => {
                        app.set_sync_status(UiMessage::plain(
                            "SMTP port must be between 1 and 65535.",
                        ));
                        return;
                    }
                }
            };
            let Some(core) = state_for_account.borrow().core.clone() else {
                app.set_sync_status(UiMessage::plain(
                    "Local mail data is unavailable. Retry startup.",
                ));
                return;
            };
            app.set_sync_status(if mail_protocol == MailProtocol::Jmap {
                UiMessage::plain("Discovering JMAP and checking capabilities…")
            } else if is_local {
                UiMessage::plain("Checking the mail folder…")
            } else if is_news {
                UiMessage::plain("Connecting to the news server…")
            } else if is_pop3 {
                UiMessage::plain("Connecting to the POP3 server…")
            } else if mail_protocol == MailProtocol::ActiveSync {
                UiMessage::plain("Connecting to the ActiveSync server…")
            } else {
                UiMessage::plain("Testing IMAP and SMTP connections…")
            });
            let mut connection = rustmail_core::models::MailConnectionSettings {
                imap_security: rustmail_core::models::ConnectionSecurity::parse(
                    app.get_imap_security().as_str(),
                )
                .unwrap_or_default(),
                smtp_security: rustmail_core::models::ConnectionSecurity::parse(
                    app.get_smtp_security().as_str(),
                )
                .unwrap_or_default(),
                trusted_certificate_pem: app.get_trusted_certificate_pem().to_string(),
                ..Default::default()
            };
            if let Err(error) =
                account_controller::apply_advanced_options(&app.get_advanced(), &mut connection)
            {
                app.set_sync_status(error.message());
                return;
            }
            let args = AddPasswordAccountArgs {
                email: email.to_string(),
                display_name: Some(app.get_advanced().display_name.trim().to_owned())
                    .filter(|name| !name.is_empty()),
                client_key_pem: Some(app.get_advanced().client_key_pem.to_string())
                    .filter(|key| !key.trim().is_empty()),
                username: username.to_string(),
                password: password.to_string(),
                mail_protocol,
                jmap_url: jmap_url.to_string(),
                imap_host: imap_host.to_string(),
                imap_port,
                smtp_host: smtp_host.to_string(),
                smtp_port,
                connection,
                smtp_password: Some(app.get_advanced().smtp_password.to_string())
                    .filter(|value| !value.is_empty()),
            };
            app.set_account_setup_in_progress(true);
            let updates = ui_task_tx_for_account.clone();
            runtime_for_account.spawn(async move {
                let update = match core.add_password_account(args).await {
                    Ok(account) => {
                        // The account actor starts its first sync as soon as it
                        // is created. Waiting for that potentially enormous
                        // mailbox here would only hold the setup UI hostage.
                        let accounts = core.load_account_snapshot().await.ok();
                        UiTaskUpdate {
                            message: UiMessage::detail(
                                "Connected {}. Initial sync is running in the background.",
                                account.email,
                            ),
                            accounts,
                            calendar_connections: None,
                            carddav_connections: None,
                            calendar_error: None,
                            account_removal: None,
                            clear_account_form: true,
                            finishes_account_setup: true,
                            finishes_oauth: false,
                            close_to_tray: None,
                        }
                    }
                    Err(error) => UiTaskUpdate {
                        message: UiMessage::detail("Account setup failed: {}", error),
                        accounts: None,
                        calendar_connections: None,
                        carddav_connections: None,
                        calendar_error: None,
                        account_removal: None,
                        clear_account_form: false,
                        finishes_account_setup: true,
                        finishes_oauth: false,
                        close_to_tray: None,
                    },
                };
                let _ = updates.send(update).await;
            });
        },
    );

    let app_weak = app.as_weak();
    let state_for_oauth = Rc::clone(&state);
    let runtime_for_oauth = Rc::clone(&runtime);
    let ui_task_tx_for_oauth = ui_task_tx.clone();
    let opener_for_oauth = platform.external_urls.clone();
    app.on_start_oauth(move |provider| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if app.get_oauth_settings_saving() {
            return;
        }
        if app.get_oauth_in_progress() {
            app.set_sync_status(UiMessage::plain(
                "Another browser authorization is already in progress; finish it or choose Cancel.",
            ));
            return;
        }
        let provider = Provider::from_storage(provider.as_str());
        if provider == Provider::Imap {
            app.set_sync_status(UiMessage::plain("Choose Gmail or Outlook OAuth."));
            return;
        }
        let Some(core) = state_for_oauth.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain(
                "Local mail data is unavailable. Retry startup.",
            ));
            return;
        };
        startup::refresh_oauth_availability(&app);
        if rustmail_core::oauth::providers::resolve_credentials(provider).is_err() {
            app.set_sync_status(UiMessage::plain(
                "Add app keys in Sign-in settings to enable this provider.",
            ));
            return;
        }
        app.set_oauth_authorization_url("".into());
        app.set_oauth_browser_error(false);
        app.set_oauth_in_progress(true);
        let connect_calendar = app.get_connect_calendar_on_add();
        // A proxy chosen in the account form's advanced options is used for
        // this sign-in and kept by the new account.
        let proxy = match account_controller::sign_in_proxy(&app.get_advanced()) {
            Ok(proxy) => proxy,
            Err(error) => {
                app.set_oauth_in_progress(false);
                app.set_sync_status(error.message());
                return;
            }
        };
        app.set_sync_status(UiMessage::plain(
            "Complete sign-in in your browser, or choose Cancel here.",
        ));
        let updates = ui_task_tx_for_oauth.clone();
        let browser_app = app.as_weak();
        let opener = opener_for_oauth.clone();
        runtime_for_oauth.spawn(async move {
            let result = core
                .start_oauth_with_calendar_via(provider, connect_calendar, proxy, move |url| {
                    oauth_browser::begin(browser_app.clone(), url, opener.clone())
                })
                .await;
            let update = match result {
                Ok(account) => {
                    let accounts = core.load_account_snapshot().await.ok();
                    UiTaskUpdate {
                        message: UiMessage::detail(
                            "Connected {}. Initial sync is running in the background.",
                            account.email,
                        ),
                        accounts,
                        calendar_connections: core.load_calendar_connections().await.ok(),
                        carddav_connections: core.load_carddav_connections().await.ok(),
                        calendar_error: None,
                        account_removal: None,
                        clear_account_form: false,
                        finishes_account_setup: false,
                        finishes_oauth: true,
                        close_to_tray: None,
                    }
                }
                Err(error) => UiTaskUpdate {
                    message: UiMessage::detail("OAuth failed: {}", error),
                    accounts: None,
                    calendar_connections: None,
                    carddav_connections: None,
                    calendar_error: None,
                    account_removal: None,
                    clear_account_form: false,
                    finishes_account_setup: false,
                    finishes_oauth: true,
                    close_to_tray: None,
                },
            };
            let _ = updates.send(update).await;
        });
    });

    let app_weak = app.as_weak();
    let state_for_reauth = Rc::clone(&state);
    let runtime_for_reauth = Rc::clone(&runtime);
    let ui_task_tx_for_reauth = ui_task_tx.clone();
    let opener_for_reauth = platform.external_urls.clone();
    app.on_reauth_account(move |account_id| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if app.get_oauth_settings_saving() {
            return;
        }
        if app.get_oauth_in_progress() {
            app.set_sync_status(UiMessage::plain(
                "Another browser authorization is already in progress; finish it or choose Cancel.",
            ));
            return;
        }
        let Some(core) = state_for_reauth.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain(
                "Local mail data is unavailable. Retry startup.",
            ));
            return;
        };
        app.set_oauth_authorization_url("".into());
        app.set_oauth_browser_error(false);
        app.set_oauth_in_progress(true);
        app.set_sync_status(UiMessage::plain(
            "Complete sign-in in your browser, or choose Cancel here.",
        ));
        let updates = ui_task_tx_for_reauth.clone();
        let browser_app = app.as_weak();
        let opener = opener_for_reauth.clone();
        runtime_for_reauth.spawn(async move {
            let result = core
                .reauth_account(i64::from(account_id), move |url| {
                    oauth_browser::begin(browser_app.clone(), url, opener.clone())
                })
                .await;
            let update = match result {
                Ok(account) => {
                    let accounts = core.load_account_snapshot().await.ok();
                    UiTaskUpdate {
                        message: UiMessage::detail(
                            "Reconnected {}. Synchronization is resuming.",
                            account.email,
                        ),
                        accounts,
                        calendar_connections: core.load_calendar_connections().await.ok(),
                        carddav_connections: core.load_carddav_connections().await.ok(),
                        calendar_error: None,
                        account_removal: None,
                        clear_account_form: false,
                        finishes_account_setup: false,
                        finishes_oauth: true,
                        close_to_tray: None,
                    }
                }
                Err(error) => UiTaskUpdate {
                    message: UiMessage::detail("Reconnection failed: {}", error),
                    accounts: None,
                    calendar_connections: None,
                    carddav_connections: None,
                    calendar_error: None,
                    account_removal: None,
                    clear_account_form: false,
                    finishes_account_setup: false,
                    finishes_oauth: true,
                    close_to_tray: None,
                },
            };
            let _ = updates.send(update).await;
        });
    });

    let app_weak = app.as_weak();
    let state_for_oauth_cancel = Rc::clone(&state);
    app.on_cancel_oauth(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if let Some(core) = state_for_oauth_cancel.borrow().core.as_ref() {
            core.cancel_oauth();
            app.set_sync_status(UiMessage::plain("Cancelling browser sign-in…"));
        }
    });

    // "Sync calendar" on an account row: read the account's calendars now.
    {
        let sync_state = Rc::clone(&state);
        let sync_runtime = Rc::clone(&runtime);
        app.on_sync_account_calendar(move |account_id| {
            let Some(core) = sync_state.borrow().core.clone() else {
                return;
            };
            let core = core.file_core();
            sync_runtime.spawn(async move {
                core.calendar_sync_now(Some(i64::from(account_id))).await;
            });
        });
    }
    let app_weak = app.as_weak();
    let state_for_calendar_connect = Rc::clone(&state);
    let runtime_for_calendar_connect = Rc::clone(&runtime);
    let updates_for_calendar_connect = ui_task_tx.clone();
    let opener_for_calendar_connect = platform.external_urls.clone();
    app.on_connect_account_calendar(move |account_id| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if app.get_oauth_settings_saving() {
            return;
        }
        // Microsoft 365 uses the mail account's own sign-in: no browser step.
        let exchange_core = {
            let state = state_for_calendar_connect.borrow();
            state
                .account_configs
                .iter()
                .any(|config| {
                    config.id == i64::from(account_id)
                        && config.mail_protocol == rustmail_core::models::MailProtocol::Exchange
                })
                .then(|| state.core.clone())
                .flatten()
        };
        if let Some(core) = exchange_core {
            app.set_sync_status(UiMessage::plain("Connecting the Microsoft 365 calendar..."));
            let updates = updates_for_calendar_connect.clone();
            runtime_for_calendar_connect.spawn(async move {
                let result = core
                    .connect_exchange_calendar(i64::from(account_id))
                    .await;
                let connections = core.load_calendar_connections().await.ok();
                let calendar_error = Some((i64::from(account_id), result.as_ref().err().cloned()));
                let message = match result {
                    Ok(_) => UiMessage::plain("Calendar connected and initial sync started."),
                    Err(error) => UiMessage::detail("Could not connect calendar: {}", error),
                };
                let _ = updates
                    .send(UiTaskUpdate {
                        message,
                        accounts: None,
                        calendar_connections: connections,
                        carddav_connections: None,
                        calendar_error,
                        account_removal: None,
                        clear_account_form: false,
                        finishes_account_setup: false,
                        finishes_oauth: false,
                        close_to_tray: None,
                    })
                    .await;
            });
            return;
        }
        if app.get_oauth_in_progress() {
            app.set_sync_status(UiMessage::plain(
                "Another browser authorization is already in progress; finish it or choose Cancel.",
            ));
            return;
        }
        let (core, provider) = {
            let state = state_for_calendar_connect.borrow();
            let Some(core) = state.core.clone() else {
                app.set_sync_status(UiMessage::plain("Calendar core is unavailable."));
                return;
            };
            let Some(provider) = state
                .connected_accounts
                .iter()
                .find(|account| account.id == i64::from(account_id))
                .map(|account| account.provider)
            else {
                app.set_sync_status(UiMessage::plain("Account no longer exists."));
                return;
            };
            (core, provider)
        };
        app.set_oauth_authorization_url("".into());
        app.set_oauth_browser_error(false);
        app.set_oauth_in_progress(true);
        app.set_sync_status(UiMessage::plain(
            "Authorize calendar access in your browser.",
        ));
        let updates = updates_for_calendar_connect.clone();
        let browser_app = app.as_weak();
        let opener = opener_for_calendar_connect.clone();
        runtime_for_calendar_connect.spawn(async move {
            let result = core
                .connect_provider_calendar(i64::from(account_id), provider, move |url| {
                    oauth_browser::begin(browser_app.clone(), url, opener.clone())
                })
                .await;
            let connections = core.load_calendar_connections().await.ok();
            let calendar_error = Some((i64::from(account_id), result.as_ref().err().cloned()));
            let message = match result {
                Ok(_) => UiMessage::plain("Calendar connected and initial sync started."),
                Err(error) => UiMessage::detail("Could not connect calendar: {}", error),
            };
            let _ = updates
                .send(UiTaskUpdate {
                    message,
                    accounts: None,
                    calendar_connections: connections,
                    carddav_connections: None,
                    calendar_error,
                    account_removal: None,
                    clear_account_form: false,
                    finishes_account_setup: false,
                    finishes_oauth: true,
                    close_to_tray: None,
                })
                .await;
        });
    });

    // Google contacts: browser consent, then Google's CardDAV with the token.
    let app_weak_google_contacts = app.as_weak();
    let state_for_google_contacts = Rc::clone(&state);
    let runtime_for_google_contacts = Rc::clone(&runtime);
    let updates_for_google_contacts = ui_task_tx.clone();
    let opener_for_google_contacts = platform.external_urls.clone();
    app.on_connect_google_contacts(move |account_id| {
        let Some(app) = app_weak_google_contacts.upgrade() else {
            return;
        };
        if app.get_oauth_in_progress() {
            app.set_sync_status(UiMessage::plain(
                "Another browser authorization is already in progress; finish it or choose Cancel.",
            ));
            return;
        }
        let Some(core) = state_for_google_contacts.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain("Calendar core is unavailable."));
            return;
        };
        app.set_oauth_authorization_url("".into());
        app.set_oauth_browser_error(false);
        app.set_oauth_in_progress(true);
        app.set_sync_status(UiMessage::plain(
            "Authorize contacts access in your browser.",
        ));
        let updates = updates_for_google_contacts.clone();
        let browser_app = app.as_weak();
        let opener = opener_for_google_contacts.clone();
        runtime_for_google_contacts.spawn(async move {
            let result = core
                .connect_google_contacts(i64::from(account_id), move |url| {
                    oauth_browser::begin(browser_app.clone(), url, opener.clone())
                })
                .await;
            let message = match result {
                Ok(()) => UiMessage::plain("Google contacts connected and the first sync started."),
                Err(error) => UiMessage::detail("Could not connect Google contacts: {}", error),
            };
            let _ = updates
                .send(UiTaskUpdate {
                    message,
                    accounts: None,
                    calendar_connections: None,
                    carddav_connections: core.load_carddav_connections().await.ok(),
                    calendar_error: None,
                    account_removal: None,
                    clear_account_form: false,
                    finishes_account_setup: false,
                    finishes_oauth: true,
                    close_to_tray: None,
                })
                .await;
        });
    });

    let state_for_calendar_toggle = Rc::clone(&state);
    let runtime_for_calendar_toggle = Rc::clone(&runtime);
    let updates_for_calendar_toggle = ui_task_tx.clone();
    app.on_set_account_calendar_enabled(move |account_id, enabled| {
        let Some(core) = state_for_calendar_toggle.borrow().core.clone() else {
            return;
        };
        let updates = updates_for_calendar_toggle.clone();
        runtime_for_calendar_toggle.spawn(async move {
            let message = match core
                .set_account_calendar_enabled(i64::from(account_id), enabled)
                .await
            {
                Ok(_) => {
                    if enabled {
                        UiMessage::plain("Calendar sync enabled.")
                    } else {
                        UiMessage::plain("Calendar sync paused.")
                    }
                }
                Err(error) => UiMessage::detail("Could not update calendar sync: {}", error),
            };
            let connections = core.load_calendar_connections().await.ok();
            let _ = updates
                .send(UiTaskUpdate {
                    message,
                    accounts: None,
                    calendar_connections: connections,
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
    });

    let state_for_caldav = Rc::clone(&state);
    let runtime_for_caldav = Rc::clone(&runtime);
    let updates_for_caldav = ui_task_tx.clone();
    let app_for_caldav = app.as_weak();
    app.on_connect_caldav(move |account_id, url, username, password| {
        let Some(app) = app_for_caldav.upgrade() else {
            return;
        };
        if app.get_caldav_connecting() {
            return;
        }
        let Some(core) = state_for_caldav.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain("Calendar storage is unavailable."));
            return;
        };
        app.set_caldav_connecting(true);
        let updates = updates_for_caldav.clone();
        let app = app_for_caldav.clone();
        runtime_for_caldav.spawn(async move {
            let result = core
                .connect_caldav(
                    i64::from(account_id),
                    url.to_string(),
                    username.to_string(),
                    password.to_string(),
                )
                .await;
            let connected = result.is_ok();
            let message = match result {
                Ok(_) => UiMessage::plain("CalDAV connected and initial sync started."),
                Err(error) => UiMessage::detail("Could not connect CalDAV: {}", error),
            };
            let _ = app.upgrade_in_event_loop(move |app| {
                app.set_caldav_connecting(false);
                if connected && app.get_caldav_account_id() == account_id {
                    app.set_caldav_account_id(-1);
                    app.set_caldav_password("".into());
                    app.set_caldav_manage_existing(false);
                }
            });
            let connections = core.load_calendar_connections().await.ok();
            let _ = updates
                .send(UiTaskUpdate {
                    message,
                    accounts: None,
                    calendar_connections: connections,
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
    });

    let state_for_carddav = Rc::clone(&state);
    let runtime_for_carddav = Rc::clone(&runtime);
    let updates_for_carddav = ui_task_tx.clone();
    let app_for_carddav = app.as_weak();
    app.on_connect_carddav(move |account_id, url, username, password| {
        let Some(core) = state_for_carddav.borrow().core.clone() else {
            return;
        };
        let updates = updates_for_carddav.clone();
        let app = app_for_carddav.clone();
        runtime_for_carddav.spawn(async move {
            let result = core
                .connect_carddav(
                    i64::from(account_id),
                    url.to_string(),
                    username.to_string(),
                    password.to_string(),
                )
                .await;
            let connected = result.is_ok();
            let message = match result {
                Ok(_) => UiMessage::plain("CardDAV connected and initial sync started."),
                Err(error) => UiMessage::detail("Could not connect CardDAV: {}", error),
            };
            if connected {
                let _ = app.upgrade_in_event_loop(|app| {
                    app.set_carddav_account_id(-1);
                    app.set_carddav_password("".into());
                    app.set_carddav_manage_existing(false);
                });
            }
            let connections = core.load_carddav_connections().await.ok();
            let _ = updates
                .send(UiTaskUpdate {
                    message,
                    accounts: None,
                    calendar_connections: None,
                    carddav_connections: connections,
                    calendar_error: None,
                    account_removal: None,
                    clear_account_form: false,
                    finishes_account_setup: false,
                    finishes_oauth: false,
                    close_to_tray: None,
                })
                .await;
        });
    });

    let state_for_carddav_toggle = Rc::clone(&state);
    let runtime_for_carddav_toggle = Rc::clone(&runtime);
    let updates_for_carddav_toggle = ui_task_tx.clone();
    app.on_set_account_carddav_enabled(move |account_id, enabled| {
        let Some(core) = state_for_carddav_toggle.borrow().core.clone() else {
            return;
        };
        let updates = updates_for_carddav_toggle.clone();
        runtime_for_carddav_toggle.spawn(async move {
            let message = match core
                .set_account_carddav_enabled(i64::from(account_id), enabled)
                .await
            {
                Ok(()) if enabled => UiMessage::plain("CardDAV sync enabled."),
                Ok(()) => UiMessage::plain("CardDAV sync paused."),
                Err(error) => UiMessage::detail("Could not update CardDAV sync: {}", error),
            };
            let connections = core.load_carddav_connections().await.ok();
            let _ = updates
                .send(UiTaskUpdate {
                    message,
                    accounts: None,
                    calendar_connections: None,
                    carddav_connections: connections,
                    calendar_error: None,
                    account_removal: None,
                    clear_account_form: false,
                    finishes_account_setup: false,
                    finishes_oauth: false,
                    close_to_tray: None,
                })
                .await;
        });
    });

    let state_for_carddav_disconnect = Rc::clone(&state);
    let runtime_for_carddav_disconnect = Rc::clone(&runtime);
    let updates_for_carddav_disconnect = ui_task_tx.clone();
    app.on_disconnect_carddav(move |account_id| {
        let Some(core) = state_for_carddav_disconnect.borrow().core.clone() else {
            return;
        };
        let updates = updates_for_carddav_disconnect.clone();
        runtime_for_carddav_disconnect.spawn(async move {
            let message = match core.disconnect_carddav(i64::from(account_id)).await {
                Ok(()) => UiMessage::plain("CardDAV disconnected."),
                Err(error) => UiMessage::detail("Could not disconnect CardDAV: {}", error),
            };
            let connections = core.load_carddav_connections().await.ok();
            let _ = updates
                .send(UiTaskUpdate {
                    message,
                    accounts: None,
                    calendar_connections: None,
                    carddav_connections: connections,
                    calendar_error: None,
                    account_removal: None,
                    clear_account_form: false,
                    finishes_account_setup: false,
                    finishes_oauth: false,
                    close_to_tray: None,
                })
                .await;
        });
    });

    settings_controller::register_oauth_settings_callbacks(&app, &state, &runtime);

    scheduled_controller::register(&app, &state, &runtime);

    register_data_management_callbacks(
        &app,
        &platform.paths,
        &platform.documents,
        &state,
        &runtime,
        &ui_task_tx,
        &contact_state,
        &contacts_loaded,
        &contacts_loading,
        &contact_load_generation,
        &calendar_state,
    );

    let state_for_trust = Rc::clone(&state);
    let runtime_for_trust = Rc::clone(&runtime);
    register_renderer_input_callbacks(
        &app,
        &email_renderer,
        use_wgpu,
        platform.external_urls.clone(),
        move |message_id| {
            let core = state_for_trust.borrow().core.clone();
            match core {
                // A failure to look the sender up must not open the link here.
                Some(core) => runtime_for_trust
                    .block_on(core.file_core().trust_target(message_id))
                    .map_err(|error| error.to_string()),
                None => Ok(None),
            }
        },
    );

    let app_weak = app.as_weak();
    let state_for_search = Rc::clone(&state);
    let runtime_for_search = Rc::clone(&runtime);
    let mail_pagination_generation_for_search = Rc::clone(&mail_pagination_generation);
    let mail_pagination_in_progress_for_search = Rc::clone(&mail_pagination_in_progress);
    let server_search_generation = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let ui_task_tx_for_server_search = ui_task_tx.clone();
    app.on_search_changed(move |query| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        mail_pagination_generation_for_search
            .set(mail_pagination_generation_for_search.get().wrapping_add(1));
        mail_pagination_in_progress_for_search.set(false);
        app.set_mail_loading_more(false);
        {
            let mut state = state_for_search.borrow_mut();
            state.query = query.to_string();
            state.pending_selection = None;
            state.mail_groups.clear();
            state.page = 1;
            state.next_cursor = None;
            state.selected_id = None;
            state.checked_ids.clear();
            state.preview_closed = false;
        }
        if let Err(error) =
            refresh_from_source(&app, &state_for_search, &runtime_for_search, false, &[])
        {
            app.set_render_status(UiMessage::detail("Mail refresh failed: {}", error));
        }
        // Mailboxes on a server (Microsoft 365, or plain IMAP) also hold mail
        // that was never downloaded: once typing pauses, ask the server (only
        // where the open view looks: its account and folder) and let the hits
        // join the list.
        let generation = server_search_generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        app.set_server_search_state(0);
        let (core, targets) = {
            let state = state_for_search.borrow();
            let accounts_of = |wanted: &dyn Fn(&AccountConfig) -> bool| -> Vec<i64> {
                state
                    .account_configs
                    .iter()
                    .filter(|config| wanted(config))
                    .map(|config| config.id)
                    .collect()
            };
            // An account set to "this computer only" is not asked.
            let exchange = accounts_of(&|config| {
                config.mail_protocol == rustmail_core::models::MailProtocol::Exchange
                    && config.settings.search_server
            });
            let imap = accounts_of(&|config| {
                config.mail_protocol == rustmail_core::models::MailProtocol::Imap
                    && config.provider != rustmail_core::models::Provider::Gmail
                    && !config.settings.connection.is_local()
                    && config.settings.search_server
            });
            let mut targets: Vec<(mail_scope::ServerSearchTarget, bool)> = Vec::new();
            if !exchange.is_empty() {
                targets.extend(
                    mail_scope::server_search_targets(state.scope, &exchange)
                        .into_iter()
                        .map(|target| (target, false)),
                );
            }
            if !imap.is_empty() {
                targets.extend(
                    mail_scope::server_search_targets(state.scope, &imap)
                        .into_iter()
                        .map(|target| (target, true)),
                );
            }
            (state.core.clone(), targets)
        };
        let query = query.trim().to_owned();
        let Some(core) = core else {
            return;
        };
        if query.chars().count() < 3 || targets.is_empty() {
            return;
        }
        let latest = Arc::clone(&server_search_generation);
        let updates = ui_task_tx_for_server_search.clone();
        let weak = app.as_weak();
        runtime_for_search.spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(700)).await;
            // Typing went on: that keystroke starts its own search.
            let current = || latest.load(std::sync::atomic::Ordering::SeqCst) == generation;
            if !current() {
                return;
            }
            let show = {
                let latest = Arc::clone(&latest);
                move |state: i32, added: i32| {
                    let latest = Arc::clone(&latest);
                    let _ = weak.upgrade_in_event_loop(move |app| {
                        // A newer search owns the line.
                        if latest.load(std::sync::atomic::Ordering::SeqCst) == generation {
                            app.set_server_search_added(added);
                            app.set_server_search_state(state);
                        }
                    });
                }
            };
            let send = |message: UiMessage| {
                let updates = updates.clone();
                async move {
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
                }
            };
            show(1, 0);
            send(UiMessage::plain("Searching the server…")).await;
            let search_started = std::time::Instant::now();
            let mut added = 0;
            for (target, is_imap) in targets {
                if !current() {
                    return;
                }
                let found = match (target, is_imap) {
                    (mail_scope::ServerSearchTarget::Account(account_id), false) => {
                        core.exchange_search(account_id, &query).await
                    }
                    (mail_scope::ServerSearchTarget::Folder(folder_id), false) => {
                        core.exchange_search_folder(folder_id, &query).await
                    }
                    (mail_scope::ServerSearchTarget::Role(account_id, role), false) => {
                        core.exchange_search_role(account_id, role, &query).await
                    }
                    (mail_scope::ServerSearchTarget::Account(account_id), true) => {
                        core.imap_search(account_id, &query).await
                    }
                    (mail_scope::ServerSearchTarget::Folder(folder_id), true) => {
                        core.imap_search_folder(folder_id, &query).await
                    }
                    (mail_scope::ServerSearchTarget::Role(account_id, role), true) => {
                        core.imap_search_role(account_id, role, &query).await
                    }
                };
                match found {
                    Ok(count) => added += count,
                    Err(error) => {
                        show(4, 0);
                        send(UiMessage::detail("Server search failed: {}", error)).await;
                        return;
                    }
                }
            }
            crate::timing::note(
                "server search",
                search_started.elapsed(),
                &format!("{added} messages added"),
            );
            show(
                if added == 0 { 3 } else { 2 },
                i32::try_from(added).unwrap_or(i32::MAX),
            );
            send(if added == 0 {
                UiMessage::plain("Server search finished.")
            } else {
                UiMessage::detail(
                    "Server search added {} messages to the list.",
                    added.to_string(),
                )
            })
            .await;
        });
    });

    let app_weak = app.as_weak();
    let state_for_filter = Rc::clone(&state);
    let runtime_for_filter = Rc::clone(&runtime);
    app.on_set_search_filter(move |filter| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        // Choices in the filter menu that are not filters: saving the search
        // in the box, running a saved one, removing one.
        if filter == "__save"
            || filter.starts_with("saved:")
            || filter.starts_with("unsave:")
            || filter.starts_with("rename:")
            || filter.starts_with("requery:")
        {
            let (core, query) = {
                let state = state_for_filter.borrow();
                (state.core.clone(), state.query.clone())
            };
            let Some(core) = core else { return; };
            let id = filter
                .split_once(':')
                .and_then(|(_, id)| id.parse::<i64>().ok());
            if filter == "__save" {
                if query.trim().is_empty() {
                    app.set_sync_status(UiMessage::plain("Type a search first, then save it."));
                    return;
                }
                match runtime_for_filter.block_on(core.save_search(query.clone(), query)) {
                    Ok(saved) => app.set_sync_status(UiMessage::detail("Saved the search “{}”.", saved.name)),
                    Err(error) => app.set_render_status(UiMessage::detail("Could not save the search: {}", error)),
                }
            } else if filter.starts_with("requery:") {
                // "requery:<id>": the text in the search box becomes the
                // query of that saved search.
                if let Some(id) = id {
                    if query.trim().is_empty() {
                        app.set_sync_status(UiMessage::plain("Type a search first, then save it."));
                        return;
                    }
                    match runtime_for_filter.block_on(core.update_saved_search_query(id, query)) {
                        Ok(saved) => app.set_sync_status(UiMessage::detail(
                            "Updated the search “{}”.",
                            saved.name,
                        )),
                        Err(error) => app.set_render_status(UiMessage::detail(
                            "Could not update the search: {}",
                            error,
                        )),
                    }
                }
            } else if filter.starts_with("rename:") {
                // "rename:<id>:<new name>"; the name may hold colons.
                let renamed = filter
                    .strip_prefix("rename:")
                    .and_then(|rest| rest.split_once(':'))
                    .and_then(|(id, name)| Some((id.parse::<i64>().ok()?, name.to_owned())));
                if let Some((id, name)) = renamed {
                    match runtime_for_filter.block_on(core.rename_saved_search(id, name)) {
                        Ok(saved) => app.set_sync_status(UiMessage::detail(
                            "Renamed the search “{}”.",
                            saved.name,
                        )),
                        Err(error) => app.set_render_status(UiMessage::detail(
                            "Could not rename the search: {}",
                            error,
                        )),
                    }
                }
            } else if let Some(id) = id {
                if filter.starts_with("unsave:") {
                    if let Err(error) = runtime_for_filter.block_on(core.delete_saved_search(id)) {
                        app.set_render_status(UiMessage::detail("Could not remove the search: {}", error));
                    }
                } else if let Ok(searches) = runtime_for_filter.block_on(core.list_saved_searches())
                    && let Some(saved) = searches.into_iter().find(|saved| saved.id == id)
                {
                    app.invoke_search_changed(saved.query.into());
                }
            }
            saved_searches::refresh(&app, &core, &runtime_for_filter);
            return;
        }
        {
            let mut state = state_for_filter.borrow_mut();
            state.search_filter = filter.to_string();
            state.mail_groups.clear();
            state.page = 1;
            state.selected_id = None;
            state.checked_ids.clear();
        }
        if let Err(error) = render_current(&app, &state_for_filter, &runtime_for_filter) {
            app.set_render_status(UiMessage::detail("Mail filter failed: {}", error));
        }
    });

    let app_weak = app.as_weak();
    let state_for_scope = Rc::clone(&state);
    let runtime_for_scope = Rc::clone(&runtime);
    let mail_metadata_refresh_requested_for_scope = Rc::clone(&mail_metadata_refresh_requested);
    let mail_pagination_generation_for_scope = Rc::clone(&mail_pagination_generation);
    let mail_pagination_in_progress_for_scope = Rc::clone(&mail_pagination_in_progress);
    app.on_select_scope(move |scope| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        mail_pagination_generation_for_scope
            .set(mail_pagination_generation_for_scope.get().wrapping_add(1));
        mail_pagination_in_progress_for_scope.set(false);
        app.set_mail_loading_more(false);
        {
            let mut state = state_for_scope.borrow_mut();
            // An unknown key cannot come from the sidebar; keep the inbox
            // reachable rather than presenting a list for no mailbox.
            state.set_scope(scope.parse().unwrap_or(Scope::UNIFIED_INBOX));
            state.pending_selection = None;
            state.mail_groups.clear();
            state.page = 1;
            state.next_cursor = None;
            state.selected_id = None;
            state.checked_ids.clear();
            state.preview_closed = false;
        }
        if let Err(error) =
            refresh_from_source(&app, &state_for_scope, &runtime_for_scope, false, &[])
        {
            app.set_render_status(UiMessage::detail("Mail refresh failed: {}", error));
        }
        mail_metadata_refresh_requested_for_scope.set(true);
        app.invoke_drain_core_updates();
    });

    let app_weak = app.as_weak();
    let state_for_more = Rc::clone(&state);
    let runtime_for_more = Rc::clone(&runtime);
    let mail_list_tx_for_more = mail_list_tx.clone();
    let mail_pagination_generation_for_more = Rc::clone(&mail_pagination_generation);
    let mail_pagination_in_progress_for_more = Rc::clone(&mail_pagination_in_progress);
    app.on_load_more(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if mail_pagination_in_progress_for_more.replace(true) {
            return;
        }
        let (using_core, core, scope, query, cursor) = {
            let state = state_for_more.borrow();
            (
                state.using_core,
                state.core.clone(),
                state.scope,
                state.query.clone(),
                state.next_cursor,
            )
        };

        if !using_core {
            let mut state = state_for_more.borrow_mut();
            state.page = state.page.saturating_add(1);
            drop(state);
            refresh_rows_only(&app, &state_for_more, &runtime_for_more);
            refresh_list_metadata(&app, &state_for_more);
            app.set_mail_list_revision(app.get_mail_list_revision().wrapping_add(1));
            mail_pagination_in_progress_for_more.set(false);
            return;
        }
        let (Some(core), Some(cursor)) = (core, cursor) else {
            mail_pagination_in_progress_for_more.set(false);
            refresh_list_metadata(&app, &state_for_more);
            return;
        };

        let generation = mail_pagination_generation_for_more.get();
        app.set_mail_loading_more(true);
        let view_generation = mail_work::generation(&state_for_more.borrow());
        let updates = mail_list_tx_for_more.clone();
        runtime_for_more.spawn(async move {
            let result = core
                .load_page(scope, &query, Some(cursor), PAGE_SIZE as i64, false)
                .await;
            let _ = updates
                .send(MailListUpdate {
                    view_generation,
                    scope,
                    query,
                    kind: MailListUpdateKind::Pagination { cursor, generation },
                    result,
                })
                .await;
        });
    });

    // Automatic read marking must never wait for SQLite or a page refresh
    // inside the pointer callback. A bounded, serial worker preserves requests.
    let (mark_read_tx, mut mark_read_rx) = tokio::sync::mpsc::channel::<(CoreMailSource, mail::MailTarget)>(64);
    let (read_result_tx, read_result_rx) = bounded_ui_channel::<(i64, Result<(), String>)>();
    let read_results = UiSender::new(
        read_result_tx,
        UiWake::new(app.as_weak(), |app| app.invoke_drain_read_updates()),
    );
    runtime.spawn(async move {
        while let Some((core, target)) = mark_read_rx.recv().await {
            let result = core.perform_target_action(target, "mark_read").await;
            let _ = read_results.send((read_key(target), result)).await;
        }
    });
    let pending_reads = Rc::new(RefCell::new(HashSet::new()));
    let pending_reads_for_results = pending_reads.clone();
    let read_result_rx = Rc::new(RefCell::new(read_result_rx));
    let read_app = app.as_weak();
    app.on_drain_read_updates(move || {
        while let Ok((thread_id, result)) = read_result_rx.borrow_mut().try_recv() {
            pending_reads_for_results.borrow_mut().remove(&thread_id);
            // Successful mutations publish CoreEvent updates, which use the
            // existing asynchronous list refresh and preserve the current selection.
            if let Err(error) = result
                && let Some(app) = read_app.upgrade()
            {
                app.set_render_status(UiMessage::detail(
                    "Could not mark message as read: {}",
                    error,
                ));
            }
        }
    });

    let app_weak = app.as_weak();
    let state_for_selection = Rc::clone(&state);
    let runtime_for_selection = Rc::clone(&runtime);
    app.on_select_email(move |id| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let read_target = {
            let state = state_for_selection.borrow();
            state
                .core
                .clone()
                .filter(|_| state.mark_read_on_open && state.using_core)
                .zip(
                    state
                        .messages
                        .iter()
                        .find(|row| row.id == id && row.unread)
                        .and_then(|row| row.target()),
                )
        };
        match select_message(&app, &state_for_selection, &runtime_for_selection, id) {
            Ok(_) => {}
            Err(error) => {
                app.set_render_status(UiMessage::detail("Message load failed: {}", error));
                return;
            }
        };
        let Some((core, target)) = read_target else {
            return;
        };
        let delay = read_delay::seconds();
        let queue_read = {
            let (tx, pending, weak) = (
                mark_read_tx.clone(),
                Rc::clone(&pending_reads),
                app.as_weak(),
            );
            move |core, target| {
                if ui_dispatch::enqueue_once(&tx, &pending, read_key(target), (core, target))
                    .is_err()
                    && let Some(app) = weak.upgrade()
                {
                    app.set_render_status(UiMessage::detail(
                        "Could not mark message as read: {}",
                        "read queue is busy; reopen the message to retry",
                    ));
                }
            }
        };
        if delay == 0 {
            queue_read(core, target);
        } else {
            // Only if this message is still the one open when the time is up.
            let state_for_timer = Rc::clone(&state_for_selection);
            Timer::single_shot(Duration::from_secs(u64::from(delay)), move || {
                if state_for_timer.borrow().selected_id == Some(id) {
                    queue_read(core, target);
                }
            });
        }
    });

    let app_weak = app.as_weak();
    let state_for_thread_selection = Rc::clone(&state);
    let runtime_for_thread_selection = Rc::clone(&runtime);
    app.on_select_thread_message(move |index| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if let Err(error) = select_thread_message(
            &app,
            &state_for_thread_selection,
            &runtime_for_thread_selection,
            index,
        ) {
            app.set_render_status(UiMessage::detail("Message load failed: {}", error));
        }
    });

    if use_wgpu {
        // Slint can retain a deferred window-surface error without
        // immediately exiting its event loop. Bound that otherwise blank-window
        // startup; normal GPU rendering marks completion in the notifier above.
        // A start in the tray creates the surface when the window first opens.
        let completed = gpu_startup_completed.clone();
        let error = gpu_startup_error.clone();
        window_controller::when_first_shown(&app, move || {
            Timer::single_shot(Duration::from_secs(15), move || {
                if !completed.get() {
                    error.borrow_mut().get_or_insert_with(|| {
                        "GPU did not produce its first frame within 15 seconds".into()
                    });
                    let _ = slint::quit_event_loop();
                }
            });
        });
    }

    // A mailbox left open overnight must promote its date sections and row
    // timestamps without waiting for a network sync or a folder change.
    let date_refresh_state = Rc::clone(&state);
    let date_refresh_runtime = Rc::clone(&runtime);
    let date_refresh_app = app.as_weak();
    let date_refresh_calendar = Rc::clone(&calendar_state);
    let last_local_date = Cell::new(Local::now().date_naive());
    let date_refresh_timer = Timer::default();
    date_refresh_timer.start(
        slint::TimerMode::Repeated,
        Duration::from_secs(60),
        move || {
            let today = Local::now().date_naive();
            if today != last_local_date.replace(today)
                && let Some(app) = date_refresh_app.upgrade()
            {
                refresh_rows_only(&app, &date_refresh_state, &date_refresh_runtime);
                apply_calendar(&app, &date_refresh_calendar.borrow(), today);
            } else if let Some(app) = date_refresh_app.upgrade()
                && app.get_active_view() == "calendar"
                && app.get_calendar_view_mode() == "agenda"
                && !app.get_render_suspended()
            {
                calendar::apply_agenda(
                    &app,
                    &date_refresh_calendar.borrow(),
                    today,
                    Local::now().time(),
                );
            }
        },
    );

    let visibility_app = app.as_weak();
    let visibility_renderer = email_renderer.clone();
    let visibility_editor = compose_editor.clone();
    let visibility_document = compose_document.clone();
    app.on_suspend_rendering(move |suspended| {
        let Some(app) = visibility_app.upgrade() else {
            return;
        };
        if app.get_render_suspended() == suspended {
            return;
        }
        app.set_render_suspended(suspended);
        visibility_renderer.borrow_mut().set_suspended(suspended);
        if suspended {
            app.set_email_tiles(ModelRc::default());
            app.set_compose_editor_tiles(ModelRc::default());
            visibility_editor.borrow_mut().release();
        } else {
            if !use_wgpu {
                let (width, height) = email_viewport_size(&app);
                match visibility_renderer.borrow_mut().render_cpu_if_needed(
                    width,
                    height,
                    app.window().scale_factor(),
                ) {
                    Ok(Some(frame)) => apply_cpu_frame(&app, frame),
                    Ok(None) => {}
                    Err(error) => app.set_render_status(UiMessage::detail(
                        "Email resource render failed: {}",
                        error,
                    )),
                }
            }
            if app.get_compose_open() {
                let document = visibility_document.borrow();
                apply_rich_compose(
                    &app,
                    &document,
                    document.selection(),
                    &mut visibility_editor.borrow_mut(),
                );
            }
        }
    });

    if start_hidden {
        app.invoke_suspend_rendering(true);
    }

    // The main window is already shown above and the independently compiled
    // tray participates in the same process-wide event loop. This is Slint's
    // documented multi-component pattern; calling AppWindow::run() here would
    // redundantly show the main window a second time. A start in the tray has
    // no visible window, so only an explicit quit may end the loop.
    {
        let autosave = Rc::clone(&autosave);
        let state = Rc::clone(&state);
        let runtime = Rc::clone(&runtime);
        let gpu_startup_error = Rc::clone(&gpu_startup_error);
        quit::set(move || {
            composer_window::remember_open();
            message_window::remember_open();
            // A message still being written is kept as a draft.
            autosave.save(true);
            // A restart to lock or switch the profile is not the user quitting.
            if gpu_startup_error.borrow().is_some() || profile_lock::restart_requested() {
                return;
            }
            clipboard_clear::on_exit();
            let core = state.borrow().core.clone();
            if let Some(core) = core {
                if let Err(error) = runtime.block_on(core.send_held_before_exit()) {
                    tracing::warn!(%error, "could not send the held messages before quitting");
                }
                if let Err(error) = runtime.block_on(core.empty_trash_on_exit()) {
                    tracing::warn!(%error, "could not empty the trash before quitting");
                }
            }
            tracing::info!("finished the steps before quitting");
        });
    }
    #[cfg(unix)]
    quit::on_signals(&runtime);
    // macOS's Quit does not return from the event loop, so the steps are also
    // run from inside it.
    #[cfg(target_os = "macos")]
    Timer::single_shot(Duration::ZERO, || {
        window_controller::before_terminate(quit::run);
    });

    startup_metrics.emit("event_loop_entered", serde_json::Value::Null);
    let event_loop_result = if benchmark_tray || start_hidden {
        slint::run_event_loop_until_quit()
    } else {
        slint::run_event_loop()
    };
    quit::run();
    event_loop_result.map_err(|error| {
        renderer_preferences::startup_error(error, use_wgpu && !gpu_startup_completed.get())
    })?;
    if let Some(error) = gpu_startup_error.borrow_mut().take() {
        return Err(Box::new(renderer_preferences::GpuStartupError(error)));
    }
    if profile_lock::restart_requested() {
        if let Err(error) = rustmail_core::vault::wipe_caches(&lock_paths) {
            eprintln!("could not remove cached files before locking: {error}");
        }
        #[cfg(desktop)]
        drop(instance);
        return profile_lock::restart();
    }
    Ok(())
}

/// Put the bundled outline emoji face in Parley's dedicated emoji slot.
///
/// Slint's software renderer does not reliably rasterize the color emoji fonts
/// supplied by every platform. Parley already detects emoji clusters while
/// shaping mixed text, so configuring its generic family keeps the normal UI
/// font and emoji font separate without rewriting folder names into image runs.
fn configure_emoji_font_fallback() -> Result<(), Box<dyn std::error::Error>> {
    use slint::fontique_011::fontique::{Blob, GenericFamily};

    const NOTO_EMOJI: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/resources/fonts/noto-emoji/NotoEmoji[wght].ttf"
    ));

    let mut fonts = slint::fontique_011::shared_collection();
    let noto_emoji = fonts
        .register_fonts(Blob::new(Arc::new(NOTO_EMOJI)), None)
        .first()
        .map(|(family, _)| *family)
        .ok_or_else(|| std::io::Error::other("bundled Noto Emoji font is invalid"))?;
    fonts.set_generic_families(GenericFamily::Emoji, std::iter::once(noto_emoji));
    Ok(())
}

#[cfg(test)]
mod calendar_tests {
    use super::*;

    #[test]
    fn week_starts_on_monday() {
        let sunday = NaiveDate::from_ymd_opt(2026, 8, 23).unwrap();
        assert_eq!(
            start_of_week(sunday),
            NaiveDate::from_ymd_opt(2026, 8, 17).unwrap()
        );
    }

    #[test]
    fn month_navigation_crosses_year_boundaries() {
        let december = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        assert_eq!(
            calendar::shift_month(december, 1),
            NaiveDate::from_ymd_opt(2027, 1, 1).unwrap()
        );
        assert_eq!(
            calendar::shift_month(december, -12),
            NaiveDate::from_ymd_opt(2025, 12, 1).unwrap()
        );
    }

    #[test]
    fn local_calendar_starts_empty_until_database_load() {
        let today = NaiveDate::from_ymd_opt(2026, 8, 23).unwrap();
        let state = LocalCalendarState::new(today);
        assert!(state.events.is_empty());
        assert_eq!(state.selected_date, today);
    }
}

/// A date and time typed in the composer (`YYYY-MM-DD HH:MM`, local time):
/// `Err(true)` when it does not read as one, `Err(false)` when it is already
/// past.
fn custom_send_time(
    typed: &str,
    now: chrono::DateTime<Local>,
) -> Result<chrono::DateTime<Local>, bool> {
    let parsed = chrono::NaiveDateTime::parse_from_str(typed.trim(), "%Y-%m-%d %H:%M")
        .ok()
        .and_then(|naive| Local.from_local_datetime(&naive).earliest())
        .ok_or(true)?;
    if parsed <= now {
        return Err(false);
    }
    Ok(parsed)
}

/// When the composer's "Send later" choice sends: an hour or four hours from
/// `now`, or 08:00 local time tomorrow or next Monday (a Monday asks for the
/// Monday after). `None` for an empty or unknown choice, which sends now.
fn schedule_send_time(
    choice: &str,
    now: chrono::DateTime<Local>,
) -> Option<chrono::DateTime<Local>> {
    use chrono::Datelike;
    if let Some(typed) = choice.strip_prefix("at:") {
        return custom_send_time(typed, now).ok();
    }
    let morning = |date: NaiveDate| {
        Local
            .from_local_datetime(&date.and_hms_opt(8, 0, 0)?)
            .earliest()
    };
    let today = now.date_naive();
    match choice {
        "1h" => Some(now + ChronoDuration::hours(1)),
        "4h" => Some(now + ChronoDuration::hours(4)),
        "tomorrow" => morning(today + ChronoDuration::days(1)),
        "monday" => {
            let days = 7 - i64::from(today.weekday().num_days_from_monday());
            morning(today + ChronoDuration::days(days))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn send_later_choices_work_out_their_times() {
        let at = |y, m, d, h| {
            Local
                .with_ymd_and_hms(y, m, d, h, 30, 0)
                .earliest()
                .unwrap()
        };
        // 28 Oct 2026 is a Wednesday.
        let now = at(2026, 10, 28, 15);
        assert_eq!(schedule_send_time("1h", now), Some(at(2026, 10, 28, 16)));
        assert_eq!(schedule_send_time("4h", now), Some(at(2026, 10, 28, 19)));
        let morning = |m, d| Local.with_ymd_and_hms(2026, m, d, 8, 0, 0).earliest();
        assert_eq!(schedule_send_time("tomorrow", now), morning(10, 29));
        assert_eq!(schedule_send_time("monday", now), morning(11, 2));
        // On a Monday, "Monday morning" means the next one.
        assert_eq!(
            schedule_send_time("monday", at(2026, 11, 2, 9)),
            morning(11, 9)
        );
        assert_eq!(schedule_send_time("", now), None);
        assert_eq!(schedule_send_time("someday", now), None);
        // A typed time: valid and in the future, malformed, or past.
        assert_eq!(schedule_send_time("at:2026-11-03 09:15", now), Local.with_ymd_and_hms(2026, 11, 3, 9, 15, 0).earliest());
        assert_eq!(custom_send_time("tomorrow", now), Err(true));
        assert_eq!(custom_send_time("2026-13-40 25:00", now), Err(true));
        assert_eq!(custom_send_time("2026-10-01 09:00", now), Err(false));
        assert_eq!(schedule_send_time("at:2026-10-01 09:00", now), None);
    }

    use super::*;

    #[test]
    fn sender_icon_retry_delay_is_bounded() {
        assert_eq!(favicon_retry_delay(1), Duration::from_secs(60));
        assert_eq!(favicon_retry_delay(2), Duration::from_secs(120));
        assert_eq!(favicon_retry_delay(7), Duration::from_secs(3600));
        assert_eq!(favicon_retry_delay(u8::MAX), Duration::from_secs(3600));
    }

    fn model_values(model: &VecModel<i32>) -> Vec<i32> {
        model.iter().collect()
    }

    #[test]
    fn retained_list_model_reconciles_pages_and_live_head_changes() {
        let model = VecModel::from(vec![1, 2, 3]);

        reconcile_model_rows(&model, vec![1, 2, 3, 4, 5], |value| *value);
        assert_eq!(model_values(&model), [1, 2, 3, 4, 5]);

        // A new first row and a bounded refresh that drops the old tail are
        // the combination that used to make a scrolled ListView jump.
        reconcile_model_rows(&model, vec![0, 1, 2, 3, 4], |value| *value);
        assert_eq!(model_values(&model), [0, 1, 2, 3, 4]);

        reconcile_model_rows(&model, vec![0, 2, 3, 4], |value| *value);
        assert_eq!(model_values(&model), [0, 2, 3, 4]);
    }

    #[test]
    fn unchanged_and_reordered_refreshes_do_not_clone_all_retained_rows() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        #[derive(Default)]
        struct CloneCounts {
            live: AtomicUsize,
            peak: AtomicUsize,
        }

        impl CloneCounts {
            fn add(&self) {
                let live = self.live.fetch_add(1, Ordering::Relaxed) + 1;
                self.peak.fetch_max(live, Ordering::Relaxed);
            }
        }

        struct Row {
            id: usize,
            payload: String,
            counts: Arc<CloneCounts>,
        }

        impl Row {
            fn new(id: usize, counts: &Arc<CloneCounts>) -> Self {
                counts.add();
                Self {
                    id,
                    payload: "x".repeat(1024),
                    counts: counts.clone(),
                }
            }
        }

        impl Clone for Row {
            fn clone(&self) -> Self {
                self.counts.add();
                Self {
                    id: self.id,
                    payload: self.payload.clone(),
                    counts: self.counts.clone(),
                }
            }
        }

        impl Drop for Row {
            fn drop(&mut self) {
                self.counts.live.fetch_sub(1, Ordering::Relaxed);
            }
        }

        let counts = Arc::new(CloneCounts::default());
        let model = VecModel::from(
            (0..1_000)
                .map(|id| Row::new(id, &counts))
                .collect::<Vec<_>>(),
        );
        let rows = (0..1_000)
            .map(|id| Row::new(id, &counts))
            .collect::<Vec<_>>();
        let initial_live = counts.live.load(Ordering::Relaxed);
        counts.peak.store(initial_live, Ordering::Relaxed);

        reconcile_model_rows_by(&model, rows, |row| row.id, |a, b| a.payload == b.payload);

        assert_eq!(model.row_count(), 1_000);
        assert!(
            counts.peak.load(Ordering::Relaxed) <= initial_live + 2,
            "refresh should hold only one temporary row clone at a time"
        );

        let mut reordered = (0..1_000)
            .map(|id| Row::new(id, &counts))
            .collect::<Vec<_>>();
        reordered.swap(0, 1);
        let initial_live = counts.live.load(Ordering::Relaxed);
        counts.peak.store(initial_live, Ordering::Relaxed);

        reconcile_model_rows_by(
            &model,
            reordered,
            |row| row.id,
            |a, b| a.payload == b.payload,
        );

        assert_eq!(model.row_count(), 1_000);
        assert_eq!(model.row_data(0).unwrap().id, 1);
        assert_eq!(model.row_data(1).unwrap().id, 0);
        assert!(
            counts.peak.load(Ordering::Relaxed) <= initial_live + 2,
            "reorder should not clone every retained row payload"
        );
    }

    #[test]
    fn checked_trigger_expands_mail_operations_in_visible_order() {
        let messages = fixture_messages();
        let checked = HashSet::from([messages[2].id, messages[0].id]);

        assert_eq!(
            mail_operation_ids(&messages, &checked, messages[0].id),
            [messages[0].id, messages[2].id]
        );
    }

    #[test]
    fn unchecked_trigger_keeps_mail_operation_single() {
        let messages = fixture_messages();
        let checked = HashSet::from([messages[0].id, messages[1].id]);

        assert_eq!(
            mail_operation_ids(&messages, &checked, messages[2].id),
            [messages[2].id]
        );
    }

    #[test]
    fn unified_inbox_combines_only_incoming_messages() {
        let mut messages = fixture_messages();
        messages[1].folder = "Sent".into();
        messages[2].folder = "Archive".into();
        let filtered = filtered_messages(&messages, Scope::UNIFIED_INBOX, "", "All mail");

        assert_eq!(filtered.len(), messages.len() - 2);
        assert!(filtered.iter().all(|email| email.folder == "Inbox"));
        assert!(
            filtered
                .iter()
                .any(|email| email.account == "Rustmail Support")
        );
        assert!(filtered.iter().any(|email| email.account == "Rustmail"));
    }

    #[test]
    fn folder_scope_and_search_can_be_combined() {
        let messages = fixture_messages();
        let rustmail = messages
            .iter()
            .find(|message| message.account == "Rustmail")
            .unwrap()
            .account_id;
        let scope = Scope::Account {
            account_id: rustmail,
            mailbox: StandardMailbox::Inbox,
        };
        let filtered = filtered_messages(&messages, scope, "calendar", "All mail");

        assert_eq!(filtered.len(), 2);
        assert!(filtered.iter().all(|email| email.sender == "Google Calendar"));
    }

    #[test]
    fn unified_folders_and_search_filters_are_applied() {
        let mut messages = fixture_messages();
        for message in &mut messages {
            message.starred = false;
            message.has_attachments = false;
        }
        messages[0].starred = true;
        messages[1].has_attachments = true;

        let starred = filtered_messages(
            &messages,
            Scope::Unified(StandardMailbox::Starred),
            "",
            "All mail",
        );
        let attachments =
            filtered_messages(&messages, Scope::UNIFIED_INBOX, "", "Has attachments");

        assert_eq!(starred.len(), 1);
        assert_eq!(starred[0].id, messages[0].id);
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].id, messages[1].id);
    }

    #[test]
    fn every_fixture_account_gets_the_standard_mailboxes_in_order() {
        let mailboxes = fixture_mailboxes(&fixture_messages());
        let account = mailboxes
            .iter()
            .find(|mailbox| mailbox.is_account)
            .expect("fixture account");
        let labels: Vec<&str> = mailboxes
            .iter()
            .filter(|mailbox| !mailbox.is_account && mailbox.context == account.context)
            .take(7)
            .map(|mailbox| mailbox.label.as_str())
            .collect();

        assert_eq!(
            labels,
            [
                "Inbox", "Starred", "Sent", "Archive", "Spam", "Trash", "Drafts"
            ]
        );
    }

    #[test]
    fn account_starred_scope_filters_within_the_account() {
        let mut messages = fixture_messages();
        messages[0].starred = true;
        let scope = Scope::Account {
            account_id: messages[0].account_id,
            mailbox: StandardMailbox::Starred,
        };
        let filtered = filtered_messages(&messages, scope, "", "All mail");

        assert!(filtered.iter().any(|message| message.id == messages[0].id));
        assert!(
            filtered
                .iter()
                .all(|message| message.account_id == messages[0].account_id && message.starred)
        );
    }

    #[test]
    fn empty_mail_preview_has_an_explicit_placeholder() {
        assert_eq!(display_preview(""), "(No content)");
        assert_eq!(display_preview(" \n\t"), "(No content)");
        assert_eq!(display_preview("Message body"), "Message body");
    }

    #[test]
    fn contact_search_uses_only_the_recipient_being_typed() {
        assert_eq!(compose_recipient_query("Ada <ada@example.com>, ma"), "ma");
        assert_eq!(compose_recipient_query("one@example.com;  Lin"), "Lin");
        assert_eq!(compose_recipient_query("   "), "");
    }

    #[test]
    fn selecting_a_contact_replaces_the_active_token() {
        let contact = rustmail_core::models::Address {
            name: Some("Maya Chen".to_owned()),
            email: "maya@example.com".to_owned(),
        };

        assert_eq!(
            complete_compose_recipient("ada@example.com, ma", &contact),
            "ada@example.com, Maya Chen <maya@example.com>, "
        );
    }

    #[test]
    fn preview_window_size_uses_logical_phone_dimensions() {
        let size = parse_preview_window_size("390x844").expect("phone preview size");
        assert_eq!((size.width, size.height), (390.0, 844.0));
        assert!(parse_preview_window_size("390-by-844").is_err());
        assert!(parse_preview_window_size("0x844").is_err());
    }

    #[test]
    fn language_preferences_use_the_bundled_catalog_name() {
        // Removed catalogs fall back to the system language.
        assert_eq!(normalized_language_preference("de"), "de");
        assert_eq!(normalized_language_preference("fr"), "fr");
        assert_eq!(normalized_language_preference("ru"), "system");
        assert_eq!(normalized_language_preference("zh_Hans"), "system");
        assert_eq!(normalized_language_preference("unknown"), "system");
    }

    #[test]
    fn language_system_locales_select_only_compatible_bundled_catalogs() {
        for (locale, expected) in [
            ("es_MX.UTF-8", Some("es")),
            ("tr-TR", Some("tr")),
            ("de_AT.UTF-8", Some("de")),
            ("fr-CA", Some("fr")),
            ("ru_RU.UTF-8", None),
            ("zh_CN.UTF-8", None),
            ("zh_TW", None),
            ("zh_HK", None),
            ("zh_MO", None),
            ("zh-Hant-CN", None),
            ("en_US", None),
        ] {
            assert_eq!(bundled_language_for_locale(locale), expected, "{locale}");
        }
    }

    #[test]
    fn favicon_cache_is_bounded_by_entries_and_decoded_bytes() {
        fn images(bytes: usize) -> FaviconImages {
            FaviconImages {
                small: FaviconImage {
                    width: 1,
                    height: 1,
                    pixels: vec![0; bytes / 2].into(),
                },
                regular: FaviconImage {
                    width: 1,
                    height: 1,
                    pixels: vec![0; bytes - bytes / 2].into(),
                },
            }
        }

        let mut icons = HashMap::new();
        let mut missing = HashSet::new();
        insert_bounded_favicon_result_with_limits(
            &mut icons,
            &mut missing,
            "one.test".into(),
            Some(images(8)),
            2,
            12,
        );
        insert_bounded_favicon_result_with_limits(
            &mut icons,
            &mut missing,
            "two.test".into(),
            Some(images(8)),
            2,
            12,
        );
        assert_eq!(icons.len(), 1);
        assert!(icons.values().map(favicon_bytes).sum::<usize>() <= 12);

        insert_bounded_favicon_result_with_limits(
            &mut icons,
            &mut missing,
            "missing.test".into(),
            None,
            2,
            12,
        );
        insert_bounded_favicon_result_with_limits(
            &mut icons,
            &mut missing,
            "another-missing.test".into(),
            None,
            2,
            12,
        );
        assert!(icons.len() + missing.len() <= 2);
    }
}


/// The Microsoft 365 account whose free/busy answers the editor can ask for:
/// the account of the event being edited, or the one a new event goes to.
fn availability_account(
    calendar: &calendar::LocalCalendarState,
    inbox: &InboxState,
    editing: Option<i64>,
) -> Option<i64> {
    let account_id = match editing {
        Some(id) => calendar
            .events
            .iter()
            .find(|event| i64::from(event.id) == id)?
            .account_id,
        None => inbox.connected_accounts.first()?.id,
    };
    calendar
        .accounts
        .iter()
        .any(|account| account.id == account_id && account.provider == "microsoft")
        .then_some(account_id)
}

/// The event editor's reminder and repeat controls for a new or another event.
fn reset_event_options(app: &AppWindow) {
    app.set_calendar_event_reminder(-1);
    app.set_calendar_event_repeat("none".into());
    app.set_calendar_event_interval("1".into());
    app.set_calendar_event_weekdays(0);
    app.set_calendar_event_monthly("date".into());
    app.set_calendar_event_month_days("".into());
    app.set_calendar_event_month_weekday("".into());
    app.set_calendar_event_end_kind("never".into());
    app.set_calendar_event_end_value("".into());
    app.set_calendar_event_more_open(false);
    app.set_calendar_event_series(false);
    app.set_calendar_event_scope("all".into());
    app.set_calendar_event_busy("".into());
    app.set_calendar_event_attendees("".into());
    app.set_calendar_event_can_check(false);
}

/// The question for one thing the recipient check found.
fn guard_message(warning: rustmail_core::send_guard::GuardWarning) -> UiMessage {
    use rustmail_core::send_guard::GuardWarning;
    match warning {
        GuardWarning::Lookalike { address, like } => UiMessage::arguments(
            "{} looks like {}, but it is a different domain. Press Send again to send it anyway.",
            address,
            like,
        ),
        GuardWarning::OtherAddress { address, usual } => UiMessage::arguments(
            "You usually write to {}, not {}. Press Send again to send it anyway.",
            usual,
            address,
        ),
        GuardWarning::LeavesDomain { domain, address } => UiMessage::arguments(
            "This answers a conversation inside {}, but also goes to {}. Press Send again to send it anyway.",
            domain,
            address,
        ),
        GuardWarning::Unencrypted { address } => UiMessage::detail(
            "{} has signed mail with a key, but this message is not encrypted. Press Send again to send it anyway.",
            address,
        ),
        GuardWarning::ManyRecipients(count) => UiMessage::detail(
            "This goes to {} people who can all see each other. Press Send again to send it anyway.",
            count,
        ),
    }
}

/// The send guard's question, for the Redirect dialog.
fn redirect_question(warning: rustmail_core::send_guard::GuardWarning) -> UiMessage {
    use rustmail_core::send_guard::GuardWarning;
    match warning {
        GuardWarning::Lookalike { address, like } => UiMessage::arguments(
            "{} looks like {}, but it is a different domain. Press Redirect again to send it anyway.",
            address,
            like,
        ),
        GuardWarning::OtherAddress { address, usual } => UiMessage::arguments(
            "You usually write to {}, not {}. Press Redirect again to send it anyway.",
            usual,
            address,
        ),
        // Not asked here: see `Core::redirect_warnings`.
        _ => UiMessage::EMPTY,
    }
}

/// What to ask before a message goes out.
#[derive(Debug, PartialEq, Eq)]
enum SendWarning {
    NoSubject,
    NoAttachment,
}

/// No subject, or a file named in the words the person wrote while none is
/// attached. `None` when the message can go.
fn send_warning(subject: &str, body: &str, no_attachments: bool) -> Option<SendWarning> {
    if subject.trim().is_empty() {
        return Some(SendWarning::NoSubject);
    }
    if no_attachments {
        let text = attachment_reminder::own_text(Some(subject), body, None);
        let keywords = [
            attachment_reminder::KEYWORDS,
            attachment_reminder::OTHER_KEYWORDS,
        ];
        if attachment_reminder::mentioned(&text, &keywords).is_some() {
            return Some(SendWarning::NoAttachment);
        }
    }
    None
}

#[cfg(test)]
mod send_warning_tests {
    use super::{SendWarning, send_warning};

    #[test]
    fn asks_about_an_empty_subject_and_a_missing_file() {
        assert_eq!(send_warning("  ", "Hello", true), Some(SendWarning::NoSubject));
        assert_eq!(
            send_warning("Plan", "I attached the plan.", true),
            Some(SendWarning::NoAttachment)
        );
        assert_eq!(send_warning("Plan", "I attached the plan.", false), None);
        assert_eq!(send_warning("Plan", "See you Monday.", true), None);
        // Quoted text and links are not the person's own words.
        assert_eq!(send_warning("Re: Plan", "Yes.\n> see attached\nhttps://x.org/a.pdf", true), None);
    }
}


/// Ask where to write a message's original and write it there.
fn save_original(app: &AppWindow, subject: &str, bytes: Vec<u8>) {
    let name = documents::safe_name(subject);
    let name: String = name.trim_end_matches('.').chars().take(80).collect();
    let weak = app.as_weak();
    let _ = slint::spawn_local(async move {
        let Some(file) = rfd::AsyncFileDialog::new()
            .set_file_name(format!("{name}.eml"))
            .save_file()
            .await
        else {
            return;
        };
        if let Err(error) = file.write(&bytes).await
            && let Some(app) = weak.upgrade()
        {
            app.set_render_status(UiMessage::detail(
                "Could not save the message: {}",
                error.to_string(),
            ));
        }
    });
}

/// The original message as a temporary `.eml` file for the composer to attach.
/// The file is removed when the composer lets go of it.
fn forwarded_message_file(original: &[u8], subject: &str) -> Result<ComposeFile, String> {
    use std::io::Write;
    let mut file = tempfile::Builder::new()
        .prefix("rustmail-forward-")
        .suffix(".eml")
        .tempfile()
        .map_err(|error| error.to_string())?;
    file.write_all(original).map_err(|error| error.to_string())?;
    let (_, path) = file.keep().map_err(|error| error.to_string())?;
    let stem = documents::safe_name(subject);
    let filename = format!(
        "{}.eml",
        stem.trim_end_matches('.')
            .chars()
            .take(80)
            .collect::<String>()
    );
    let import = documents::ImportedDocument::temporary(path.clone(), |path| {
        let _ = std::fs::remove_file(path);
    });
    Ok(ComposeFile {
        size: original.len() as u64,
        path,
        filename,
        _import: Some(Rc::new(import)),
    })
}

#[cfg(test)]
mod forward_file_tests {
    use super::forwarded_message_file;

    #[test]
    fn the_original_is_attached_as_an_eml_named_after_the_subject_and_removed_after() {
        let original = b"From: a@example.com\r\nSubject: Report\r\n\r\nbody";
        let file = forwarded_message_file(original, "Q3 report/draft\u{202e}").unwrap();
        assert_eq!(std::fs::read(&file.path).unwrap(), original);
        assert!(file.filename.ends_with(".eml"), "{}", file.filename);
        assert!(!file.filename.contains(['/', '\u{202e}']), "{}", file.filename);
        assert_eq!(file.size, original.len() as u64);
        let path = file.path.clone();
        drop(file);
        assert!(!path.exists(), "the temporary copy is removed with the file");
    }
}
