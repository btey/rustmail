//! Settings preference callback wiring.
//!
//! These callbacks share one lifecycle and persistence boundary: update the
//! session immediately where needed, then write through the core when it is
//! available. Keeping them together prevents the application composition root
//! from accumulating one closure per setting.

use super::*;
use rustmail_core::models::CustomTheme;

fn apply_account_presentation_settings(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &tokio::runtime::Runtime,
    settings: &rustmail_core::models::Settings,
) {
    state.borrow_mut().account_presentation = AccountPresentationSettings::from_settings(settings);
    refresh_connected_accounts(app, state);
    refresh_rows_only(app, state, runtime);
}

/// The key of a choice in the CalDAV task list row: `<account>|<url>|<name>`.
/// A choice that maps the list into an existing project ends in `|<project id>`.
/// A list that is synced already is `off|<account>|<url>`: choosing it turns
/// that one list off.
fn task_sync_key(
    account_id: i64,
    list: &rustmail_core::tasks::TaskListChoice,
    project: Option<i64>,
) -> String {
    match project {
        Some(project) => format!("{account_id}|{}|{}|{project}", list.url, list.name),
        None => format!("{account_id}|{}|{}", list.url, list.name),
    }
}

type TaskSyncChoice = (i64, rustmail_core::tasks::TaskListChoice, Option<i64>);

/// What a choice in the row asks for.
enum TaskSyncAction {
    /// "Not synced": turn every list off.
    AllOff,
    /// A list that is synced now: turn it off, the others stay.
    Off(i64, String),
    /// Sync one more list (into an existing project when one is named).
    Add(TaskSyncChoice),
}

fn parse_task_sync_action(key: &str) -> Option<TaskSyncAction> {
    if key.is_empty() {
        return Some(TaskSyncAction::AllOff);
    }
    if let Some(rest) = key.strip_prefix("off|") {
        let (account, url) = rest.split_once('|')?;
        return Some(TaskSyncAction::Off(account.parse().ok()?, url.to_owned()));
    }
    parse_task_sync_key(key).map(TaskSyncAction::Add)
}

fn parse_task_sync_key(key: &str) -> Option<TaskSyncChoice> {
    let mut parts = key.splitn(3, '|');
    let account_id = parts.next()?.parse().ok()?;
    let url = parts.next()?.to_owned();
    let rest = parts.next()?;
    // The name may hold `|`; a project id is the digits after the last one.
    let (name, project) = match rest.rsplit_once('|') {
        Some((name, id)) if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) => {
            (name.to_owned(), id.parse().ok())
        }
        _ => (rest.to_owned(), None),
    };
    (!url.is_empty()).then_some((
        account_id,
        rustmail_core::tasks::TaskListChoice { url, name },
        project,
    ))
}

fn clock_text(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|at| crate::date_style::time(&at.with_timezone(&chrono::Local)))
        .unwrap_or_default()
}

/// Fill the CalDAV task list row of the Tasks settings: the lists the
/// accounts sync now, then the lists a search found, and a status line (the
/// given message, else how the current sync is doing).
fn show_task_sync(
    app: &AppWindow,
    accounts: &[rustmail_core::tasks::TaskSyncInfo],
    found: &[(rustmail_core::tasks::TaskSyncInfo, rustmail_core::tasks::TaskListChoice)],
    projects: &[(i64, String)],
    status: Option<UiMessage>,
) {
    let ui = app.global::<TaskSettingsUi>();
    ui.set_sync_available(!accounts.is_empty());
    let mut labels = vec![translated(app, &UiMessage::plain("Not synced")).to_string()];
    let mut keys = vec![String::new()];
    let mut selected = 0usize;
    for account in accounts
        .iter()
        .filter(|account| account.enabled && !account.collection_url.is_empty())
    {
        // A list that syncs now: choosing it again turns it off.
        if selected == 0 {
            selected = labels.len();
        }
        labels.push(format!(
            "✓ {} · {}",
            account.email, account.collection_name
        ));
        keys.push(format!("off|{}|{}", account.account_id, account.collection_url));
    }
    let synced_now = |account: &rustmail_core::tasks::TaskSyncInfo, url: &str| {
        accounts.iter().any(|other| {
            other.enabled && other.account_id == account.account_id && other.collection_url == url
        })
    };
    let mut add = |account: &rustmail_core::tasks::TaskSyncInfo,
                   list: rustmail_core::tasks::TaskListChoice,
                   project: Option<(i64, &str)>| {
        let key = task_sync_key(account.account_id, &list, project.map(|(id, _)| id));
        if keys.contains(&key) {
            return;
        }
        match project {
            Some((_, project_name)) => {
                labels.push(format!("{} · {} → {}", account.email, list.name, project_name));
            }
            None => labels.push(format!("{} · {}", account.email, list.name)),
        }
        keys.push(key);
    };
    for (account, list) in found {
        // A list that syncs already is in the row above (with a tick).
        if synced_now(account, &list.url) {
            continue;
        }
        add(account, list.clone(), None);
        // Or fill a project that already exists with this list (a few offered).
        for (id, name) in projects.iter().take(8) {
            add(account, list.clone(), Some((*id, name.as_str())));
        }
    }
    let model = |items: Vec<String>| {
        slint::ModelRc::new(slint::VecModel::from(
            items
                .into_iter()
                .map(slint::SharedString::from)
                .collect::<Vec<_>>(),
        ))
    };
    ui.set_sync_choices(model(labels));
    ui.set_sync_keys(model(keys));
    ui.set_sync_index(i32::try_from(selected).unwrap_or(0));
    let message = status.or_else(|| {
        // A list with a problem is shown before one that is fine.
        let enabled = || accounts.iter().filter(|account| account.enabled);
        enabled()
            .find(|account| account.last_error.is_some())
            .or_else(|| enabled().next())
            .map(|account| match (&account.last_error, account.last_synced_at) {
                (Some(error), _) => UiMessage::detail("Task sync problem: {}", error),
                (None, Some(at)) => UiMessage::detail("Tasks last synced at {}", clock_text(at)),
                (None, None) => UiMessage::plain("Waiting for the first task sync…"),
            })
    });
    ui.set_sync_status(message.map(|m| translated(app, &m)).unwrap_or_default());
}

