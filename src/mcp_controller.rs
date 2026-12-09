//! Agent access (C3): the settings for the local MCP server and its start.
//! The server itself is `rustmail_core::mcp`; it stays off until the person
//! turns it on here.
use super::*;
use rustmail_core::models::McpGrant;
use std::sync::Mutex;

/// The running server; dropping the handle stops it.
static RUNNING: Mutex<Option<rustmail_core::mcp::McpHandle>> = Mutex::new(None);
static RUNTIME: std::sync::OnceLock<tokio::runtime::Handle> = std::sync::OnceLock::new();

/// What the rows say until Save.
#[derive(Clone)]
struct Row {
    account_id: i64,
    email: String,
    shared: bool,
    folders: String,
}

static ROWS: Mutex<Vec<Row>> = Mutex::new(Vec::new());

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn folders_of(text: &str) -> Vec<String> {
    text.split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Starts or stops the server as the settings say; the port it listens on.
pub(crate) async fn restart(core: &rustmail_core::Core) -> Result<Option<u16>, String> {
    // Stop first, so the port is free again.
    *lock(&RUNNING) = None;
    match core.mcp_start().await {
        Ok(Some(handle)) => {
            let port = handle.port;
            *lock(&RUNNING) = Some(handle);
            Ok(Some(port))
        }
        Ok(None) => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

/// Starts the server at launch when the settings turn it on.
pub(crate) fn start_at_launch(core: std::sync::Arc<rustmail_core::Core>) {
    if let Some(handle) = RUNTIME.get() {
        handle.spawn(async move {
            if let Err(error) = restart(&core).await {
                tracing::warn!(%error, "the agent server did not start");
            }
        });
    }
}

fn show_rows(app: &AppWindow) {
    let rows: Vec<McpAccountRow> = lock(&ROWS)
        .iter()
        .map(|row| McpAccountRow {
            account_id: i32::try_from(row.account_id).unwrap_or(0),
            email: row.email.clone().into(),
            shared: row.shared,
            folders: row.folders.clone().into(),
        })
        .collect();
    app.global::<McpUi>()
        .set_rows(slint::ModelRc::new(slint::VecModel::from(rows)));
}

pub(super) fn register(app: &AppWindow, state: &Rc<RefCell<InboxState>>, runtime: &Rc<tokio::runtime::Runtime>) {
    let _ = RUNTIME.set(runtime.handle().clone());

    let (weak, state_for_load, runtime_for_load) = (app.as_weak(), Rc::clone(state), Rc::clone(runtime));
    app.global::<McpUi>().on_load(move || {
        let Some(core) = state_for_load.borrow().core.as_ref().map(|c| c.file_core()) else {
            return;
        };
        let weak = weak.clone();
        runtime_for_load.spawn(async move {
            let accounts = core.list_accounts().await.unwrap_or_default();
            let Ok(settings) = core.get_settings().await else {
                return;
            };
            let rows: Vec<Row> = accounts
                .iter()
                .map(|account| {
                    let grant = settings.mcp_grants.iter().find(|g| g.account_id == account.id);
                    Row {
                        account_id: account.id,
                        email: account.email.clone(),
                        shared: grant.is_some(),
                        folders: grant.map(|g| g.folders.join(", ")).unwrap_or_default(),
                    }
                })
                .collect();
            *lock(&ROWS) = rows;
            let _ = weak.upgrade_in_event_loop(move |app| {
                let ui = app.global::<McpUi>();
                ui.set_enabled(settings.mcp_enabled);
                ui.set_port(settings.mcp_port.to_string().into());
                show_rows(&app);
            });
        });
    });

    app.global::<McpUi>().on_row_changed(move |index, shared, folders| {
        if let Some(row) = usize::try_from(index).ok().and_then(|i| lock(&ROWS).get_mut(i).map(|r| {
            r.shared = shared;
            r.folders = folders.to_string();
        })) {
            let () = row;
        }
    });

    let (weak, state_for_save, runtime_for_save) = (app.as_weak(), Rc::clone(state), Rc::clone(runtime));
    app.global::<McpUi>().on_save(move || {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let ui = app.global::<McpUi>();
        let Some(core) = state_for_save.borrow().core.as_ref().map(|c| c.file_core()) else {
            return;
        };
        let port = ui.get_port().trim().parse::<u16>().ok().filter(|port| *port >= 1024);
        let Some(port) = port else {
            ui.set_status(ui.get_port_text());
            return;
        };
        let enabled = ui.get_enabled();
        let grants: Vec<McpGrant> = lock(&ROWS)
            .iter()
            .filter(|row| row.shared)
            .map(|row| McpGrant {
                account_id: row.account_id,
                folders: folders_of(&row.folders),
            })
            .collect();
        ui.set_status("".into());
        let weak = app.as_weak();
        runtime_for_save.spawn(async move {
            let saved = async {
                let mut settings = core.get_settings().await.map_err(|e| e.to_string())?;
                settings.mcp_enabled = enabled;
                settings.mcp_port = port;
                settings.mcp_grants = grants;
                core.set_settings(settings).await.map_err(|e| e.to_string())?;
                restart(&core).await
            }
            .await;
            let _ = weak.upgrade_in_event_loop(move |app| {
                let ui = app.global::<McpUi>();
                let text = match saved {
                    Ok(Some(port)) => UiMessage::detail(
                        "Agent access is on at http://127.0.0.1:{}/mcp",
                        port,
                    ),
                    Ok(None) => UiMessage::plain("Agent access is off."),
                    Err(error) => UiMessage::detail("Agent access was not saved: {}", error),
                };
                ui.set_status(translated(&app, &text));
            });
        });
    });

    let (weak, state_for_token) = (app.as_weak(), Rc::clone(state));
    app.global::<McpUi>().on_show_token(move || {
        let (Some(app), Some(core)) = (weak.upgrade(), state_for_token.borrow().core.as_ref().map(|c| c.file_core())) else {
            return;
        };
        let ui = app.global::<McpUi>();
        match core.mcp_token() {
            Ok(token) => ui.set_token(token.into()),
            Err(error) => ui.set_status(error.to_string().into()),
        }
    });

    let (weak, state_for_activity) = (app.as_weak(), Rc::clone(state));
    app.global::<McpUi>().on_show_activity(move || {
        let (Some(app), Some(core)) = (weak.upgrade(), state_for_activity.borrow().core.as_ref().map(|c| c.file_core())) else {
            return;
        };
        let ui = app.global::<McpUi>();
        let lines = core.mcp_activity(20);
        ui.set_activity(if lines.is_empty() { ui.get_no_activity_text() } else { lines.join("\n").into() });
        let program = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "rustmail".into());
        ui.set_command(format!("{} {program} mcp", ui.get_command_text()).into());
    });

    let (weak, state_for_clear) = (app.as_weak(), Rc::clone(state));
    app.global::<McpUi>().on_clear_activity(move || {
        let (Some(app), Some(core)) = (weak.upgrade(), state_for_clear.borrow().core.as_ref().map(|c| c.file_core())) else {
            return;
        };
        core.mcp_clear_activity();
        app.global::<McpUi>().set_activity(app.global::<McpUi>().get_no_activity_text());
    });

    let (weak, state_for_reset) = (app.as_weak(), Rc::clone(state));
    app.global::<McpUi>().on_reset_token(move || {
        let (Some(app), Some(core)) = (weak.upgrade(), state_for_reset.borrow().core.as_ref().map(|c| c.file_core())) else {
            return;
        };
        let ui = app.global::<McpUi>();
        match core.mcp_reset_token() {
            Ok(token) => {
                ui.set_token(token.into());
                ui.set_status(ui.get_reset_text());
            }
            Err(error) => ui.set_status(error.to_string().into()),
        }
    });
}

/// Runs the stdio bridge when the program was started as `rustmail mcp`, before
/// any window or database opens, and returns its exit code.
pub fn run_mcp_bridge_if_requested() -> Option<i32> {
    if std::env::args_os().nth(1).as_deref() != Some(std::ffi::OsStr::new("mcp")) {
        return None;
    }
    let data_dir = match rustmail_core::config::Paths::default_dirs() {
        Ok(paths) => paths.data_dir,
        Err(error) => {
            eprintln!("Rustmail's agent connection cannot find its data folder: {error}");
            return Some(1);
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("Rustmail's agent connection could not start: {error}");
            return Some(1);
        }
    };
    Some(runtime.block_on(rustmail_core::mcp::bridge::run(
        &data_dir,
        tokio::io::BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
    )))
}
