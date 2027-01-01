//! Connected-account model projection and desktop host utilities.

use super::*;

fn mail_domain(address: &str) -> Option<&str> {
    let address = address.trim();
    if address.is_empty() || address.chars().any(char::is_whitespace) {
        return None;
    }
    let (local, domain) = address.rsplit_once('@')?;
    (!local.is_empty()
        && !local.contains('@')
        && !domain.is_empty()
        && !domain.contains('@')
        && !domain.starts_with('.')
        && !domain.ends_with('.'))
    .then_some(domain)
}

fn same_mail_transport(left: &AccountConfig, right: &AccountConfig) -> bool {
    left.imap_host.eq_ignore_ascii_case(&right.imap_host)
        && left.imap_port == right.imap_port
        && left.smtp_host.eq_ignore_ascii_case(&right.smtp_host)
        && left.smtp_port == right.smtp_port
        && left.settings.connection == right.settings.connection
}

/// Reuse transport details only when every manual IMAP account for the domain
/// agrees. Ambiguous configurations deliberately leave the new form untouched.
/// Settings shown in the "Advanced account options" form.
pub(super) fn advanced_options(
    connection: &rustmail_core::models::MailConnectionSettings,
    display_name: Option<&str>,
) -> AdvancedOptions {
    AdvancedOptions {
        display_name: display_name.unwrap_or_default().into(),
        imap_auth: connection.imap_auth.as_str().into(),
        client_certificate_pem: connection.client_certificate_pem.clone().into(),
        client_key_pem: Default::default(),
        accept_invalid_certs: connection.accept_invalid_certs,
        proxy: connection.proxy.as_str().into(),
        proxy_host: connection.proxy_host.clone().into(),
        proxy_port: if connection.proxy_port == 0 {
            "".into()
        } else {
            connection.proxy_port.to_string().into()
        },
        proxy_username: connection.proxy_username.clone().into(),
        proxy_password: Default::default(),
        smtp_auth: connection.smtp_auth.as_str().into(),
        smtp_username: connection.smtp_username.clone().into(),
        smtp_password: Default::default(),
        timeout_secs: if connection.timeout_secs == 0 {
            "".into()
        } else {
            connection.timeout_secs.to_string().into()
        },
        organization: connection.organization.clone().into(),
        extra_headers: connection.extra_headers.clone().into(),
        message_id_fqdn: connection.message_id_fqdn.clone().into(),
        max_connections: if connection.max_connections == 0 {
            "".into()
        } else {
            connection.max_connections.to_string().into()
        },
        subscribed_only: connection.imap_subscribed_only,
        skip_folders: connection.imap_skip_folders.join(", ").into(),
        sync_interval: if connection.sync_interval_minutes == 0 {
            "".into()
        } else {
            connection.sync_interval_minutes.to_string().into()
        },
        sent_folder: connection.sent_folder.clone().into(),
        drafts_folder: connection.drafts_folder.clone().into(),
        trash_folder: connection.trash_folder.clone().into(),
        spam_folder: connection.spam_folder.clone().into(),
        archive_folder: connection.archive_folder.clone().into(),
        local_path: connection.local_path.clone().into(),
        local_format: connection.local_format.as_str().into(),
        news_groups: connection.news_groups.clone().into(),
        news_group_choices: Default::default(),
        news_group_filter: Default::default(),
        news_groups_busy: false,
        news_groups_more: false,
        pop3_leave_on_server: connection.pop3_leave_on_server,
        pop3_delete_after_days: if connection.pop3_delete_after_days == 0 {
            "".into()
        } else {
            connection.pop3_delete_after_days.to_string().into()
        },
        pop3_max_size_kb: if connection.pop3_max_size_kb == 0 {
            "".into()
        } else {
            connection.pop3_max_size_kb.to_string().into()
        },
        pop3_before_smtp: connection.pop3_before_smtp,
    }
}

/// What was wrong with the advanced account options.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum AdvancedOptionsError {
    Timeout,
    Connections,
    SyncInterval,
    ProxyPort,
    ProxyHost,
    Pop3Days,
    Pop3Size,
}

impl AdvancedOptionsError {
    /// The status message to show; each is a catalog key of the interface.
    pub(super) fn message(&self) -> UiMessage {
        match self {
            Self::Timeout => {
                UiMessage::plain("Connection timeout must be between 1 and 600 seconds.")
            }
            Self::Connections => UiMessage::plain("Maximum connections must be between 1 and 20."),
            Self::SyncInterval => {
                UiMessage::plain("Check for mail every must be between 1 and 1440 minutes.")
            }
            Self::ProxyPort => UiMessage::plain("Proxy port must be between 1 and 65535."),
            Self::ProxyHost => {
                UiMessage::plain("Enter the proxy host and port, or set the proxy to None.")
            }
            Self::Pop3Days => UiMessage::plain("Delete after must be between 1 and 3650 days."),
            Self::Pop3Size => UiMessage::plain("Size limit must be between 1 and 1000000 KiB."),
        }
    }
}

/// The proxy typed into the advanced options of the account form, for a
/// Gmail or Outlook sign-in that starts from the same form. `None` when no
/// proxy is chosen. Only the proxy fields are read, so unrelated advanced
/// options cannot block the sign-in.
pub(super) fn sign_in_proxy(
    options: &AdvancedOptions,
) -> Result<Option<rustmail_core::exchange::ExchangeProxy>, AdvancedOptionsError> {
    let kind = rustmail_core::models::ProxyKind::parse(options.proxy.as_str()).unwrap_or_default();
    if kind == rustmail_core::models::ProxyKind::None {
        return Ok(None);
    }
    // The computer's own proxy needs no address here.
    if kind == rustmail_core::models::ProxyKind::System {
        return Ok(Some(rustmail_core::exchange::ExchangeProxy {
            kind,
            ..Default::default()
        }));
    }
    let host = options.proxy_host.trim().to_owned();
    let port = match options.proxy_port.trim() {
        "" => 0,
        value => value
            .parse::<u16>()
            .ok()
            .filter(|port| *port > 0)
            .ok_or(AdvancedOptionsError::ProxyPort)?,
    };
    if host.is_empty() || port == 0 {
        return Err(AdvancedOptionsError::ProxyHost);
    }
    Ok(Some(rustmail_core::exchange::ExchangeProxy {
        kind,
        host,
        port,
        username: options.proxy_username.trim().to_owned(),
        password: rustmail_core::models::SecretString::new(options.proxy_password.to_string()),
    }))
}