/// Load the CalDAV accounts and what they sync into the Tasks settings.
pub(crate) fn refresh_task_sync(
    app: &AppWindow,
    core: std::sync::Arc<rustmail_core::Core>,
    runtime: &tokio::runtime::Handle,
) {
    let weak = app.as_weak();
    runtime.spawn(async move {
        let accounts = core.task_sync_accounts().await.unwrap_or_default();
        let _ = weak.upgrade_in_event_loop(move |app| show_task_sync(&app, &accounts, &[], &[], None));
    });
}

fn register_task_sync_callbacks(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &Rc<tokio::runtime::Runtime>,
) {
    // "Find task lists": ask each CalDAV account's server what it offers.
    let app_weak = app.as_weak();
    let state_for_find = Rc::clone(state);
    let runtime_for_find = Rc::clone(runtime);
    app.global::<TaskSettingsUi>().on_find_sync_lists(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(core) = state_for_find.borrow().core.as_ref().map(|c| c.file_core()) else {
            return;
        };
        let ui = app.global::<TaskSettingsUi>();
        if ui.get_sync_busy() {
            return;
        }
        ui.set_sync_busy(true);
        ui.set_sync_status(translated(&app, &UiMessage::plain("Looking for task lists…")));
        let weak = app.as_weak();
        runtime_for_find.spawn(async move {
            let accounts = core.task_sync_accounts().await;
            let projects = core.task_sync_projects().await.unwrap_or_default();
            let mut found = Vec::new();
            let mut failure: Option<String> = None;
            if let Ok(accounts) = &accounts {
                for account in accounts {
                    match core.task_sync_lists(account.account_id).await {
                        Ok(lists) => {
                            found.extend(lists.into_iter().map(|list| (account.clone(), list)));
                        }
                        Err(error) => {
                            failure.get_or_insert(error.to_string());
                        }
                    }
                }
            }
            let _ = weak.upgrade_in_event_loop(move |app| {
                app.global::<TaskSettingsUi>().set_sync_busy(false);
                let status = match failure {
                    Some(error) if found.is_empty() => {
                        UiMessage::detail("Could not look for task lists: {}", error)
                    }
                    _ if found.is_empty() => {
                        UiMessage::plain("No task lists were found on the server.")
                    }
                    _ => UiMessage::detail(
                        "Task lists found on the server: {}. Choose one above.",
                        found.len(),
                    ),
                };
                show_task_sync(
                    &app,
                    &accounts.unwrap_or_default(),
                    &found,
                    &projects,
                    Some(status),
                );
            });
        });
    });

    // A choice in the row: sync that list, or stop syncing.
    let app_weak = app.as_weak();
    let state_for_save = Rc::clone(state);
    let runtime_for_save = Rc::clone(runtime);
    app.global::<TaskSettingsUi>().on_save_sync(move |index| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(core) = state_for_save.borrow().core.as_ref().map(|c| c.file_core()) else {
            return;
        };
        let ui = app.global::<TaskSettingsUi>();
        let key = usize::try_from(index)
            .ok()
            .and_then(|i| slint::Model::row_data(&ui.get_sync_keys(), i))
            .unwrap_or_default()
            .to_string();
        ui.set_sync_index(index.max(0));
        let chosen = parse_task_sync_action(&key);
        let weak = app.as_weak();
        runtime_for_save.spawn(async move {
            let result: Result<UiMessage, rustmail_core::error::CoreError> = async {
                Ok(match chosen {
                    Some(TaskSyncAction::Add((account_id, list, project))) => {
                        let name = list.name.clone();
                        core.task_sync_add(account_id, list, project).await?;
                        UiMessage::detail("Tasks of “{}” now sync with the server.", name)
                    }
                    Some(TaskSyncAction::Off(account_id, url)) => {
                        core.task_sync_remove(account_id, url).await?;
                        UiMessage::plain("Task sync turned off. Your tasks stay here.")
                    }
                    Some(TaskSyncAction::AllOff) | None => {
                        for account in core.task_sync_accounts().await?.iter().filter(|a| a.enabled) {
                            core.task_sync_set(account.account_id, None).await?;
                        }
                        UiMessage::plain("Task sync turned off. Your tasks stay here.")
                    }
                })
            }
            .await;
            let accounts = core.task_sync_accounts().await.unwrap_or_default();
            let _ = weak.upgrade_in_event_loop(move |app| {
                let status = result.unwrap_or_else(|error| {
                    UiMessage::detail("Could not change the task sync: {}", error)
                });
                show_task_sync(&app, &accounts, &[], &[], Some(status));
            });
        });
    });
}

