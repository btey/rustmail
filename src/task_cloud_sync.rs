//! The "task list in Microsoft 365 or Google" row of the Tasks settings: the
//! optional sync with Microsoft To Do and Google Tasks. It sits next to the
//! CalDAV row (`settings_controller`) and works the same way: entry 0 is "Not
//! synced", the other entries are `account · list`, "Find task lists" asks the
//! services, and a choice turns that list on. Google asks for its permission in
//! the browser the first time the lists are looked up.
use super::*;
use rustmail_core::tasks::{RemoteSyncInfo, TaskListChoice};

/// The key of a choice: `<account>|<list id>|<name>`, with `|<project id>`
/// when the list fills an existing project.
fn key(account_id: i64, list: &TaskListChoice, project: Option<i64>) -> String {
    match project {
        Some(project) => format!("{account_id}|{}|{}|{project}", list.url, list.name),
        None => format!("{account_id}|{}|{}", list.url, list.name),
    }
}

type Choice = (i64, TaskListChoice, Option<i64>);

fn parse_key(key: &str) -> Option<Choice> {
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
    (!url.is_empty()).then_some((account_id, TaskListChoice { url, name }, project))
}

fn clock_text(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|at| at.with_timezone(&chrono::Local).format("%H:%M").to_string())
        .unwrap_or_default()
}

/// Whether an error says Google Tasks still needs the user's permission.
fn needs_consent(error: &rustmail_core::error::CoreError) -> bool {
    error
        .to_string()
        .contains(rustmail_core::tasks::google_tasks::CONSENT_NEEDED)
}

