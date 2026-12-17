//! Settings > Data > Thunderbird: import the mail of a whole Thunderbird
//! profile into a Local folders account, and optionally save every attachment
//! as a file. The folders are asked for one after the other (the profile, the
//! attachments folder, and, the first time, an empty folder to keep the mail
//! in); the work then runs in the background and reports in the status line.
use super::*;
use rustmail_core::models::{
    AddPasswordAccountArgs, LocalFormat, MailConnectionSettings, MailProtocol,
};
use rustmail_core::thunderbird_profile::{ProfileImportOptions, ProgressFn};
use std::sync::Arc;

/// The address of the Local folders account the mail goes to. It is made the
/// first time and used again afterwards, so repeating an import adds nothing.
const ACCOUNT_EMAIL: &str = "thunderbird-import@localhost";

/// Where Thunderbird keeps its profiles on this system, if that folder exists.
fn default_profile_folder() -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(std::path::PathBuf::from)?;
    [
        home.join("Library/Thunderbird/Profiles"),
        home.join(".thunderbird"),
        home.join("snap/thunderbird/common/.thunderbird"),
        home.join(".var/app/org.mozilla.Thunderbird/.thunderbird"),
        home.join("AppData/Roaming/Thunderbird/Profiles"),
    ]
    .into_iter()
    .find(|path| path.is_dir())
}

fn is_empty_dir(path: &std::path::Path) -> bool {
    std::fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none())
}

/// The id of the Local folders account made by an earlier import, if any.
async fn existing_account(core: &rustmail_core::Core) -> Option<i64> {
    core.list_account_configs()
        .await
        .ok()?
        .into_iter()
        .find(|config| {
            config.mail_protocol == MailProtocol::Local
                && config.email.eq_ignore_ascii_case(ACCOUNT_EMAIL)
        })
        .map(|config| config.id)
}

/// Ask for everything, import, and return the line for the status bar.
async fn run(
    core: Arc<rustmail_core::Core>,
    save_attachments: bool,
    weak: slint::Weak<AppWindow>,
    cancel: Arc<std::sync::atomic::AtomicBool>,
) -> UiMessage {
    let mut dialog = rfd::AsyncFileDialog::new()
        .set_title("Choose your Thunderbird profile folder (it holds Mail and ImapMail)");
    if let Some(folder) = default_profile_folder() {
        dialog = dialog.set_directory(folder);
    }
    let Some(profile) = dialog.pick_folder().await else {
        return UiMessage::plain("Thunderbird import cancelled.");
    };
    let profile = profile.path().to_path_buf();
    let attachments = if save_attachments {
        match rfd::AsyncFileDialog::new()
            .set_title("Choose a folder for the attachments")
            .pick_folder()
            .await
        {
            Some(folder) => Some(folder.path().to_path_buf()),
            None => return UiMessage::plain("Thunderbird import cancelled."),
        }
    } else {
        None
    };
    let account_id = match existing_account(&core).await {
        Some(id) => id,
        None => {
            let Some(folder) = rfd::AsyncFileDialog::new()
                .set_title("Choose a new or empty folder to keep the imported mail in")
                .pick_folder()
                .await
            else {
                return UiMessage::plain("Thunderbird import cancelled.");
            };
            let path = folder.path().to_path_buf();
            if !is_empty_dir(&path) {
                return UiMessage::detail(
                    "Could not import the Thunderbird profile: {}",
                    "choose an empty folder for the imported mail",
                );
            }
            let created = core
                .add_account_password(AddPasswordAccountArgs {
                    email: ACCOUNT_EMAIL.into(),
                    display_name: Some("Thunderbird import".into()),
                    username: String::new(),
                    password: String::new(),
                    mail_protocol: MailProtocol::Local,
                    jmap_url: String::new(),
                    imap_host: String::new(),
                    imap_port: 0,
                    smtp_host: String::new(),
                    smtp_port: 0,
                    connection: MailConnectionSettings {
                        local_path: path.to_string_lossy().into_owned(),
                        local_format: LocalFormat::Maildir,
                        ..Default::default()
                    },
                    smtp_password: None,
                    client_key_pem: None,
                })
                .await;
            match created {
                Ok(account) => account.id,
                Err(error) => {
                    return UiMessage::detail(
                        "Could not import the Thunderbird profile: {}",
                        error,
                    );
                }
            }
        }
    };
    let progress: ProgressFn = {
        let weak = weak.clone();
        Arc::new(move |step| {
            let _ = weak.upgrade_in_event_loop(move |app| {
                app.set_sync_status(UiMessage::three_arguments(
                    "Importing Thunderbird mail: folder {} of {}: {}",
                    step.done,
                    step.total,
                    step.folder,
                ));
            });
        })
    };
    let saving = attachments.is_some();
    match core
        .import_thunderbird_profile(
            profile,
            account_id,
            ProfileImportOptions {
                attachments_dir: attachments,
                cancel: Some(cancel),
            },
            Some(progress),
        )
        .await
    {
        Ok(report) if report.cancelled => UiMessage::three_arguments(
            "Thunderbird import stopped: {} messages filed, {} already there, {} problems. Run it again to continue.",
            report.imported,
            report.already_there,
            report.skipped.len(),
        ),
        Ok(report) if saving => UiMessage::three_arguments(
            "Thunderbird profile imported: {} messages and {} attachments saved as files; {} problems.",
            report.imported,
            report.attachments_saved,
            report.skipped.len(),
        ),
        Ok(report) if report.filters + report.searches > 0 => UiMessage::three_arguments(
            "Thunderbird profile imported: {} messages, {} contacts and {} filter rules or saved searches added. Open the Thunderbird import account to read the mail.",
            report.imported,
            report.contacts,
            report.filters + report.searches,
        ),
        Ok(report) if report.contacts > 0 => UiMessage::three_arguments(
            "Thunderbird profile imported: {} messages and {} contacts added; {} problems. Open the Thunderbird import account to read the mail.",
            report.imported,
            report.contacts,
            report.skipped.len(),
        ),
        Ok(report) => UiMessage::three_arguments(
            "Thunderbird profile imported: {} messages, {} already there, {} problems. Open the Thunderbird import account to read them.",
            report.imported,
            report.already_there,
            report.skipped.len(),
        ),
        Err(error) => UiMessage::detail("Could not import the Thunderbird profile: {}", error),
    }
}