pub(super) fn register_settings_preference_callbacks(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &Rc<tokio::runtime::Runtime>,
) {
    register_task_sync_callbacks(app, state, runtime);

    let app_weak = app.as_weak();
    let state_for_notifications = Rc::clone(state);
    let runtime_for_notifications = Rc::clone(runtime);
    app.on_save_notification_settings(move |enabled, sound, scope| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(core) = state_for_notifications.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain(
                "Notification preferences are active for this session.",
            ));
            return;
        };
        match runtime_for_notifications.block_on(core.set_notification_settings(
            enabled,
            sound,
            scope.as_str(),
        )) {
            Ok(()) => app.set_sync_status(UiMessage::plain("Notification preferences saved.")),
            Err(error) => {
                app.set_sync_status(UiMessage::detail("Could not save notifications: {}", error))
            }
        }
    });

    let app_weak = app.as_weak();
    let state_for_sync_interval = Rc::clone(state);
    let runtime_for_sync_interval = Rc::clone(runtime);
    app.on_save_sync_interval(move |minutes| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(core) = state_for_sync_interval.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain(
                "Sync interval is active for this session.",
            ));
            return;
        };
        match runtime_for_sync_interval.block_on(core.set_sync_interval_minutes(i64::from(minutes)))
        {
            Ok(()) => app.set_sync_status(UiMessage::detail(
                "Sync interval set to {} minutes.",
                minutes,
            )),
            Err(error) => {
                app.set_sync_status(UiMessage::detail("Could not save sync interval: {}", error))
            }
        }
    });

    let app_weak = app.as_weak();
    let state_for_read_on_open = Rc::clone(state);
    let runtime_for_read_on_open = Rc::clone(runtime);
    app.on_save_mark_read_on_open(move |enabled| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        state_for_read_on_open.borrow_mut().mark_read_on_open = enabled;
        let Some(core) = state_for_read_on_open.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain(
                "Message-opening preference updated for this session.",
            ));
            return;
        };
        match runtime_for_read_on_open.block_on(core.set_mark_read_on_open(enabled)) {
            Ok(()) => app.set_sync_status(UiMessage::plain("Message-opening preference saved.")),
            Err(error) => app.set_sync_status(UiMessage::detail(
                "Could not save message-opening preference: {}",
                error,
            )),
        }
    });

    let app_weak = app.as_weak();
    let state_for_offline = Rc::clone(state);
    let runtime_for_offline = Rc::clone(runtime);
    app.on_save_work_offline(move |enabled| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(core) = state_for_offline.borrow().core.clone() else {
            return;
        };
        match runtime_for_offline.block_on(core.set_work_offline(enabled)) {
            Ok(()) => {
                if !enabled {
                    app.set_offline_active(false);
                }
                app.set_sync_status(if enabled {
                    UiMessage::plain("Working offline: changes to Microsoft 365 accounts wait.")
                } else {
                    UiMessage::plain("Back online: waiting changes are being sent.")
                });
            }
            Err(error) => {
                app.set_work_offline(!enabled);
                app.set_sync_status(UiMessage::detail(
                    "Could not save the offline setting: {}",
                    error,
                ));
            }
        }
    });

    for archive in [false, true] {
        let app_weak = app.as_weak();
        let state_for_tasks = Rc::clone(state);
        let runtime_for_tasks = Rc::clone(runtime);
        let save = move |follow_up: Option<i32>, archive_value: Option<bool>| {
            let Some(app) = app_weak.upgrade() else {
                return;
            };
            let ui = app.global::<TaskSettingsUi>();
            if let Some(follow_up) = follow_up {
                ui.set_follow_up(follow_up.clamp(0, 3));
            }
            if let Some(archive_value) = archive_value {
                ui.set_archive(archive_value);
            }
            let Some(core) = state_for_tasks.borrow().core.clone() else {
                return;
            };
            match runtime_for_tasks.block_on(core.set_task_settings(
                i64::from(ui.get_follow_up()),
                ui.get_archive(),
            )) {
                Ok(()) => app.set_sync_status(UiMessage::plain("Task settings saved.")),
                Err(error) => app.set_sync_status(UiMessage::detail(
                    "Could not save the task settings: {}",
                    error,
                )),
            }
        };
        let ui = app.global::<TaskSettingsUi>();
        if archive {
            ui.on_save_archive(move |value| save(None, Some(value)));
        } else {
            ui.on_save_follow_up(move |value| save(Some(value), None));
        }
    }

    // Defaults of "New task from email": project, context and starting list.
    for kind in ["project", "context", "status", "columns", "wip", "calendar", "activity"] {
        let app_weak = app.as_weak();
        let state_for_defaults = Rc::clone(state);
        let runtime_for_defaults = Rc::clone(runtime);
        let save = move |index: i32| {
            let Some(app) = app_weak.upgrade() else {
                return;
            };
            let ui = app.global::<TaskSettingsUi>();
            // Entry 0 of a list means the built-in default, stored as empty.
            let name_at = |choices: slint::ModelRc<slint::SharedString>| {
                usize::try_from(index)
                    .ok()
                    .filter(|i| *i > 0)
                    .and_then(|i| slint::Model::row_data(&choices, i))
                    .unwrap_or_default()
            };
            match kind {
                "project" => {
                    ui.set_project(name_at(ui.get_project_choices()));
                    ui.set_project_index(index.max(0));
                }
                "context" => {
                    ui.set_context(name_at(ui.get_context_choices()));
                    ui.set_context_index(index.max(0));
                }
                "columns" => ui.set_columns_index(index.clamp(0, 1)),
                "wip" => ui.set_wip_index(index.clamp(0, 3)),
                "activity" => ui.set_activity_group_index(index.clamp(0, 6)),
                "calendar" => {
                    let key = usize::try_from(index)
                        .ok()
                        .filter(|i| *i > 0)
                        .and_then(|i| slint::Model::row_data(&ui.get_calendar_keys(), i))
                        .unwrap_or_default();
                    ui.set_calendar(key);
                    ui.set_calendar_index(index.max(0));
                }
                _ => ui.set_status_index(index.clamp(0, 3)),
            }
            let Some(core) = state_for_defaults.borrow().core.clone() else {
                return;
            };
            let status = ["inbox", "next", "waiting", "scheduled"]
                [usize::try_from(ui.get_status_index().clamp(0, 3)).unwrap_or(0)];
            match runtime_for_defaults.block_on(core.set_task_defaults(crate::mail::TaskDefaults {
                project: ui.get_project().to_string(),
                context: ui.get_context().to_string(),
                status: status.to_owned(),
                columns: if ui.get_columns_index() == 1 { "simple" } else { "full" }.to_owned(),
                wip_limit: [0, 3, 5, 10][usize::try_from(ui.get_wip_index().clamp(0, 3)).unwrap_or(0)],
                calendar: ui.get_calendar().to_string(),
                activity_group_minutes: rustmail_core::tasks::ACTIVITY_GROUP_MINUTES[
                    usize::try_from(ui.get_activity_group_index().clamp(0, 6)).unwrap_or(0)
                ],
            })) {
                Ok(()) => {
                    app.set_sync_status(UiMessage::plain("Task settings saved."));
                    if kind == "activity" {
                        app.global::<TasksUi>().invoke_command("refresh".into(), "".into(), "".into());
                    }
                }
                Err(error) => app.set_sync_status(UiMessage::detail(
                    "Could not save the task settings: {}",
                    error,
                )),
            }
        };
        let ui = app.global::<TaskSettingsUi>();
        match kind {
            "project" => ui.on_save_project(save),
            "context" => ui.on_save_context(save),
            "columns" => ui.on_save_columns(save),
            "wip" => ui.on_save_wip(save),
            "activity" => ui.on_save_activity_group(save),
            "calendar" => ui.on_save_calendar(save),
            _ => ui.on_save_status(save),
        }
    }

    let app_weak = app.as_weak();
    let state_for_shortcut = Rc::clone(state);
    let runtime_for_shortcut = Rc::clone(runtime);
    app.global::<TaskSettingsUi>().on_save_shortcut(move |index| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        crate::tasks_controller::set_shortcut_index(&app, index);
        let Some(core) = state_for_shortcut.borrow().core.clone() else {
            return;
        };
        let stored = ["", "t", "off"][usize::try_from(index.clamp(0, 2)).unwrap_or(0)];
        match runtime_for_shortcut.block_on(core.set_task_shortcut(stored.to_owned())) {
            Ok(()) => app.set_sync_status(UiMessage::plain("Task settings saved.")),
            Err(error) => app.set_sync_status(UiMessage::detail(
                "Could not save the task settings: {}",
                error,
            )),
        }
    });

    let app_weak = app.as_weak();
    let state_for_undo = Rc::clone(state);
    let runtime_for_undo = Rc::clone(runtime);
    app.global::<SendUndoUi>().on_save_seconds(move |seconds| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let seconds = i64::from(seconds.clamp(0, 30));
        app.global::<SendUndoUi>().set_seconds(seconds as i32);
        let Some(core) = state_for_undo.borrow().core.clone() else {
            return;
        };
        match runtime_for_undo.block_on(core.set_undo_send_seconds(seconds)) {
            Ok(()) => app.set_sync_status(UiMessage::plain("Undo send window saved.")),
            Err(error) => app.set_sync_status(UiMessage::detail(
                "Could not save the undo send window: {}",
                error,
            )),
        }
    });

    let app_weak = app.as_weak();
    let state_for_contacts = Rc::clone(state);
    let runtime_for_contacts = Rc::clone(runtime);
    app.on_save_contact_discovery_settings(move |outgoing, incoming, all_accounts, suggest| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(core) = state_for_contacts.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain(
                "Contact suggestion preferences are active for this session.",
            ));
            return;
        };
        match runtime_for_contacts.block_on(core.set_contact_discovery_settings(
            outgoing,
            incoming,
            all_accounts,
            suggest,
        )) {
            Ok(()) => {
                app.set_sync_status(UiMessage::plain("Contact suggestion preferences saved."))
            }
            Err(error) => {
                if let Ok(settings) = runtime_for_contacts.block_on(core.load_settings()) {
                    app.set_collect_outgoing_contacts(settings.collect_outgoing_contacts);
                    app.set_collect_incoming_contacts(settings.collect_incoming_contacts);
                    app.set_contact_suggest_all_accounts(settings.contact_suggest_all_accounts);
                    app.set_suggest_learned_contacts(settings.suggest_learned_contacts);
                }
                app.set_sync_status(UiMessage::detail(
                    "Could not save contact suggestion preferences: {}",
                    error,
                ));
            }
        }
    });

    let app_weak = app.as_weak();
    let state_for_clear_contacts = Rc::clone(state);
    let runtime_for_clear_contacts = Rc::clone(runtime);
    app.on_clear_contact_suggestions(move || {
        let Some(app) = app_weak.upgrade() else {
            return false;
        };
        let Some(core) = state_for_clear_contacts.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain(
                "Contact storage is still starting. Try again shortly.",
            ));
            return false;
        };
        match runtime_for_clear_contacts.block_on(core.clear_contact_suggestions()) {
            Ok(removed) => {
                app.set_sync_status(UiMessage::detail("Cleared {} suggested people.", removed));
                app.invoke_search_contacts(app.get_contact_search_query());
                true
            }
            Err(error) => {
                app.set_sync_status(UiMessage::detail(
                    "Could not clear suggested people: {}",
                    error,
                ));
                false
            }
        }
    });

    let app_weak = app.as_weak();
    let state_for_theme = Rc::clone(state);
    let runtime_for_theme = Rc::clone(runtime);
    app.on_save_theme(move |theme| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(core) = state_for_theme.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain("Theme updated for this session."));
            return;
        };
        match runtime_for_theme.block_on(core.set_theme(&theme)) {
            Ok(()) => app.set_sync_status(UiMessage::plain("Theme preference saved.")),
            Err(error) => app.set_sync_status(UiMessage::detail("Could not save theme: {}", error)),
        }
    });

    let app_weak = app.as_weak();
    let state_for_theme_preset = Rc::clone(state);
    let runtime_for_theme_preset = Rc::clone(runtime);
    app.on_save_theme_preset(move |preset| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(core) = state_for_theme_preset.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain("Theme palette updated for this session."));
            return;
        };
        match runtime_for_theme_preset.block_on(core.set_theme_preset(preset.as_str())) {
            Ok(()) => app.set_sync_status(UiMessage::plain("Theme palette saved.")),
            Err(error) => {
                app.set_sync_status(UiMessage::detail("Could not save theme palette: {}", error))
            }
        }
    });

    let app_weak = app.as_weak();
    let state_for_appearance = Rc::clone(state);
    let runtime_for_appearance = Rc::clone(runtime);
    app.global::<MessageColors>().on_choose(move |preference| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if rustmail_core::models::MessageAppearance::parse(&preference).is_none() {
            return;
        }
        let colors = app.global::<MessageColors>();
        let previous = colors.get_preference();
        colors.set_preference(preference.clone());
        let Some(core) = state_for_appearance.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain(
                "Message appearance updated for this session.",
            ));
            return;
        };
        match runtime_for_appearance.block_on(core.set_message_appearance(&preference)) {
            Ok(()) => app.set_sync_status(UiMessage::plain("Message appearance preference saved.")),
            Err(error) => {
                colors.set_preference(previous);
                app.set_sync_status(UiMessage::detail(
                    "Could not save message appearance: {}",
                    error,
                ));
            }
        }
    });

    let app_weak = app.as_weak();
    let state_for_custom_theme = Rc::clone(state);
    let runtime_for_custom_theme = Rc::clone(runtime);
    app.on_save_custom_theme(
        move |light_primary,
              light_page,
              light_surface,
              light_text,
              light_border,
              dark_primary,
              dark_page,
              dark_surface,
              dark_text,
              dark_border| {
            let Some(app) = app_weak.upgrade() else {
                return false;
            };
            let custom_theme = CustomTheme {
                light_primary: theme::color_to_hex(light_primary),
                light_page_background: theme::color_to_hex(light_page),
                light_surface: theme::color_to_hex(light_surface),
                light_text: theme::color_to_hex(light_text),
                light_border: theme::color_to_hex(light_border),
                dark_primary: theme::color_to_hex(dark_primary),
                dark_page_background: theme::color_to_hex(dark_page),
                dark_surface: theme::color_to_hex(dark_surface),
                dark_text: theme::color_to_hex(dark_text),
                dark_border: theme::color_to_hex(dark_border),
            };
            let Some(core) = state_for_custom_theme.borrow().core.clone() else {
                app.set_sync_status(UiMessage::plain("Custom theme updated for this session."));
                return false;
            };
            match runtime_for_custom_theme.block_on(core.set_custom_theme(custom_theme)) {
                Ok(()) => {
                    app.set_sync_status(UiMessage::plain("Custom theme saved."));
                    true
                }
                Err(error) => {
                    app.set_sync_status(UiMessage::detail(
                        "Could not save custom theme: {}",
                        error,
                    ));
                    false
                }
            }
        },
    );

    let app_weak = app.as_weak();
    let state_for_language = Rc::clone(state);
    let runtime_for_language = Rc::clone(runtime);
    app.on_save_language(move |language| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        apply_language(&app, language.as_str());
        let Some(core) = state_for_language.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain("Language updated for this session."));
            return;
        };
        match runtime_for_language.block_on(core.set_language(language.as_str())) {
            Ok(()) => app.set_sync_status(UiMessage::plain("Language preference saved.")),
            Err(error) => {
                app.set_sync_status(UiMessage::detail("Could not save language: {}", error))
            }
        }
    });

    let app_weak = app.as_weak();
    let state_for_sidebar_icons = Rc::clone(state);
    let runtime_for_sidebar_icons = Rc::clone(runtime);
    app.on_save_sidebar_icon_style(move |monochrome| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(core) = state_for_sidebar_icons.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain(
                "Sidebar icon style updated for this session.",
            ));
            return;
        };
        match runtime_for_sidebar_icons.block_on(core.set_monochrome_sidebar_icons(monochrome)) {
            Ok(()) => app.set_sync_status(UiMessage::plain("Sidebar icon preference saved.")),
            Err(error) => app.set_sync_status(UiMessage::detail(
                "Could not save sidebar icon preference: {}",
                error,
            )),
        }
    });

    let app_weak = app.as_weak();
    let state_for_scroll = Rc::clone(state);
    let runtime_for_scroll = Rc::clone(runtime);
    app.global::<crate::WindowChrome>().on_save_reverse_scroll(move |enabled| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        crate::window_chrome::set_reverse_scroll(enabled);
        let Some(core) = state_for_scroll.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain("Scroll direction changed for this session."));
            return;
        };
        match runtime_for_scroll.block_on(core.set_reverse_scroll(enabled)) {
            Ok(()) => app.set_sync_status(UiMessage::plain("Scroll direction saved.")),
            Err(error) => app.set_sync_status(UiMessage::detail(
                "Could not save the scroll direction: {}",
                error,
            )),
        }
    });

    let app_weak = app.as_weak();
    let state_for_dates = Rc::clone(state);
    let runtime_for_dates = Rc::clone(runtime);
    app.global::<crate::WindowChrome>().on_save_date_style(move |order, clock_format| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let order = if ["system", "mdy", "dmy", "ymd"].contains(&order.as_str()) {
            order.to_string()
        } else {
            "system".to_owned()
        };
        let clock_format = if ["system", "24h", "12h"].contains(&clock_format.as_str()) {
            clock_format.to_string()
        } else {
            "system".to_owned()
        };
        crate::date_style::set(&order, &clock_format, false);
        crate::mail_view_model::refresh_rows_only(&app, &state_for_dates, &runtime_for_dates);
        let Some(core) = state_for_dates.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain("Date format changed for this session."));
            return;
        };
        match runtime_for_dates.block_on(core.set_date_style(&order, &clock_format)) {
            Ok(()) => app.set_sync_status(UiMessage::plain("Date format saved.")),
            Err(error) => app.set_sync_status(UiMessage::detail(
                "Could not save the date format: {}",
                error,
            )),
        }
    });

    let app_weak = app.as_weak();
    let state_for_text_size = Rc::clone(state);
    let runtime_for_text_size = Rc::clone(runtime);
    app.global::<crate::WindowChrome>().on_save_text_size(move |size| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let size = if ["system", "pt8", "pt9", "medium", "large", "pt13", "pt14"].contains(&size.as_str()) {
            size.to_string()
        } else {
            "system".to_owned()
        };
        app.global::<crate::WindowChrome>().set_text_size(size.clone().into());
        let Some(core) = state_for_text_size.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain("Text size changed for this session."));
            return;
        };
        match runtime_for_text_size.block_on(core.set_text_size(&size)) {
            Ok(()) => app.set_sync_status(UiMessage::plain("Text size saved.")),
            Err(error) => app.set_sync_status(UiMessage::detail(
                "Could not save the text size: {}",
                error,
            )),
        }
    });

    let app_weak = app.as_weak();
    let state_for_motion = Rc::clone(state);
    let runtime_for_motion = Rc::clone(runtime);
    app.global::<crate::WindowChrome>().on_save_reduce_motion(move |enabled| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        app.global::<crate::MotionSettings>()
            .set_enabled(!(enabled || crate::system_motion::reduces_motion()));
        let Some(core) = state_for_motion.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain("Motion setting changed for this session."));
            return;
        };
        match runtime_for_motion.block_on(core.set_reduce_motion(enabled)) {
            Ok(()) => app.set_sync_status(UiMessage::plain("Motion setting saved.")),
            Err(error) => app.set_sync_status(UiMessage::detail(
                "Could not save the motion setting: {}",
                error,
            )),
        }
    });

    // "Empty trash on exit".
    let app_weak = app.as_weak();
    let state_for_trash = Rc::clone(state);
    let runtime_for_trash = Rc::clone(runtime);
    app.global::<crate::WindowChrome>()
        .on_save_empty_trash_on_exit(move |enabled| {
            let Some(app) = app_weak.upgrade() else {
                return;
            };
            let saved = match state_for_trash.borrow().core.clone() {
                Some(core) => runtime_for_trash.block_on(core.set_empty_trash_on_exit(enabled)),
                None => Err("no account is connected".to_owned()),
            };
            if let Err(error) = saved {
                app.global::<crate::WindowChrome>()
                    .set_empty_trash_on_exit(!enabled);
                app.set_sync_status(UiMessage::detail(
                    "Could not save the trash setting: {}",
                    error,
                ));
            }
        });

    // "Send as plain text".
    let app_weak = app.as_weak();
    let state_for_plain = Rc::clone(state);
    let runtime_for_plain = Rc::clone(runtime);
    app.global::<crate::WindowChrome>().on_save_send_plain_text(move |enabled| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(core) = state_for_plain.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain("Sending setting changed for this session."));
            return;
        };
        if let Err(error) = runtime_for_plain.block_on(core.set_send_plain_text(enabled)) {
            app.global::<crate::WindowChrome>().set_send_plain_text(!enabled);
            app.set_sync_status(UiMessage::detail(
                "Could not save the sending setting: {}",
                error,
            ));
        }
    });

    // The languages to check spelling in.
    let app_weak = app.as_weak();
    let state_for_languages = Rc::clone(state);
    let runtime_for_languages = Rc::clone(runtime);
    app.global::<crate::WindowChrome>().on_save_spelling_languages(move |text| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        crate::spelling::set_languages(text.as_str());
        crate::spelling::languages_changed();
        if let Some(core) = state_for_languages.borrow().core.clone()
            && let Err(error) = runtime_for_languages.block_on(core.set_spelling_languages(text.as_str()))
        {
            app.set_sync_status(UiMessage::detail("Could not save the spelling setting: {}", error));
        }
    });

    // "Check spelling" in the composer.
    let app_weak = app.as_weak();
    let state_for_spelling = Rc::clone(state);
    let runtime_for_spelling = Rc::clone(runtime);
    app.global::<crate::WindowChrome>().on_save_spelling_enabled(move |enabled| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        crate::spelling::set_enabled(enabled);
        crate::spelling::recheck_now();
        let Some(core) = state_for_spelling.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain("Spelling setting changed for this session."));
            return;
        };
        if let Err(error) = runtime_for_spelling.block_on(core.set_spelling_enabled(enabled)) {
            app.set_sync_status(UiMessage::detail(
                "Could not save the spelling setting: {}",
                error,
            ));
        }
    });

    // "Conversation view": switch the mail list between conversations and
    // single messages, and load it again in the new shape.
    let app_weak = app.as_weak();
    let state_for_grouping = Rc::clone(state);
    let runtime_for_grouping = Rc::clone(runtime);
    app.global::<crate::WindowChrome>().on_save_conversation_view(move |enabled| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(core) = state_for_grouping.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain("Conversation view changed for this session."));
            return;
        };
        match runtime_for_grouping.block_on(core.set_conversation_view(enabled)) {
            Ok(()) => {
                // Rows, cursors and the selection belong to the old shape.
                if let Err(error) = crate::mail_view_model::refresh_from_source(
                    &app,
                    &state_for_grouping,
                    &runtime_for_grouping,
                    false,
                    &[],
                ) {
                    app.set_render_status(UiMessage::detail("Mail refresh failed: {}", error));
                }
            }
            Err(error) => {
                app.global::<crate::WindowChrome>().set_conversation_view(!enabled);
                app.set_sync_status(UiMessage::detail(
                    "Could not save the conversation view: {}",
                    error,
                ));
            }
        }
    });

    let app_weak = app.as_weak();
    let state_for_drop = Rc::clone(state);
    let runtime_for_drop = Rc::clone(runtime);
    app.global::<crate::WindowChrome>()
        .on_save_cross_account_drop_moves(move |enabled| {
            let Some(app) = app_weak.upgrade() else {
                return;
            };
            let Some(core) = state_for_drop.borrow().core.clone() else {
                return;
            };
            match runtime_for_drop.block_on(core.set_cross_account_drop_moves(enabled)) {
                Ok(()) => app.set_sync_status(UiMessage::plain("Drop preference saved.")),
                Err(error) => app.set_sync_status(UiMessage::detail(
                    "Could not save the drop preference: {}",
                    error,
                )),
            }
        });

    let app_weak = app.as_weak();
    let state_for_avatars = Rc::clone(state);
    let runtime_for_avatars = Rc::clone(runtime);
    app.on_save_avatar_visibility(move |enabled| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(core) = state_for_avatars.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain(
                "Avatar preference updated for this session.",
            ));
            return;
        };
        match runtime_for_avatars.block_on(core.set_show_avatars(enabled)) {
            Ok(()) => app.set_sync_status(UiMessage::plain("Avatar preference saved.")),
            Err(error) => app.set_sync_status(UiMessage::detail(
                "Could not save avatar preference: {}",
                error,
            )),
        }
    });

    let app_weak = app.as_weak();
    let state_for_date_groups = Rc::clone(state);
    let runtime_for_date_groups = Rc::clone(runtime);
    app.on_save_group_mail_by_date(move |enabled| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        state_for_date_groups.borrow_mut().mail_groups.clear();
        refresh_rows_only(&app, &state_for_date_groups, &runtime_for_date_groups);
        let Some(core) = state_for_date_groups.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain(
                "Mail grouping is active for this session.",
            ));
            return;
        };
        match runtime_for_date_groups.block_on(core.set_group_mail_by_date(enabled)) {
            Ok(()) => app.set_sync_status(UiMessage::plain("Mail grouping preference saved.")),
            Err(error) => {
                app.set_group_mail_by_date(!enabled);
                refresh_rows_only(&app, &state_for_date_groups, &runtime_for_date_groups);
                app.set_sync_status(UiMessage::detail(
                    "Could not save mail grouping preference: {}",
                    error,
                ));
            }
        }
    });

    let app_weak = app.as_weak();
    let state_for_profiles = Rc::clone(state);
    let runtime_for_profiles = Rc::clone(runtime);
    app.on_save_mail_profile(move |profile_id, name, color| {
        let Some(app) = app_weak.upgrade() else {
            return Default::default();
        };
        let Some(core) = state_for_profiles.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain("Profile changes require local mail data."));
            return Default::default();
        };
        let profile_id = (!profile_id.trim().is_empty()).then(|| profile_id.to_string());
        match runtime_for_profiles.block_on(core.save_mail_profile(
            profile_id,
            name.to_string(),
            theme::color_to_hex(color),
        )) {
            Ok((settings, profile)) => {
                apply_account_presentation_settings(
                    &app,
                    &state_for_profiles,
                    &runtime_for_profiles,
                    &settings,
                );
                app.set_sync_status(UiMessage::plain("Profile saved."));
                profile.id.into()
            }
            Err(error) => {
                app.set_sync_status(UiMessage::detail("Could not save profile: {}", error));
                Default::default()
            }
        }
    });

    let app_weak = app.as_weak();
    let state_for_profile_assignment = Rc::clone(state);
    let runtime_for_profile_assignment = Rc::clone(runtime);
    app.on_assign_account_profile(move |account_id, profile_id| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(core) = state_for_profile_assignment.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain("Profile changes require local mail data."));
            return;
        };
        let profile_id = (!profile_id.trim().is_empty()).then(|| profile_id.to_string());
        match runtime_for_profile_assignment
            .block_on(core.assign_account_profile(i64::from(account_id), profile_id))
        {
            Ok(settings) => {
                apply_account_presentation_settings(
                    &app,
                    &state_for_profile_assignment,
                    &runtime_for_profile_assignment,
                    &settings,
                );
                app.set_sync_status(UiMessage::plain("Account profile updated."));
            }
            Err(error) => app.set_sync_status(UiMessage::detail(
                "Could not update account profile: {}",
                error,
            )),
        }
    });

    let app_weak = app.as_weak();
    let state_for_account_color = Rc::clone(state);
    let runtime_for_account_color = Rc::clone(runtime);
    app.on_save_account_color(move |account_id, color, generated| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(core) = state_for_account_color.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain(
                "Account color changes require local mail data.",
            ));
            return;
        };
        let color = (!generated).then(|| theme::color_to_hex(color));
        match runtime_for_account_color
            .block_on(core.set_account_color(i64::from(account_id), color))
        {
            Ok(settings) => {
                apply_account_presentation_settings(
                    &app,
                    &state_for_account_color,
                    &runtime_for_account_color,
                    &settings,
                );
                app.set_sync_status(UiMessage::plain("Account color updated."));
            }
            Err(error) => app.set_sync_status(UiMessage::detail(
                "Could not update account color: {}",
                error,
            )),
        }
    });

    let app_weak = app.as_weak();
    let state_for_profile_delete = Rc::clone(state);
    let runtime_for_profile_delete = Rc::clone(runtime);
    app.on_delete_mail_profile(move |profile_id| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(core) = state_for_profile_delete.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain("Profile changes require local mail data."));
            return;
        };
        match runtime_for_profile_delete.block_on(core.delete_mail_profile(profile_id.to_string()))
        {
            Ok(settings) => {
                apply_account_presentation_settings(
                    &app,
                    &state_for_profile_delete,
                    &runtime_for_profile_delete,
                    &settings,
                );
                app.set_sync_status(UiMessage::plain("Profile deleted."));
            }
            Err(error) => {
                app.set_sync_status(UiMessage::detail("Could not delete profile: {}", error))
            }
        }
    });

    let app_weak = app.as_weak();
    let state_for_marker_visibility = Rc::clone(state);
    let runtime_for_marker_visibility = Rc::clone(runtime);
    app.on_save_account_markers_visibility(move |enabled| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(core) = state_for_marker_visibility.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain(
                "Marker preference is active for this session.",
            ));
            state_for_marker_visibility
                .borrow_mut()
                .account_presentation
                .show_markers = enabled;
            refresh_rows_only(
                &app,
                &state_for_marker_visibility,
                &runtime_for_marker_visibility,
            );
            return;
        };
        match runtime_for_marker_visibility.block_on(core.set_show_account_badges(enabled)) {
            Ok(settings) => {
                apply_account_presentation_settings(
                    &app,
                    &state_for_marker_visibility,
                    &runtime_for_marker_visibility,
                    &settings,
                );
                app.set_sync_status(UiMessage::plain("Mail-list marker preference saved."));
            }
            Err(error) => app.set_sync_status(UiMessage::detail(
                "Could not save mail-list marker preference: {}",
                error,
            )),
        }
    });

    let app_weak = app.as_weak();
    let state_for_workspace_layout = Rc::clone(state);
    let runtime_for_workspace_layout = Rc::clone(runtime);
    app.on_save_workspace_layout(move |layout| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(core) = state_for_workspace_layout.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain(
                "Workspace layout updated for this session.",
            ));
            return;
        };
        match runtime_for_workspace_layout.block_on(core.set_workspace_layout(layout.as_str())) {
            Ok(()) => app.set_sync_status(UiMessage::plain("Workspace layout preference saved.")),
            Err(error) => app.set_sync_status(UiMessage::detail(
                "Could not save workspace layout: {}",
                error,
            )),
        }
    });

    let app_weak = app.as_weak();
    let state_for_list_pane_width = Rc::clone(state);
    let runtime_for_list_pane_width = Rc::clone(runtime);
    app.on_save_workspace_list_pane_width(move |width| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let width =
            rustmail_core::models::normalized_workspace_list_pane_width(width.round() as i64);
        app.set_workspace_list_pane_width(width as f32);
        let Some(core) = state_for_list_pane_width.borrow().core.clone() else {
            return;
        };
        if let Err(error) =
            runtime_for_list_pane_width.block_on(core.set_workspace_list_pane_width(width))
        {
            app.set_sync_status(UiMessage::detail(
                "Could not save list pane width: {}",
                error,
            ));
        }
    });
}