/// Fold the form back into connection settings. An unparseable timeout is
/// rejected rather than silently replaced.
pub(super) fn apply_advanced_options(
    options: &AdvancedOptions,
    connection: &mut rustmail_core::models::MailConnectionSettings,
) -> Result<(), AdvancedOptionsError> {
    connection.smtp_auth =
        rustmail_core::models::SmtpAuthMethod::parse(options.smtp_auth.as_str()).unwrap_or_default();
    connection.smtp_username = options.smtp_username.trim().to_owned();
    connection.timeout_secs = match options.timeout_secs.trim() {
        "" => 0,
        value => match value.parse::<u32>() {
            Ok(seconds) if (1..=600).contains(&seconds) => seconds,
            _ => return Err(AdvancedOptionsError::Timeout),
        },
    };
    connection.max_connections = match options.max_connections.trim() {
        "" => 0,
        value => match value.parse::<u32>() {
            Ok(limit) if (1..=rustmail_core::imap::MAX_CONNECTIONS_LIMIT).contains(&limit) => limit,
            _ => return Err(AdvancedOptionsError::Connections),
        },
    };
    connection.imap_subscribed_only = options.subscribed_only;
    connection.imap_skip_folders = options
        .skip_folders
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .take(100)
        .collect();
    connection.sync_interval_minutes = match options.sync_interval.trim() {
        "" => 0,
        value => match value.parse::<u32>() {
            Ok(minutes) if (1..=1440).contains(&minutes) => minutes,
            _ => return Err(AdvancedOptionsError::SyncInterval),
        },
    };
    connection.sent_folder = options.sent_folder.trim().to_owned();
    connection.drafts_folder = options.drafts_folder.trim().to_owned();
    connection.trash_folder = options.trash_folder.trim().to_owned();
    connection.spam_folder = options.spam_folder.trim().to_owned();
    connection.archive_folder = options.archive_folder.trim().to_owned();
    connection.imap_auth =
        rustmail_core::models::ImapAuthMethod::parse(options.imap_auth.as_str()).unwrap_or_default();
    connection.client_certificate_pem = options.client_certificate_pem.trim().to_owned();
    connection.proxy =
        rustmail_core::models::ProxyKind::parse(options.proxy.as_str()).unwrap_or_default();
    connection.accept_invalid_certs = options.accept_invalid_certs;
    connection.proxy_host = options.proxy_host.trim().to_owned();
    connection.proxy_port = match options.proxy_port.trim() {
        "" => 0,
        value => value
            .parse::<u16>()
            .ok()
            .filter(|port| *port > 0)
            .ok_or(AdvancedOptionsError::ProxyPort)?,
    };
    connection.proxy_username = options.proxy_username.trim().to_owned();
    connection.proxy_password =
        rustmail_core::models::SecretString::new(options.proxy_password.to_string());
    if connection.proxy == rustmail_core::models::ProxyKind::None {
        connection.proxy_username.clear();
        connection.proxy_password = Default::default();
    }
    // The computer's own proxy: no address, no login of ours.
    if connection.proxy == rustmail_core::models::ProxyKind::System {
        connection.proxy_host.clear();
        connection.proxy_port = 0;
        connection.proxy_username.clear();
        connection.proxy_password = Default::default();
    }
    if !matches!(
        connection.proxy,
        rustmail_core::models::ProxyKind::None | rustmail_core::models::ProxyKind::System
    ) && (connection.proxy_host.is_empty() || connection.proxy_port == 0)
    {
        return Err(AdvancedOptionsError::ProxyHost);
    }
    connection.organization = options.organization.trim().to_owned();
    connection.extra_headers = options.extra_headers.trim().to_owned();
    connection.message_id_fqdn = options.message_id_fqdn.trim().to_owned();
    connection.local_path = options.local_path.trim().to_owned();
    connection.news_groups = options.news_groups.trim().to_owned();
    connection.pop3_leave_on_server = options.pop3_leave_on_server;
    connection.pop3_before_smtp = options.pop3_before_smtp;
    connection.pop3_delete_after_days = match options.pop3_delete_after_days.trim() {
        "" => 0,
        value => match value.parse::<u32>() {
            Ok(days) if (1..=3650).contains(&days) => days,
            _ => return Err(AdvancedOptionsError::Pop3Days),
        },
    };
    connection.pop3_max_size_kb = match options.pop3_max_size_kb.trim() {
        "" => 0,
        value => match value.parse::<u32>() {
            Ok(size) if (1..=1_000_000).contains(&size) => size,
            _ => return Err(AdvancedOptionsError::Pop3Size),
        },
    };
    connection.local_format = match options.local_format.as_str() {
        "mbox" => rustmail_core::models::LocalFormat::Mbox,
        "mh" => rustmail_core::models::LocalFormat::Mh,
        _ => rustmail_core::models::LocalFormat::Maildir,
    };
    Ok(())
}

pub(super) fn reusable_mail_transport<'a>(
    configs: &'a [AccountConfig],
    address: &str,
) -> Option<&'a AccountConfig> {
    let domain = mail_domain(address)?;
    let mut matches = configs.iter().filter(|config| {
        config.provider == Provider::Imap
            && config.mail_protocol == MailProtocol::Imap
            && mail_domain(&config.email)
                .is_some_and(|candidate| candidate.eq_ignore_ascii_case(domain))
    });
    let first = matches.next()?;
    matches
        .all(|candidate| same_mail_transport(first, candidate))
        .then_some(first)
}