pub(super) fn register(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &Rc<tokio::runtime::Runtime>,
) {
    let ui = app.global::<ProfileImportUi>();
    // The import added an account or folders: read the accounts again.
    let (weak, finished_state, finished_runtime) =
        (app.as_weak(), Rc::clone(state), Rc::clone(runtime));
    ui.on_finished(move || {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let Some(core) = finished_state.borrow().core.clone() else {
            return;
        };
        let loaded = finished_runtime.block_on(async {
            let accounts = core.load_accounts().await?;
            let configs = core.load_account_configs().await?;
            Ok::<_, String>((accounts, configs))
        });
        if let Ok((accounts, configs)) = loaded {
            update_connected_accounts(&app, &finished_state, &finished_runtime, accounts, configs);
            refresh_rows_only(&app, &finished_state, &finished_runtime);
        }
    });
    let running: Rc<RefCell<Option<Arc<std::sync::atomic::AtomicBool>>>> =
        Rc::new(RefCell::new(None));
    let stop = Rc::clone(&running);
    ui.on_cancel(move || {
        if let Some(flag) = stop.borrow().as_ref() {
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    });
    let (weak, start_state, start_runtime) = (app.as_weak(), Rc::clone(state), Rc::clone(runtime));
    ui.on_start(move |save_attachments| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let ui = app.global::<ProfileImportUi>();
        if ui.get_busy() {
            return;
        }
        let Some(core) = start_state.borrow().core.as_ref().map(|c| c.file_core()) else {
            app.set_sync_status(UiMessage::plain(
                "Local data storage is unavailable for the Thunderbird import.",
            ));
            return;
        };
        ui.set_busy(true);
        let weak = weak.clone();
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        *running.borrow_mut() = Some(Arc::clone(&cancel));
        start_runtime.spawn(async move {
            let message = run(core, save_attachments, weak.clone(), cancel).await;
            let _ = weak.upgrade_in_event_loop(move |app| {
                let ui = app.global::<ProfileImportUi>();
                ui.set_busy(false);
                app.set_sync_status(message);
                ui.invoke_finished();
            });
        });
    });
}