/// Both entry points share one asynchronous persistence path and busy state.
pub(super) fn register_oauth_settings_callbacks(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &Rc<tokio::runtime::Runtime>,
) {
    let weak = app.as_weak();
    let single_state = Rc::clone(state);
    let single_runtime = Rc::clone(runtime);
    app.on_save_oauth_app(move |provider, client_id, client_secret| {
        let Some(app) = weak.upgrade() else { return };
        let (google, microsoft) = match provider.as_str() {
            "gmail" => (
                Some((client_id.to_string(), client_secret.to_string())),
                None,
            ),
            "microsoft" => (None, Some(client_id.to_string())),
            "network-proxy-login" => {
                save_network_proxy_login(
                    &app,
                    &single_state,
                    &single_runtime,
                    client_id.to_string(),
                    client_secret.to_string(),
                );
                return;
            }
            "network-proxy" => {
                save_network_proxy(&app, &single_state, &single_runtime, client_id.to_string());
                return;
            }
            "proxy" => {
                save_oauth_settings(
                    &app,
                    &single_state,
                    &single_runtime,
                    None,
                    None,
                    Some(client_id.to_string()),
                    false,
                );
                return;
            }
            _ => return,
        };
        save_oauth_settings(
            &app,
            &single_state,
            &single_runtime,
            google,
            microsoft,
            None,
            false,
        );
    });

    let weak = app.as_weak();
    let state = Rc::clone(state);
    let runtime = Rc::clone(runtime);
    app.on_save_oauth_apps(move |google_id, google_secret, microsoft_id, sign_in_proxy| {
        let Some(app) = weak.upgrade() else { return };
        save_oauth_settings(
            &app,
            &state,
            &runtime,
            Some((google_id.to_string(), google_secret.to_string())),
            Some(microsoft_id.to_string()),
            Some(sign_in_proxy.to_string()),
            true,
        );
    });
}