pub(super) struct AccountRemovalUpdate {
    pub account_id: i64,
    pub removed: bool,
    pub scope: Scope,
    pub query: String,
    pub metadata: Option<mail::MailMetadata>,
    pub page: Option<mail::MailPage>,
    pub calendar_month: NaiveDate,
    pub calendar_events: Option<Vec<calendar::LocalCalendarEvent>>,
    pub calendar_sources: Option<Vec<calendar::LocalCalendarSource>>,
}

pub(super) fn account_was_removed(
    account_id: i64,
    result: &Result<(), String>,
    snapshot: Option<&mail::AccountSnapshot>,
) -> bool {
    result.is_ok()
        || snapshot.is_some_and(|snapshot| {
            !snapshot
                .accounts
                .iter()
                .any(|account| account.id == account_id)
        })
}

pub(super) fn snapshot_is_current(state: &Rc<RefCell<InboxState>>, revision: u64) -> bool {
    state
        .borrow()
        .core
        .as_ref()
        .is_some_and(|core| core.account_revision() == revision)
}

/// Whether the selected scope shows only mail of `account_id`.
pub(super) fn account_owns_scope(state: &InboxState, account_id: i64) -> bool {
    match state.scope {
        Scope::Account {
            account_id: owner, ..
        } => owner == account_id,
        Scope::Folder(_) => state
            .mailboxes
            .iter()
            .any(|mailbox| mailbox.account_id == account_id && mailbox.scope == Some(state.scope)),
        Scope::Label { id, .. } => state
            .labels
            .iter()
            .any(|label| label.id == id && label.owner_account_id == Some(account_id)),
        Scope::Unified(_) | Scope::Important | Scope::Other | Scope::Tasks(_) => false,
    }
}

/// Apply the local half of deletion before projecting any account or mail
/// models. Even if reloading fails after deletion, no deleted rows survive.
pub(super) fn reconcile_removed_account(state: &mut InboxState, account_id: i64) {
    let selection_removed = account_owns_scope(state, account_id);
    if state
        .messages
        .iter()
        .any(|message| message.account_id == account_id && Some(message.id) == state.selected_id)
    {
        state.selected_id = None;
        state.preview_closed = true;
        state.remote_images_override_id = None;
    }
    state
        .messages
        .retain(|message| message.account_id != account_id);
    state
        .mailboxes
        .retain(|mailbox| mailbox.account_id != account_id);
    let accounts = std::mem::take(&mut state.connected_accounts)
        .into_iter()
        .filter(|account| account.id != account_id)
        .collect();
    // Paging and the worker generation are reset below either way.
    let _ = state.set_connected_accounts(accounts);
    if selection_removed {
        state.set_scope(Scope::UNIFIED_INBOX);
    }
    state
        .account_configs
        .retain(|config| config.id != account_id);
    state.account_presentation.remove_account(account_id);
    state
        .calendar_connections
        .retain(|connection| connection.account_id != account_id);
    state.calendar_errors.remove(&account_id);
    state.profile_avatar_images.remove(&account_id);
    state.profile_avatar_missing.remove(&account_id);
    state.profile_avatar_pending.remove(&account_id);
    state.initialized_sidebar_accounts.remove(&account_id);
    state
        .collapsed_sidebar_sections
        .remove(&format!("account:{account_id}"));
    state
        .collapsed_sidebar_sections
        .remove(&format!("account-labels:{account_id}"));
    state.collapsed_folder_ids.retain(|id| {
        state
            .mailboxes
            .iter()
            .any(|mailbox| mailbox.folder_id == *id)
    });
    state.initialized_sidebar_folders.retain(|id| {
        state
            .mailboxes
            .iter()
            .any(|mailbox| mailbox.folder_id == *id)
    });
    state.checked_ids.clear();
    state.next_cursor = None;
    state.page = 1;
    state.inbox_count = 0;
    for mailbox in &mut state.unified_mailboxes {
        mailbox.count.clear();
    }
    if state.connected_accounts.is_empty() {
        state.messages.clear();
        state.mailboxes.clear();
        state.unified_mailboxes.clear();
        state.labels.clear();
        state.set_scope(Scope::UNIFIED_INBOX);
        state.query.clear();
        state.selected_id = None;
    }
    mail_work::invalidate(state);
}