fn show(
    app: &AppWindow,
    accounts: &[RemoteSyncInfo],
    found: &[(RemoteSyncInfo, TaskListChoice)],
    projects: &[(i64, String)],
    status: Option<UiMessage>,
) {
    let ui = app.global::<TaskSettingsUi>();
    ui.set_cloud_sync_available(!accounts.is_empty());
    let mut labels = vec![translated(app, &UiMessage::plain("Not synced")).to_string()];
    let mut keys = vec![String::new()];
    let mut selected = 0usize;
    let mut add = |account: &RemoteSyncInfo,
                   list: TaskListChoice,
                   project: Option<(i64, &str)>,
                   current: bool| {
        let key = key(account.account_id, &list, project.map(|(id, _)| id));
        if keys.contains(&key) {
            return;
        }
        if current && selected == 0 {
            selected = labels.len();
        }
        match project {
            Some((_, project_name)) => {
                labels.push(format!("{} · {} → {}", account.email, list.name, project_name));
            }
            None => labels.push(format!("{} · {}", account.email, list.name)),
        }
        keys.push(key);
    };
    for account in accounts
        .iter()
        .filter(|account| account.enabled && !account.list_id.is_empty())
    {
        let list = TaskListChoice {
            url: account.list_id.clone(),
            name: account.list_name.clone(),
        };
        add(account, list, None, true);
    }
    for (account, list) in found {
        add(account, list.clone(), None, false);
        for (id, name) in projects.iter().take(8) {
            add(account, list.clone(), Some((*id, name.as_str())), false);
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
    ui.set_cloud_sync_choices(model(labels));
    ui.set_cloud_sync_keys(model(keys));
    ui.set_cloud_sync_index(i32::try_from(selected).unwrap_or(0));
    let message = status.or_else(|| {
        accounts
            .iter()
            .find(|account| account.enabled)
            .map(|account| match (&account.last_error, account.last_synced_at) {
                (Some(error), _) => UiMessage::detail("Task sync problem: {}", error),
                (None, Some(at)) => UiMessage::detail("Tasks last synced at {}", clock_text(at)),
                (None, None) => UiMessage::plain("Waiting for the first task sync…"),
            })
    });
    ui.set_cloud_sync_status(message.map(|m| translated(app, &m)).unwrap_or_default());
}

/// Load the Microsoft 365 and Google accounts and what they sync.
pub(crate) fn refresh(
    app: &AppWindow,
    core: std::sync::Arc<rustmail_core::Core>,
    runtime: &tokio::runtime::Handle,
) {
    let weak = app.as_weak();
    runtime.spawn(async move {
        let accounts = core.task_remote_accounts().await.unwrap_or_default();
        let _ = weak.upgrade_in_event_loop(move |app| show(&app, &accounts, &[], &[], None));
    });
}

pub(super) fn register(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &Rc<tokio::runtime::Runtime>,
    opener: ExternalUrlOpener,
) {
    // "Find task lists": ask each account's service what it offers.
    let app_weak = app.as_weak();
    let state_for_find = Rc::clone(state);
    let runtime_for_find = Rc::clone(runtime);
    app.global::<TaskSettingsUi>()
        .on_find_cloud_sync_lists(move || {
            let Some(app) = app_weak.upgrade() else {
                return;
            };
            let Some(core) = state_for_find.borrow().core.as_ref().map(|c| c.file_core()) else {
                return;
            };
            let ui = app.global::<TaskSettingsUi>();
            if ui.get_cloud_sync_busy() {
                return;
            }
            ui.set_cloud_sync_busy(true);
            ui.set_cloud_sync_status(translated(
                &app,
                &UiMessage::plain("Looking for task lists…"),
            ));
            let weak = app.as_weak();
            let opener = opener.clone();
            runtime_for_find.spawn(async move {
                let accounts = core.task_remote_accounts().await.unwrap_or_default();
                let projects = core.task_remote_projects().await.unwrap_or_default();
                let mut found = Vec::new();
                let mut failure: Option<String> = None;
                for account in &accounts {
                    let mut lists = core.task_remote_lists(account.account_id).await;
                    // Google asks for its permission here, in the browser, and
                    // only because the user pressed "Find task lists".
                    if matches!(&lists, Err(error) if needs_consent(error)) {
                        let browser = weak.clone();
                        let _ = weak.upgrade_in_event_loop(|app| {
                            app.set_oauth_authorization_url("".into());
                            app.set_oauth_browser_error(false);
                            app.set_oauth_in_progress(true);
                            app.global::<TaskSettingsUi>().set_cloud_sync_status(translated(
                                &app,
                                &UiMessage::plain("Authorize Google Tasks in your browser."),
                            ));
                        });
                        let opener = opener.clone();
                        let granted = core
                            .task_remote_grant_google(account.account_id, move |url| {
                                oauth_browser::begin(browser, url, opener)
                            })
                            .await;
                        let _ = weak.upgrade_in_event_loop(|app| app.set_oauth_in_progress(false));
                        lists = match granted {
                            Ok(()) => core.task_remote_lists(account.account_id).await,
                            Err(error) => Err(error),
                        };
                    }
                    match lists {
                        Ok(lists) => {
                            found.extend(lists.into_iter().map(|list| (account.clone(), list)));
                        }
                        Err(error) => {
                            failure.get_or_insert(error.to_string());
                        }
                    }
                }
                let _ = weak.upgrade_in_event_loop(move |app| {
                    app.global::<TaskSettingsUi>().set_cloud_sync_busy(false);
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
                    show(&app, &accounts, &found, &projects, Some(status));
                });
            });
        });

    // A choice in the row: sync that list, or stop syncing.
    let app_weak = app.as_weak();
    let state_for_save = Rc::clone(state);
    let runtime_for_save = Rc::clone(runtime);
    app.global::<TaskSettingsUi>().on_save_cloud_sync(move |index| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let Some(core) = state_for_save.borrow().core.as_ref().map(|c| c.file_core()) else {
            return;
        };
        let ui = app.global::<TaskSettingsUi>();
        let key = usize::try_from(index)
            .ok()
            .and_then(|i| slint::Model::row_data(&ui.get_cloud_sync_keys(), i))
            .unwrap_or_default()
            .to_string();
        ui.set_cloud_sync_index(index.max(0));
        let chosen = parse_key(&key);
        let weak = app.as_weak();
        runtime_for_save.spawn(async move {
            let result: Result<UiMessage, rustmail_core::error::CoreError> = async {
                // One list at a time: choosing another account's list (or
                // "Not synced") stops the others.
                for account in core.task_remote_accounts().await?.iter().filter(|account| {
                    account.enabled
                        && !matches!(&chosen, Some((id, ..)) if *id == account.account_id)
                }) {
                    core.task_remote_set(account.account_id, None, None).await?;
                }
                Ok(match chosen {
                    Some((account_id, list, project)) => {
                        let name = list.name.clone();
                        core.task_remote_set(account_id, Some(list), project).await?;
                        UiMessage::detail("Tasks of “{}” now sync with the server.", name)
                    }
                    None => UiMessage::plain("Task sync turned off. Your tasks stay here."),
                })
            }
            .await;
            let accounts = core.task_remote_accounts().await.unwrap_or_default();
            let _ = weak.upgrade_in_event_loop(move |app| {
                let status = result.unwrap_or_else(|error| {
                    UiMessage::detail("Could not change the task sync: {}", error)
                });
                show(&app, &accounts, &[], &[], Some(status));
            });
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_choice_key_keeps_the_account_list_name_and_project() {
        let list = TaskListChoice {
            url: "L1".into(),
            name: "Home | Garden".into(),
        };
        let plain = key(7, &list, None);
        let (account, parsed, project) = parse_key(&plain).unwrap();
        assert_eq!((account, parsed.url.as_str(), parsed.name.as_str(), project), (7, "L1", "Home | Garden", None));
        let mapped = key(7, &list, Some(42));
        let (_, parsed, project) = parse_key(&mapped).unwrap();
        assert_eq!((parsed.name.as_str(), project), ("Home | Garden", Some(42)));
        assert!(parse_key("").is_none());
        assert!(parse_key("7||x").is_none());
    }
}