/// Save the proxy for traffic that belongs to no account.
fn save_network_proxy(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &tokio::runtime::Runtime,
    value: String,
) {
    if app.get_oauth_settings_saving() {
        return;
    }
    let Some(core) = state.borrow().core.clone() else {
        app.set_sync_status(UiMessage::plain("Local mail data is unavailable. Retry startup."));
        return;
    };
    app.set_oauth_settings_saving(true);
    let weak = app.as_weak();
    runtime.spawn(async move {
        let result = core.set_network_proxy(&value).await;
        let _ = weak.upgrade_in_event_loop(move |app| {
            app.set_oauth_settings_saving(false);
            match result {
                Ok(settings) => {
                    app.set_network_proxy(settings.network_proxy.clone().into());
                    app.set_sync_status(UiMessage::plain("Network proxy saved."));
                }
                Err(error) => {
                    app.set_sync_status(UiMessage::detail("Network proxy failed: {}", error));
                }
            }
        });
    });
}

/// Save the login of the proxy for traffic that belongs to no account. An
/// empty name removes it; an empty password keeps the saved one.
fn save_network_proxy_login(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &tokio::runtime::Runtime,
    username: String,
    password: String,
) {
    if app.get_oauth_settings_saving() {
        return;
    }
    let Some(core) = state.borrow().core.clone() else {
        app.set_sync_status(UiMessage::plain("Local mail data is unavailable. Retry startup."));
        return;
    };
    app.set_oauth_settings_saving(true);
    let weak = app.as_weak();
    runtime.spawn(async move {
        let password = (!password.is_empty()).then_some(password);
        let result = core
            .file_core()
            .set_network_proxy_login(&username, password)
            .await
            .map_err(|error| error.to_string());
        let _ = weak.upgrade_in_event_loop(move |app| {
            app.set_oauth_settings_saving(false);
            match result {
                Ok(settings) => {
                    app.set_network_proxy_username(settings.network_proxy_username.clone().into());
                    app.set_sync_status(UiMessage::plain("Network proxy login saved."));
                }
                Err(error) => {
                    app.set_sync_status(UiMessage::detail("Network proxy failed: {}", error));
                }
            }
        });
    });
}