#[allow(
    clippy::too_many_arguments,
    reason = "Projects the independently loaded account, connection, avatar, and presentation data into one UI model."
)]
pub(super) fn apply_connected_accounts(
    app: &AppWindow,
    accounts: &[Account],
    configs: &[AccountConfig],
    calendar_connections: &[CalendarConnection],
    carddav_connections: &[CardDavConnection],
    calendar_errors: &HashMap<i64, String>,
    avatars: &HashMap<i64, ProfileAvatarImages>,
    presentation: &AccountPresentationSettings,
) {
    app.set_mail_fetching(accounts.iter().any(|account| account.sync_state == "syncing"));
    if rustmail_core::qubes::is_qubes() {
        // The line in the mail list says so while no network qube is attached.
        app.global::<QubesUi>()
            .set_no_network(!rustmail_core::qubes::has_network());
    }
    // The time of the last clean sync lives only in the rows (set by
    // `apply_account_states`); keep it when the rows are built again.
    let last_synced: HashMap<i32, slint::SharedString> = connected_account_rows(app)
        .into_iter()
        .filter(|row| !row.last_synced.is_empty())
        .map(|row| (row.id, row.last_synced))
        .collect();
    let folders_synced: HashMap<i32, i32> = connected_account_rows(app)
        .into_iter()
        .filter(|row| row.folders_synced > 0)
        .map(|row| (row.id, row.folders_synced))
        .collect();
    let messages_stored: HashMap<i32, i32> = connected_account_rows(app)
        .into_iter()
        .filter(|row| row.messages_stored > 0)
        .map(|row| (row.id, row.messages_stored))
        .collect();
    let pending_changes: HashMap<i32, i32> = connected_account_rows(app)
        .into_iter()
        .filter(|row| row.pending_changes > 0)
        .map(|row| (row.id, row.pending_changes))
        .collect();
    let configs: HashMap<i64, &AccountConfig> =
        configs.iter().map(|config| (config.id, config)).collect();
    let calendar_connections: HashMap<i64, &CalendarConnection> = calendar_connections
        .iter()
        .map(|connection| (connection.account_id, connection))
        .collect();
    let carddav_connections: HashMap<i64, &CardDavConnection> = carddav_connections
        .iter()
        .map(|connection| (connection.account_id, connection))
        .collect();
    let rows = accounts
        .iter()
        .filter_map(|account| {
            let config = configs.get(&account.id)?;
            let name = account
                .display_name
                .as_ref()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or(&account.email)
                .clone();
            let avatar = avatars.get(&account.id);
            let calendar = calendar_connections.get(&account.id);
            let carddav = carddav_connections.get(&account.id);
            let profile = presentation.profile(account.id);
            Some(AccountRow {
                id: i32::try_from(account.id).ok()?,
                drag_key: account.id.to_string().into(),
                name: name.clone().into(),
                email: account.email.clone().into(),
                provider: account.provider.as_str().to_owned().into(),
                mail_protocol: account.mail_protocol.as_str().to_owned().into(),
                status: account.sync_state.clone().into(),
                last_synced: i32::try_from(account.id)
                    .ok()
                    .and_then(|id| last_synced.get(&id).cloned())
                    .unwrap_or_default(),
                next_check: rustmail_core::sync::engine::next_check_at(account.id)
                    .and_then(chrono::DateTime::from_timestamp_millis)
                    .map(|at| crate::date_style::time(&at.with_timezone(&chrono::Local)))
                    .unwrap_or_default()
                    .into(),
                folders_synced: i32::try_from(account.id)
                    .ok()
                    .and_then(|id| folders_synced.get(&id).copied())
                    .unwrap_or_default(),
                messages_stored: i32::try_from(account.id)
                    .ok()
                    .and_then(|id| messages_stored.get(&id).copied())
                    .unwrap_or_default(),
                pending_changes: i32::try_from(account.id)
                    .ok()
                    .and_then(|id| pending_changes.get(&id).copied())
                    .unwrap_or_default(),
                sync_error: account.sync_error.clone().unwrap_or_default().into(),
                initials: avatar_initials(&name).into(),
                avatar: avatar
                    .map(|images| slint_image(&images.regular))
                    .unwrap_or_default(),
                avatar_small: avatar
                    .map(|images| slint_image(&images.small))
                    .unwrap_or_default(),
                has_avatar: avatar.is_some(),
                profile_id: profile
                    .map(|profile| profile.id.clone())
                    .unwrap_or_default()
                    .into(),
                profile_name: profile
                    .map(|profile| profile.name.clone())
                    .unwrap_or_default()
                    .into(),
                profile_color: presentation.marker_color(account.id),
                has_profile: profile.is_some(),
                has_account_color: presentation.has_account_color(account.id),
                username: config.username.clone().into(),
                jmap_url: config.jmap_url.clone().into(),
                advanced: advanced_options(&config.settings.connection, account.display_name.as_deref()),
                imap_security: config.settings.connection.imap_security.as_str().into(),
                smtp_security: config.settings.connection.smtp_security.as_str().into(),
                trusted_certificate_pem: config
                    .settings
                    .connection
                    .trusted_certificate_pem
                    .clone()
                    .into(),
                imap_host: if config.mail_protocol == MailProtocol::ActiveSync {
                    config.settings.connection.activesync.server.clone().into()
                } else {
                    config.imap_host.clone().into()
                },
                imap_port: config.imap_port.to_string().into(),
                smtp_host: config.smtp_host.clone().into(),
                // No mail server yet: offer the usual port.
                smtp_port: if config.smtp_host.is_empty() {
                    "465".into()
                } else {
                    config.smtp_port.to_string().into()
                },
                mail_history: config.settings.mail_history.as_str().into(),
                sent_copy_policy: config.settings.sent_copy_policy.as_str().into(),
                local_copy_options: !config.settings.connection.is_local()
                    && !config.settings.connection.news
                    && !config.settings.connection.pop3,
                keep_missing: config.settings.keep_missing,
                search_server: config.settings.search_server,
                calendar_connected: calendar.is_some(),
                calendar_enabled: calendar.is_some_and(|connection| connection.enabled),
                calendar_status: calendar
                    .and_then(|connection| connection.last_error.clone())
                    .or_else(|| calendar_errors.get(&account.id).cloned())
                    .unwrap_or_default()
                    .into(),
                caldav_url: calendar
                    .filter(|connection| connection.kind == "generic")
                    .map(|connection| connection.base_url.clone())
                    .unwrap_or_default()
                    .into(),
                caldav_username: calendar
                    .filter(|connection| connection.kind == "generic")
                    .map(|connection| connection.username.clone())
                    .unwrap_or_else(|| config.username.clone())
                    .into(),
                carddav_connected: carddav.is_some(),
                carddav_enabled: carddav.is_some_and(|connection| connection.enabled),
                carddav_status: carddav
                    .and_then(|connection| connection.last_error.clone())
                    .unwrap_or_default()
                    .into(),
                carddav_url: carddav
                    .map(|connection| connection.base_url.clone())
                    .unwrap_or_default()
                    .into(),
                carddav_username: carddav
                    .map(|connection| connection.username.clone())
                    .unwrap_or_else(|| config.username.clone())
                    .into(),
            })
        })
        .collect::<Vec<_>>();
    apply_connected_account_rows(app, rows);
    let known_accounts = accounts
        .iter()
        .map(|account| account.id)
        .collect::<HashSet<_>>();
    app.set_mail_profiles(ModelRc::new(VecModel::from(
        presentation
            .profiles
            .iter()
            .map(|profile| MailProfileRow {
                id: profile.id.clone().into(),
                name: profile.name.clone().into(),
                color: parse_marker_color(&profile.color)
                    .unwrap_or_else(|| slint::Color::from_rgb_u8(107, 114, 128)),
                account_count: i32::try_from(
                    profile
                        .account_ids
                        .iter()
                        .filter(|account_id| known_accounts.contains(account_id))
                        .count(),
                )
                .unwrap_or(i32::MAX),
            })
            .collect::<Vec<_>>(),
    )));
    app.set_show_account_markers(presentation.show_markers);
}

