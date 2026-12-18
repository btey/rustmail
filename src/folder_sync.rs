//! "Folders to sync" in Settings > Accounts: every folder of a plain IMAP
//! account with its switch.

use super::*;

fn rows(
    choices: Vec<rustmail_core::models::FolderSyncChoice>,
) -> slint::ModelRc<FolderSyncRow> {
    slint::ModelRc::new(slint::VecModel::from(
        choices
            .into_iter()
            .map(|choice| FolderSyncRow {
                folder_id: i32::try_from(choice.folder_id).unwrap_or(-1),
                name: choice.name.into(),
                synced: choice.synced,
                always: choice.always,
            })
            .collect::<Vec<_>>(),
    ))
}

/// Show the list (or the reason there is none) once it is read.
fn show(app: &AppWindow, account_id: i32, result: Result<Vec<rustmail_core::models::FolderSyncChoice>, String>) {
    let ui = app.global::<FolderSyncUi>();
    // The person may have closed the list or opened another meanwhile.
    if ui.get_account_id() != account_id {
        return;
    }
    ui.set_busy(false);
    match result {
        Ok(choices) => {
            ui.set_error("".into());
            ui.set_rows(rows(choices));
        }
        Err(error) => {
            ui.set_rows(rows(Vec::new()));
            ui.set_error(error.into());
        }
    }
}

pub(super) fn register(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &Rc<tokio::runtime::Runtime>,
) {
    let ui = app.global::<FolderSyncUi>();
    {
        let (weak, state, runtime) = (app.as_weak(), Rc::clone(state), Rc::clone(runtime));
        ui.on_open(move |account_id| {
            let Some(app) = weak.upgrade() else {
                return;
            };
            let ui = app.global::<FolderSyncUi>();
            ui.set_account_id(account_id);
            ui.set_error("".into());
            ui.set_rows(rows(Vec::new()));
            let Some(core) = state.borrow().core.as_ref().map(|core| core.file_core()) else {
                return;
            };
            ui.set_busy(true);
            let weak = weak.clone();
            runtime.spawn(async move {
                let result = core
                    .folder_sync_choices(i64::from(account_id))
                    .await
                    .map_err(|error| error.to_string());
                let _ = weak.upgrade_in_event_loop(move |app| show(&app, account_id, result));
            });
        });
    }
    {
        let weak = app.as_weak();
        ui.on_close(move || {
            if let Some(app) = weak.upgrade() {
                let ui = app.global::<FolderSyncUi>();
                ui.set_account_id(0);
                ui.set_rows(rows(Vec::new()));
            }
        });
    }
    {
        let (weak, state, runtime) = (app.as_weak(), Rc::clone(state), Rc::clone(runtime));
        ui.on_toggle(move |folder_id, synced| {
            let Some(app) = weak.upgrade() else {
                return;
            };
            let Some(core) = state.borrow().core.as_ref().map(|core| core.file_core()) else {
                return;
            };
            let account_id = app.global::<FolderSyncUi>().get_account_id();
            app.global::<FolderSyncUi>().set_busy(true);
            let weak = weak.clone();
            runtime.spawn(async move {
                let changed = core
                    .set_folder_synced(i64::from(folder_id), synced)
                    .await
                    .map_err(|error| error.to_string());
                // Read the list again either way, so the switches show what
                // is stored.
                let result = core
                    .folder_sync_choices(i64::from(account_id))
                    .await
                    .map_err(|error| error.to_string());
                let _ = weak.upgrade_in_event_loop(move |app| {
                    if let Err(error) = changed {
                        app.set_render_status(UiMessage::detail(
                            "Could not change the folder: {}",
                            error,
                        ));
                    }
                    show(&app, account_id, result);
                });
            });
        });
    }
}