fn save_oauth_settings(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &tokio::runtime::Runtime,
    google: Option<(String, String)>,
    microsoft: Option<String>,
    sign_in_proxy: Option<String>,
    close_dialog: bool,
) {
    if app.get_oauth_settings_saving() || app.get_oauth_in_progress() {
        return;
    }
    let Some(core) = state.borrow().core.clone() else {
        let message = UiMessage::plain("Local mail data is unavailable. Retry startup.");
        app.set_sync_status(message.clone());
        app.set_oauth_settings_error(ui_message::translated(app, &message));
        return;
    };
    let update_google = google.is_some();
    let update_microsoft = microsoft.is_some();
    let update_proxy = sign_in_proxy.is_some();
    app.set_oauth_settings_error("".into());
    app.set_oauth_settings_saving(true);
    let weak = app.as_weak();
    runtime.spawn(async move {
        let result = core.set_oauth_apps(google, microsoft, sign_in_proxy).await;
        let _ = weak.upgrade_in_event_loop(move |app| {
            app.set_oauth_settings_saving(false);
            match result {
                Ok(settings) => {
                    if update_google {
                        app.set_google_client_id(settings.google_client_id.clone().into());
                        app.set_google_client_secret(settings.google_client_secret.clone().into());
                    }
                    if update_microsoft {
                        app.set_ms_client_id(settings.ms_client_id.clone().into());
                    }
                    if update_proxy {
                        app.set_sign_in_proxy(settings.sign_in_proxy.clone().into());
                    }
                    app.set_custom_oauth_configured(
                        !settings.google_client_id.is_empty() || !settings.ms_client_id.is_empty(),
                    );
                    startup::refresh_oauth_availability(&app);
                    app.set_sync_status(UiMessage::plain("OAuth app keys saved."));
                    if close_dialog {
                        app.set_oauth_setup_open(false);
                    }
                }
                Err(error) => {
                    let message = UiMessage::detail("OAuth settings failed: {}", error);
                    app.set_sync_status(message.clone());
                    app.set_oauth_settings_error(ui_message::translated(&app, &message));
                }
            }
        });
    });
}