pub(super) fn refresh_connected_accounts(app: &AppWindow, state: &Rc<RefCell<InboxState>>) {
    let state = state.borrow();
    apply_connected_accounts(
        app,
        &state.connected_accounts,
        &state.account_configs,
        &state.calendar_connections,
        &state.carddav_connections,
        &state.calendar_errors,
        &state.profile_avatar_images,
        &state.account_presentation,
    );
    drop(state);
    app.global::<AccountMailPreferences>()
        .invoke_context_changed();
    app.global::<FilesUi>().invoke_context_changed();
    app.global::<UserActions>().invoke_context_changed();
    app.global::<FilterRules>().invoke_context_changed();
}

pub(super) fn update_connected_accounts(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &tokio::runtime::Runtime,
    accounts: Vec<Account>,
    configs: Vec<AccountConfig>,
) {
    let scope_changed = {
        let mut state = state.borrow_mut();
        let previous_urls = state
            .connected_accounts
            .iter()
            .map(|account| (account.id, account.avatar_url.clone()))
            .collect::<HashMap<_, _>>();
        let current_urls = accounts
            .iter()
            .map(|account| (account.id, account.avatar_url.clone()))
            .collect::<HashMap<_, _>>();
        let unchanged = |account_id: &i64| {
            current_urls.get(account_id) == previous_urls.get(account_id)
                && current_urls
                    .get(account_id)
                    .and_then(Option::as_ref)
                    .is_some()
        };
        state.profile_avatar_images.retain(|id, _| unchanged(id));
        state.profile_avatar_missing.retain(unchanged);
        state.profile_avatar_pending.retain(unchanged);
        state.account_configs = configs;
        state.set_connected_accounts(accounts)
    };
    refresh_connected_accounts(app, state);
    // Adding or removing an account can make the selected mailbox invisible.
    // Reload as a navigation so pages for the previous selection are retired.
    if scope_changed {
        {
            let mut state = state.borrow_mut();
            state.page = 1;
            state.next_cursor = None;
            state.checked_ids.clear();
        }
        if let Err(error) = refresh_from_source(app, state, runtime, false, &[]) {
            app.set_render_status(UiMessage::detail("Mail refresh failed: {}", error));
        }
    }
    refresh_sidebar(state);
    schedule_profile_avatar_fetches(app, state, runtime);
    schedule_folder_counts(app, state, runtime);
    schedule_pending_counts(app, state, runtime);
}

/// Counts each account's synced folders in the background and shows them in
/// the account rows (Settings > Accounts).
pub(super) fn schedule_folder_counts(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &tokio::runtime::Runtime,
) {
    let Some(core) = state.borrow().core.as_ref().map(|c| c.file_core()) else {
        return;
    };
    let weak = app.as_weak();
    runtime.spawn(async move {
        let Ok(counts) = core.synced_folder_counts().await else {
            return;
        };
        let totals = core.stored_message_counts().await.unwrap_or_default();
        let _ = weak.upgrade_in_event_loop(move |app| {
            let model = app.get_connected_accounts();
            for index in 0..model.row_count() {
                if let Some(mut row) = model.row_data(index) {
                    let count = counts.get(&i64::from(row.id)).copied().unwrap_or(0);
                    let count = i32::try_from(count).unwrap_or(i32::MAX);
                    let total = totals.get(&i64::from(row.id)).copied().unwrap_or(0);
                    let total = i32::try_from(total).unwrap_or(i32::MAX);
                    if row.folders_synced != count || row.messages_stored != total {
                        row.folders_synced = count;
                        row.messages_stored = total;
                        model.set_row_data(index, row);
                    }
                }
            }
        });
    });
}

/// Counts the changes each account has waiting to reach its server (so that
/// "Offline · 3 changes waiting" can say so) and shows them in the account rows.
pub(super) fn schedule_pending_counts(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &tokio::runtime::Runtime,
) {
    let Some(core) = state.borrow().core.as_ref().map(|c| c.file_core()) else {
        return;
    };
    let ids: Vec<i32> = connected_account_rows(app).iter().map(|row| row.id).collect();
    let weak = app.as_weak();
    runtime.spawn(async move {
        let mut counts = Vec::with_capacity(ids.len());
        for id in ids {
            let waiting = core.pending_changes(Some(i64::from(id))).await.unwrap_or(0);
            counts.push((id, i32::try_from(waiting).unwrap_or(i32::MAX)));
        }
        let _ = weak.upgrade_in_event_loop(move |app| {
            let model = app.get_connected_accounts();
            for index in 0..model.row_count() {
                if let Some(mut row) = model.row_data(index)
                    && let Some((_, waiting)) = counts.iter().find(|(id, _)| *id == row.id)
                    && row.pending_changes != *waiting
                {
                    row.pending_changes = *waiting;
                    model.set_row_data(index, row);
                }
            }
        });
    });
}

pub(super) fn connected_account_rows(app: &AppWindow) -> Vec<AccountRow> {
    let model = app.get_connected_accounts();
    (0..model.row_count())
        .filter_map(|index| model.row_data(index))
        .collect()
}

pub(super) fn apply_connected_account_rows(app: &AppWindow, rows: Vec<AccountRow>) {
    let selected = rows
        .iter()
        .find(|account| account.id == app.get_compose_account_id())
        .or_else(|| rows.first());
    if let Some(account) = selected {
        app.set_compose_account_id(account.id);
        app.set_compose_from_label(if account.name == account.email {
            account.email.clone()
        } else {
            format!("{}  <{}>", account.name, account.email).into()
        });
    } else {
        app.set_compose_account_id(-1);
        app.set_compose_from_label(app.global::<I18n>().invoke_no_connected_account());
    }
    app.set_connected_accounts(ModelRc::new(VecModel::from(rows)));
}

/// The time the refresh button reports for a failed fetch: the time of the new
/// failure, the old one while an account still has an error, none once no
/// account has one. `None` leaves the shown text as it is.
fn failed_sync_text(
    new_failure: bool,
    any_error: bool,
    shown: &str,
    now: &str,
) -> Option<String> {
    if new_failure {
        Some(now.to_owned())
    } else if !any_error && !shown.is_empty() {
        Some(String::new())
    } else {
        None
    }
}

/// Whether a sync that just ended counts as the account's "last synced" time:
/// only a clean one (a folder or a calendar that failed keeps the old time).
fn sync_ended_clean(error: Option<&str>) -> bool {
    error.is_none()
}

pub(super) fn apply_account_states(
    app: &AppWindow,
    inbox_state: &Rc<RefCell<InboxState>>,
    states: &HashMap<i64, (String, Option<String>)>,
) {
    let mut state_guard = inbox_state.borrow_mut();
    let mut changed = false;
    let mut finished_sync = false;
    let mut failed_sync = false;
    // Accounts whose sync just ended without an error.
    let mut synced_clean: Vec<i32> = Vec::new();
    for account in &mut state_guard.connected_accounts {
        if let Some((sync_state, sync_error)) = states.get(&account.id) {
            if account.sync_state != *sync_state {
                if account.sync_state == "syncing" && sync_state == "idle" {
                    finished_sync = true;
                    if sync_ended_clean(sync_error.as_deref())
                        && let Ok(id) = i32::try_from(account.id)
                    {
                        synced_clean.push(id);
                    }
                }
                account.sync_state.clone_from(sync_state);
                changed = true;
            }
            if account.sync_error != *sync_error {
                failed_sync |= sync_error.is_some();
                account.sync_error.clone_from(sync_error);
                changed = true;
            }
        }
    }
    if finished_sync {
        let now = chrono::Local::now();
        state_guard.last_mail_sync_ms = Some(now.timestamp_millis());
        app.set_last_sync_text(crate::date_style::time(&now).into());
    }
    // A failed fetch is shown on the refresh button until a later one works.
    let any_error = state_guard
        .connected_accounts
        .iter()
        .any(|account| account.sync_error.is_some());
    let failed_text = failed_sync_text(
        failed_sync,
        any_error,
        &app.get_last_sync_failed_text(),
        &crate::date_style::time(&chrono::Local::now()),
    );
    if let Some(text) = failed_text {
        app.set_last_sync_failed_text(text.into());
    }
    drop(state_guard);
    if changed {
        refresh_connected_accounts(app, inbox_state);
    }
    if !synced_clean.is_empty() {
        let at = slint::SharedString::from(crate::date_style::time(&chrono::Local::now()));
        let model = app.get_connected_accounts();
        for index in 0..model.row_count() {
            if let Some(mut row) = model.row_data(index)
                && synced_clean.contains(&row.id)
            {
                row.last_synced = at.clone();
                model.set_row_data(index, row);
            }
        }
    }
}

pub(super) fn reorder_connected_account_rows(
    app: &AppWindow,
    source_id: i64,
    target_id: i64,
    after: bool,
) -> bool {
    let mut rows = connected_account_rows(app);
    let Some(source_index) = rows
        .iter()
        .position(|account| i64::from(account.id) == source_id)
    else {
        return false;
    };
    let source = rows.remove(source_index);
    let Some(target_index) = rows
        .iter()
        .position(|account| i64::from(account.id) == target_id)
    else {
        return false;
    };
    rows.insert(target_index + usize::from(after), source);
    apply_connected_account_rows(app, rows);
    true
}

pub(super) fn print_selected_message(state: &Rc<RefCell<InboxState>>) -> Result<(), String> {
    let html = {
        let state = state.borrow();
        let selected_id = state
            .selected_id
            .ok_or_else(|| "no message is selected".to_owned())?;
        let selected = state
            .conversation_messages
            .get(state.conversation_selected_index)
            .filter(|_| state.conversation_owner_id == Some(selected_id))
            .or_else(|| {
                state
                    .messages
                    .iter()
                    .find(|message| message.id == selected_id)
            });
        selected
            .and_then(|message| message.html.clone())
            .ok_or_else(|| "message body is not ready".to_owned())?
    };
    let printable = crate::email_document::export_html(&html, true);
    open_temporary_html("rustmail-print-", &printable)
}

pub(super) fn open_selected_message_in_browser(
    state: &Rc<RefCell<InboxState>>,
) -> Result<(), String> {
    let html = {
        let state = state.borrow();
        let selected_id = state
            .selected_id
            .ok_or_else(|| "no message is selected".to_owned())?;
        let message = state
            .conversation_messages
            .get(state.conversation_selected_index)
            .filter(|_| state.conversation_owner_id == Some(selected_id))
            .or_else(|| {
                state
                    .messages
                    .iter()
                    .find(|message| message.id == selected_id)
            })
            .ok_or_else(|| "selected message is no longer available".to_owned())?;
        message.html.clone().unwrap_or_else(|| {
            let preview = display_preview(&message.preview);
            format!(
                "<html><body style=\"font-family:Inter,sans-serif;padding:32px;line-height:1.6;color:#303348\"><p>{preview}</p></body></html>"
            )
        })
    };
    open_temporary_html(
        "rustmail-message-",
        &crate::email_document::export_html(&html, false),
    )
}

/// Materialize browser/print HTML without a predictable path or permissive
/// mode, then remove it after the browser has had ample time to load it.
fn open_temporary_html(prefix: &str, html: &str) -> Result<(), String> {
    use std::io::Write;

    let mut file = tempfile::Builder::new()
        .prefix(prefix)
        .suffix(".html")
        .tempfile()
        .map_err(|error| error.to_string())?;
    file.write_all(html.as_bytes())
        .and_then(|_| file.flush())
        .map_err(|error| error.to_string())?;
    let (_file, path) = file.keep().map_err(|error| error.error.to_string())?;
    let url = reqwest::Url::from_file_path(&path)
        .map_err(|()| "could not convert the temporary HTML path to a URL".to_owned())?;
    if let Err(error) = webbrowser::open(url.as_str()) {
        let _ = std::fs::remove_file(path);
        return Err(error.to_string());
    }
    let _ = std::thread::Builder::new()
        .name("rustmail-temp-cleanup".into())
        .spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(10 * 60));
            let _ = std::fs::remove_file(path);
        });
    Ok(())
}

pub(super) fn normalize_appimage_environment() {
    let Ok(xdg_data_dirs) = std::env::var("XDG_DATA_DIRS") else {
        return;
    };

    // Older cargo-appimage launchers can accidentally include the variable
    // name in its value. Let desktop/font discovery fall back to the host's
    // normal search paths instead of feeding that malformed value to Slint.
    if xdg_data_dirs.starts_with("XDG_DATA_DIRS=") {
        // SAFETY: `run` calls this before backend selection, the Tokio runtime,
        // or any application worker thread exists, so no concurrent environment
        // access can race this process-wide mutation.
        unsafe { std::env::remove_var("XDG_DATA_DIRS") };
    }
}

#[cfg(test)]
mod mail_transport_suggestion_tests {
    use super::*;

    fn config(id: i64, email: &str, imap_host: &str, smtp_host: &str) -> AccountConfig {
        AccountConfig {
            id,
            email: email.into(),
            display_name: None,
            avatar_url: None,
            provider: Provider::Imap,
            auth_kind: rustmail_core::models::AuthKind::Password,
            mail_protocol: MailProtocol::Imap,
            username: email.into(),
            jmap_url: String::new(),
            jmap_account_id: None,
            imap_host: imap_host.into(),
            imap_port: 993,
            smtp_host: smtp_host.into(),
            smtp_port: 465,
            settings: Default::default(),
        }
    }

    #[test]
    fn reuses_the_unique_transport_for_a_matching_domain() {
        let configs = vec![config(
            1,
            "first@Example.com",
            "imap.example.com",
            "smtp.example.com",
        )];
        let suggestion = reusable_mail_transport(&configs, "second@example.COM").unwrap();
        assert_eq!(suggestion.imap_host, "imap.example.com");
        assert_eq!(suggestion.smtp_host, "smtp.example.com");
    }

    #[test]
    fn leaves_ambiguous_or_incomplete_addresses_untouched() {
        let configs = vec![
            config(
                1,
                "first@example.com",
                "imap-a.example.com",
                "smtp.example.com",
            ),
            config(
                2,
                "other@example.com",
                "imap-b.example.com",
                "smtp.example.com",
            ),
        ];
        assert!(reusable_mail_transport(&configs, "new@example.com").is_none());
        assert!(reusable_mail_transport(&configs, "new@").is_none());
    }
}

#[cfg(test)]
mod advanced_option_tests {
    use super::*;

    #[test]
    fn pop3_options_round_trip_and_reject_bad_numbers() {
        let mut connection = rustmail_core::models::MailConnectionSettings::default();
        let mut options = advanced_options(&connection, None);
        assert!(!options.pop3_leave_on_server);
        assert_eq!(options.pop3_delete_after_days.as_str(), "");
        options.pop3_leave_on_server = true;
        options.pop3_delete_after_days = " 14 ".into();
        options.pop3_max_size_kb = "2048".into();
        options.pop3_before_smtp = true;
        apply_advanced_options(&options, &mut connection).unwrap();
        assert!(connection.pop3_leave_on_server && connection.pop3_before_smtp);
        assert_eq!(connection.pop3_delete_after_days, 14);
        assert_eq!(connection.pop3_max_size_kb, 2048);
        let shown = advanced_options(&connection, None);
        assert_eq!(shown.pop3_delete_after_days.as_str(), "14");
        assert_eq!(shown.pop3_max_size_kb.as_str(), "2048");
        // Empty means "never" / "no limit"; nonsense is refused, not dropped.
        options.pop3_delete_after_days = "".into();
        options.pop3_max_size_kb = "".into();
        apply_advanced_options(&options, &mut connection).unwrap();
        assert_eq!(connection.pop3_delete_after_days, 0);
        assert_eq!(connection.pop3_max_size_kb, 0);
        options.pop3_delete_after_days = "0".into();
        assert_eq!(
            apply_advanced_options(&options, &mut connection),
            Err(AdvancedOptionsError::Pop3Days)
        );
        options.pop3_delete_after_days = "".into();
        options.pop3_max_size_kb = "many".into();
        assert_eq!(
            apply_advanced_options(&options, &mut connection),
            Err(AdvancedOptionsError::Pop3Size)
        );
    }

    #[test]
    fn the_system_proxy_needs_no_address_and_forgets_what_was_typed() {
        let mut connection = rustmail_core::models::MailConnectionSettings::default();
        let mut options = advanced_options(&connection, None);
        options.proxy = "system".into();
        options.proxy_host = "typed.example".into();
        options.proxy_port = "3128".into();
        options.proxy_username = "ben".into();
        apply_advanced_options(&options, &mut connection).unwrap();
        assert_eq!(connection.proxy, rustmail_core::models::ProxyKind::System);
        assert!(connection.proxy_host.is_empty() && connection.proxy_port == 0);
        assert!(connection.proxy_username.is_empty());
        assert_eq!(advanced_options(&connection, None).proxy.as_str(), "system");
        // A sign-in started from the same form carries the kind and no address.
        let proxy = sign_in_proxy(&options).unwrap().unwrap();
        assert_eq!(proxy.kind, rustmail_core::models::ProxyKind::System);
        assert!(proxy.host.is_empty());
        // The other kinds still need one.
        options.proxy = "http".into();
        options.proxy_host = "".into();
        assert!(apply_advanced_options(&options, &mut connection).is_err());
    }

    #[test]
    fn advanced_options_round_trip_and_reject_bad_numbers() {
        let mut connection = rustmail_core::models::MailConnectionSettings::default();
        let mut options = advanced_options(&connection, None);
        assert_eq!(options.max_connections.as_str(), "");
        options.max_connections = "3".into();
        options.sync_interval = "20".into();
        options.timeout_secs = "45".into();
        options.sent_folder = " INBOX.Sent ".into();
        options.smtp_auth = "login".into();
        apply_advanced_options(&options, &mut connection).unwrap();
        assert_eq!(connection.max_connections, 3);
        assert_eq!(connection.sync_interval_minutes, 20);
        assert_eq!(advanced_options(&connection, None).sync_interval.as_str(), "20");
        options.sync_interval = "0".into();
        assert!(apply_advanced_options(&options, &mut connection).is_err());
        options.sync_interval = "".into();
        apply_advanced_options(&options, &mut connection).unwrap();
        assert_eq!(connection.sync_interval_minutes, 0);
        options.sync_interval = "20".into();
        apply_advanced_options(&options, &mut connection).unwrap();
        assert_eq!(connection.timeout_secs, 45);
        assert_eq!(connection.sent_folder, "INBOX.Sent");
        assert_eq!(advanced_options(&connection, None).smtp_auth.as_str(), "login");

        options.proxy = "socks5".into();
        assert!(apply_advanced_options(&options, &mut connection).is_err(), "proxy needs a host");
        options.proxy_host = "127.0.0.1".into();
        options.proxy_port = "1080".into();
        options.imap_auth = "plain".into();
        options.client_certificate_pem = " CERT ".into();
        apply_advanced_options(&options, &mut connection).unwrap();
        assert_eq!(connection.proxy_port, 1080);
        assert_eq!(connection.imap_auth, rustmail_core::models::ImapAuthMethod::Plain);
        assert_eq!(connection.client_certificate_pem, "CERT");
        for (text, method) in [
            ("cram_md5", rustmail_core::models::ImapAuthMethod::CramMd5),
            ("digest_md5", rustmail_core::models::ImapAuthMethod::DigestMd5),
        ] {
            options.imap_auth = text.into();
            apply_advanced_options(&options, &mut connection).unwrap();
            assert_eq!(connection.imap_auth, method);
            assert_eq!(advanced_options(&connection, None).imap_auth.as_str(), text);
        }
        let shown = advanced_options(&connection, Some("Ada"));
        assert_eq!(shown.display_name.as_str(), "Ada");
        assert_eq!(shown.proxy.as_str(), "socks5");
        assert!(shown.client_key_pem.is_empty(), "the key is never shown again");
        options.proxy_username = " ben ".into();
        options.proxy_password = "sesame".into();
        apply_advanced_options(&options, &mut connection).unwrap();
        assert_eq!(connection.proxy_username, "ben");
        assert_eq!(connection.proxy_password.expose(), "sesame");
        assert_eq!(advanced_options(&connection, None).proxy_username.as_str(), "ben");
        assert!(advanced_options(&connection, None).proxy_password.is_empty(), "never shown again");
        options.proxy_port = "70000".into();
        assert!(apply_advanced_options(&options, &mut connection).is_err());
        options.proxy_port = "1080".into();

        for bad in ["0", "21", "x", "-1"] {
            options.max_connections = bad.into();
            assert!(apply_advanced_options(&options, &mut connection).is_err(), "{bad}");
        }
        options.max_connections = "".into();
        options.timeout_secs = "601".into();
        assert!(apply_advanced_options(&options, &mut connection).is_err());
    }
}

#[cfg(test)]
mod failed_sync_text_tests {
    use super::failed_sync_text;

    #[test]
    fn the_refresh_button_reports_a_failed_fetch_until_none_is_left() {
        // A new failure shows its time, replacing an older one.
        assert_eq!(failed_sync_text(true, true, "", "14:32").as_deref(), Some("14:32"));
        assert_eq!(failed_sync_text(true, true, "13:00", "14:32").as_deref(), Some("14:32"));
        // Still failing, nothing new: the shown time stays.
        assert_eq!(failed_sync_text(false, true, "14:32", "14:40"), None);
        // Every account recovered: the text is cleared.
        assert_eq!(failed_sync_text(false, false, "14:32", "14:40").as_deref(), Some(""));
        // Nothing wrong and nothing shown: nothing to do.
        assert_eq!(failed_sync_text(false, false, "", "14:40"), None);
    }
}

#[cfg(test)]
mod last_sync_tests {
    use super::sync_ended_clean;

    #[test]
    fn only_a_clean_sync_moves_the_last_synced_time() {
        assert!(sync_ended_clean(None));
        assert!(!sync_ended_clean(Some("reading folder \"Sent Items\": boom")));
    }
}
