//! Exchange Online (Microsoft 365) account setup: reads the form fields of the
//! `ExchangeSetupUi` global, runs the chosen sign-in (pasted address, device
//! code or system browser) and adds the account once Microsoft Graph accepts
//! the sign-in. The tokens only ever go to the core, which stores them in the
//! credential store.
use super::*;
use std::sync::{Arc, Mutex};
use rustmail_core::exchange::{
    AddExchangeAccountArgs, ExchangeCloud, ExchangeEndpoint, ExchangeProxy, ExchangeSettings,
    ExchangeSignIn,
    auth::{AuthorizationRequest, TokenSet},
    settings::LOOPBACK_REDIRECT_URI,
};

/// A manual sign-in that waits for the user to paste the browser's address.
pub(super) struct PendingManual {
    core: CoreMailSource,
    settings: ExchangeSettings,
    proxy: ExchangeProxy,
    request: AuthorizationRequest,
    email: String,
    display_name: Option<String>,
    /// The account being edited or reconnected; `None` adds a new one.
    edit: Option<i64>,
}

pub(super) type Pending = Rc<RefCell<Option<PendingManual>>>;

/// The settings the edit form was filled from (account id and values), so
/// "Save" can tell whether a new sign-in is needed.
type Original = Arc<Mutex<Option<(i64, ExchangeSettings)>>>;

/// The settings typed into the form. Empty fields keep the engine defaults.
pub(super) fn settings_from_form(app: &AppWindow) -> ExchangeSettings {
    let ui = app.global::<ExchangeSetupUi>();
    let sign_in = ExchangeSignIn::from_str_lossy(ui.get_sign_in().as_str());
    let mut redirect_uri = ui.get_redirect_uri().trim().to_owned();
    if redirect_uri.is_empty() && sign_in == ExchangeSignIn::Browser {
        redirect_uri = LOOPBACK_REDIRECT_URI.to_owned();
    }
    ExchangeSettings {
        enabled: true,
        client_id: ui.get_client_id().trim().to_owned(),
        tenant: ui.get_tenant().trim().to_owned(),
        redirect_uri,
        scopes: ui.get_scopes().trim().to_owned(),
        cloud: ExchangeCloud::from_str_lossy(ui.get_cloud().as_str()),
        custom_login_url: ui.get_login_url().trim().to_owned(),
        custom_graph_url: ui.get_graph_url().trim().to_owned(),
        sign_in,
        endpoint: ExchangeEndpoint::from_str_lossy(ui.get_endpoint().as_str()),
        shared_mailbox: ui.get_mailbox().trim().to_owned(),
        ..ExchangeSettings::default()
    }
}

/// The proxy typed into the form. `Err` carries the message to show.
fn proxy_from_form(app: &AppWindow) -> Result<ExchangeProxy, UiMessage> {
    let ui = app.global::<ExchangeSetupUi>();
    proxy_from_fields(
        ui.get_proxy_kind().as_str(),
        ui.get_proxy_host().as_str(),
        ui.get_proxy_port().as_str(),
        ui.get_proxy_username().as_str(),
        ui.get_proxy_password().as_str(),
    )
}

/// The texts a saved proxy puts in the form: kind, host, port and user name.
/// The password is never shown: an empty field with the same user name keeps
/// the saved one.
fn proxy_form_texts(proxy: &ExchangeProxy) -> [String; 4] {
    [
        proxy.kind.as_str().to_owned(),
        proxy.host.clone(),
        if proxy.port == 0 {
            String::new()
        } else {
            proxy.port.to_string()
        },
        proxy.username.clone(),
    ]
}

fn fill_proxy_fields(app: &AppWindow, proxy: ExchangeProxy) {
    let ui = app.global::<ExchangeSetupUi>();
    let [kind, host, port, username] = proxy_form_texts(&proxy);
    ui.set_proxy_kind(kind.into());
    ui.set_proxy_host(host.into());
    ui.set_proxy_port(port.into());
    ui.set_proxy_username(username.into());
    ui.set_proxy_password("".into());
}

fn proxy_from_fields(
    kind: &str,
    host: &str,
    port: &str,
    username: &str,
    password: &str,
) -> Result<ExchangeProxy, UiMessage> {
    let port = match port.trim() {
        "" => 0,
        text => text
            .parse::<u16>()
            .ok()
            .filter(|port| *port != 0)
            .ok_or_else(|| UiMessage::plain("Proxy port must be between 1 and 65535."))?,
    };
    Ok(ExchangeProxy {
        kind: rustmail_core::models::ProxyKind::parse(kind).unwrap_or_default(),
        host: host.trim().to_owned(),
        port,
        username: username.trim().to_owned(),
        password: rustmail_core::models::SecretString::new(password),
    })
}

fn failed(error: impl std::fmt::Display) -> UiTaskUpdate {
    UiTaskUpdate {
        message: UiMessage::detail("Exchange sign-in failed: {}", error),
        accounts: None,
        calendar_connections: None,
        carddav_connections: None,
        calendar_error: None,
        account_removal: None,
        clear_account_form: false,
        finishes_account_setup: true,
        finishes_oauth: false,
        close_to_tray: None,
    }
}

fn reset_steps(app: slint::Weak<AppWindow>) {
    let _ = app.upgrade_in_event_loop(|app| {
        let ui = app.global::<ExchangeSetupUi>();
        ui.set_step("".into());
        ui.set_link("".into());
        ui.set_device_code("".into());
        ui.set_pasted("".into());
    });
}

fn done(core_message: UiMessage, accounts: Option<mail::AccountSnapshot>, clear: bool) -> UiTaskUpdate {
    UiTaskUpdate {
        message: core_message,
        accounts,
        calendar_connections: None,
        carddav_connections: None,
        calendar_error: None,
        account_removal: None,
        clear_account_form: clear,
        finishes_account_setup: true,
        finishes_oauth: false,
        close_to_tray: None,
    }
}

/// Verify the sign-in with Graph, store the tokens and add the account (or,
/// when `edit` names one, save the new settings and sign-in on it).
async fn finish(
    core: CoreMailSource,
    args: AddExchangeAccountArgs,
    edit: Option<i64>,
    tokens: TokenSet,
    app: slint::Weak<AppWindow>,
    updates: UiSender<UiTaskUpdate>,
) {
    reset_steps(app.clone());
    let _ = app.upgrade_in_event_loop(|app| {
        app.set_sync_status(UiMessage::plain(
            "Checking the sign-in with Microsoft Graph…",
        ));
    });
    if let Some(account_id) = edit {
        let result = core
            .file_core()
            .update_exchange_account_with_proxy(
                account_id,
                args.display_name.clone(),
                args.exchange.clone(),
                args.proxy.clone(),
                Some(tokens),
            )
            .await;
        let update = match result {
            Ok(account) => done(
                UiMessage::detail(
                    "Reconnected {}. Synchronization is resuming.",
                    account.email,
                ),
                core.load_account_snapshot().await.ok(),
                true,
            ),
            Err(error) => failed(error),
        };
        let _ = app.upgrade_in_event_loop(|app| {
            app.global::<ExchangeSetupUi>().set_edit_account_id(0);
        });
        let _ = updates.send(update).await;
        return;
    }
    let update = match core.file_core().add_exchange_account(args, tokens).await {
        Ok(account) => UiTaskUpdate {
            message: UiMessage::detail(
                "Connected {}. Initial sync is running in the background.",
                account.email,
            ),
            accounts: core.load_account_snapshot().await.ok(),
            calendar_connections: None,
            carddav_connections: None,
            calendar_error: None,
            account_removal: None,
            clear_account_form: true,
            finishes_account_setup: true,
            finishes_oauth: false,
            close_to_tray: None,
        },
        Err(error) => failed(error),
    };
    let _ = updates.send(update).await;
}

fn open_in_thread(opener: ExternalUrlOpener, url: String) {
    std::thread::spawn(move || {
        let _ = opener.open_authorization(&url);
    });
}

/// Start the sign-in chosen in the form. Called by the account form's add
/// button when the Exchange type is selected.
#[allow(clippy::too_many_arguments)]
pub(super) fn begin(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &Rc<tokio::runtime::Runtime>,
    updates: &UiSender<UiTaskUpdate>,
    opener: &ExternalUrlOpener,
    pending: &Pending,
    original: &Original,
    email: &str,
) {
    if app.get_account_setup_in_progress() {
        return;
    }
    let email = email.trim().to_owned();
    if email.is_empty() {
        app.set_sync_status(UiMessage::plain("Enter the Exchange mailbox address first."));
        return;
    }
    let Some(core) = state.borrow().core.clone() else {
        app.set_sync_status(UiMessage::plain(
            "Local mail data is unavailable. Retry startup.",
        ));
        return;
    };
    let settings = settings_from_form(app);
    if let Err(error) = settings.validate() {
        app.set_sync_status(UiMessage::detail("Exchange sign-in failed: {}", error));
        return;
    }
    let display_name = Some(app.get_advanced().display_name.trim().to_owned())
        .filter(|name| !name.is_empty());
    let ui = app.global::<ExchangeSetupUi>();
    let edit = Some(ui.get_edit_account_id())
        .filter(|id| *id != 0)
        .map(i64::from);
    let proxy = match proxy_from_form(app) {
        Ok(proxy) => proxy,
        Err(message) => {
            app.set_sync_status(message);
            return;
        }
    };
    // Every sign-in request goes through the proxy of the form. A saved
    // password that was left blank comes from the credential store.
    let proxy_url = match edit {
        Some(account_id) if proxy.password.is_empty() && !proxy.username.is_empty() => runtime
            .block_on(core.file_core().exchange_proxy_url(account_id, &proxy)),
        _ => proxy.url(),
    };
    let mut settings = settings;
    match proxy_url {
        Ok(url) => settings.proxy_url = url.unwrap_or_default(),
        Err(error) => {
            app.set_sync_status(UiMessage::detail("Exchange sign-in failed: {}", error));
            return;
        }
    }
    // Editing an account: settings that do not change what the sign-in was
    // issued for are saved at once, with no new sign-in.
    if let Some(account_id) = edit {
        let unchanged = !ui.get_force_sign_in()
            && original
                .lock()
                .ok()
                .and_then(|original| original.clone())
                .is_some_and(|(id, old)| id == account_id && !old.sign_in_differs(&settings));
        let offline = ui.get_work_offline();
        let days = |text: slint::SharedString| text.trim().parse::<u32>().unwrap_or(0);
        let (past_days, future_days) = (days(ui.get_calendar_past()), days(ui.get_calendar_future()));
        let flag_reminders = ui.get_flag_reminders();
        let flag_clear_completes = ui.get_flag_clear_completes();
        let send_through_draft = ui.get_send_through_draft();
        let limit_kb = days(ui.get_message_limit()).saturating_mul(1024);
        let body_days = days(ui.get_body_days());
        if unchanged {
            app.set_account_setup_in_progress(true);
            app.set_sync_status(UiMessage::plain("Checking the sign-in with Microsoft Graph…"));
            let (weak, updates) = (app.as_weak(), updates.clone());
            runtime.spawn(async move {
                // The offline switch is saved with the other settings.
                if let Err(error) = core
                    .file_core()
                    .set_exchange_work_offline(account_id, offline)
                    .await
                {
                    tracing::warn!("could not save the offline switch: {error}");
                }
                if let Err(error) = core
                    .file_core()
                    .set_exchange_calendar_window(account_id, past_days, future_days)
                    .await
                {
                    tracing::warn!("could not save the calendar window: {error}");
                }
                if let Err(error) = core
                    .file_core()
                    .set_exchange_flag_reminders(account_id, flag_reminders)
                    .await
                {
                    tracing::warn!("could not save the flag reminders switch: {error}");
                }
                if let Err(error) = core
                    .file_core()
                    .set_exchange_flag_clear_completes(account_id, flag_clear_completes)
                    .await
                {
                    tracing::warn!("could not save the flag clear switch: {error}");
                }
                if let Err(error) = core
                    .file_core()
                    .set_exchange_send_through_draft(account_id, send_through_draft)
                    .await
                {
                    tracing::warn!("could not save the send switch: {error}");
                }
                if let Err(error) = core
                    .file_core()
                    .set_exchange_offline_limits(account_id, limit_kb, body_days)
                    .await
                {
                    tracing::warn!("could not save the offline limits: {error}");
                }
                let update = match core
                    .file_core()
                    .update_exchange_account_with_proxy(
                        account_id,
                        display_name,
                        settings,
                        Some(proxy),
                        None,
                    )
                    .await
                {
                    Ok(account) => done(
                        UiMessage::detail(
                            "Reconnected {}. Synchronization is resuming.",
                            account.email,
                        ),
                        core.load_account_snapshot().await.ok(),
                        true,
                    ),
                    Err(error) => failed(error),
                };
                let _ = weak.upgrade_in_event_loop(|app| {
                    app.global::<ExchangeSetupUi>().set_edit_account_id(0);
                });
                let _ = updates.send(update).await;
            });
            return;
        }
    }
    app.set_account_setup_in_progress(true);
    match settings.sign_in {
        ExchangeSignIn::Manual => match core.file_core().exchange_begin_manual(&settings, Some(&email)) {
            Ok(request) => {
                ui.set_link(request.url.clone().into());
                ui.set_pasted("".into());
                ui.set_step("paste".into());
                app.set_sync_status(UiMessage::plain(
                    "Open the sign-in address, then paste the address the browser ends on.",
                ));
                *pending.borrow_mut() = Some(PendingManual {
                    core,
                    settings,
                    proxy,
                    request,
                    email,
                    display_name,
                    edit,
                });
            }
            Err(error) => {
                app.set_account_setup_in_progress(false);
                app.set_sync_status(UiMessage::detail("Exchange sign-in failed: {}", error));
            }
        },
        ExchangeSignIn::DeviceCode => {
            let weak = app.as_weak();
            let updates = updates.clone();
            app.set_sync_status(UiMessage::plain(
                "Enter the code at the sign-in address, then wait here.",
            ));
            runtime.spawn(async move {
                let device = match core.file_core().exchange_begin_device_code(&settings).await {
                    Ok(device) => device,
                    Err(error) => {
                        reset_steps(weak);
                        let _ = updates.send(failed(error)).await;
                        return;
                    }
                };
                let (code, link) = (device.user_code.clone(), device.verification_uri.clone());
                let _ = weak.upgrade_in_event_loop(move |app| {
                    let ui = app.global::<ExchangeSetupUi>();
                    ui.set_device_code(code.into());
                    ui.set_link(link.into());
                    ui.set_step("device".into());
                });
                match core.file_core().exchange_finish_device_code(&settings, &device).await {
                    Ok(tokens) => {
                        let args = AddExchangeAccountArgs {
                            email,
                            display_name,
                            exchange: settings,
                            proxy: Some(proxy),
                        };
                        finish(core, args, edit, tokens, weak, updates).await;
                    }
                    Err(error) => {
                        reset_steps(weak);
                        let _ = updates.send(failed(error)).await;
                    }
                }
            });
        }
        ExchangeSignIn::Browser => {
            let weak = app.as_weak();
            let updates = updates.clone();
            let opener = opener.clone();
            ui.set_step("browser".into());
            app.set_sync_status(UiMessage::plain(
                "Complete sign-in in your browser, or choose Cancel here.",
            ));
            runtime.spawn(async move {
                let open_weak = weak.clone();
                let result = core
                    .file_core()
                    .exchange_sign_in(&settings, Some(&email), move |url| {
                        let link = url.clone();
                        let _ = open_weak.upgrade_in_event_loop(move |app| {
                            app.global::<ExchangeSetupUi>().set_link(link.into());
                        });
                        open_in_thread(opener, url);
                        Ok(())
                    })
                    .await;
                match result {
                    Ok(tokens) => {
                        let args = AddExchangeAccountArgs {
                            email,
                            display_name,
                            exchange: settings,
                            proxy: Some(proxy),
                        };
                        finish(core, args, edit, tokens, weak, updates).await;
                    }
                    Err(error) => {
                        reset_steps(weak);
                        let _ = updates.send(failed(error)).await;
                    }
                }
            });
        }
    }
}

pub(super) fn register(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &Rc<tokio::runtime::Runtime>,
    updates: &UiSender<UiTaskUpdate>,
    opener: &ExternalUrlOpener,
) -> impl Fn(&AppWindow, &str) + 'static {
    let pending: Pending = Rc::new(RefCell::new(None));
    let original: Original = Arc::new(Mutex::new(None));
    let ui = app.global::<ExchangeSetupUi>();

    // Fill the form from an existing account (Settings > Accounts > Edit).
    let weak = app.as_weak();
    let (state_for_edit, runtime_for_edit, original_for_edit) =
        (Rc::clone(state), runtime.clone(), original.clone());
    ui.on_edit_account(move |account_id, force| {
        let Some(core) = state_for_edit.borrow().core.clone() else {
            return;
        };
        let (weak, original) = (weak.clone(), original_for_edit.clone());
        runtime_for_edit.spawn(async move {
            let settings = match core
                .file_core()
                .exchange_account_settings(i64::from(account_id))
                .await
            {
                Ok(settings) => settings,
                Err(error) => {
                    let _ = weak.upgrade_in_event_loop(move |app| {
                        app.set_sync_status(UiMessage::detail(
                            "Exchange sign-in failed: {}",
                            error,
                        ));
                    });
                    return;
                }
            };
            if let Ok(mut slot) = original.lock() {
                *slot = Some((i64::from(account_id), settings.clone()));
            }
            let proxy = core
                .file_core()
                .exchange_account_proxy(i64::from(account_id))
                .await
                .unwrap_or_default();
            let _ = weak.upgrade_in_event_loop(move |app| {
                let ui = app.global::<ExchangeSetupUi>();
                let send_through_draft = settings.send_through_draft();
                fill_proxy_fields(&app, proxy);
                ui.set_sign_in(settings.sign_in.as_str().into());
                ui.set_client_id(settings.client_id.into());
                ui.set_tenant(settings.tenant.into());
                ui.set_redirect_uri(settings.redirect_uri.into());
                ui.set_scopes(settings.scopes.into());
                ui.set_endpoint(settings.endpoint.as_str().into());
                ui.set_cloud(settings.cloud.as_str().into());
                ui.set_login_url(settings.custom_login_url.into());
                ui.set_graph_url(settings.custom_graph_url.into());
                ui.set_mailbox(settings.shared_mailbox.into());
                ui.set_work_offline(settings.work_offline);
                let days = |days: u32| if days == 0 { String::new() } else { days.to_string() };
                ui.set_calendar_past(days(settings.calendar_past_days).into());
                ui.set_calendar_future(days(settings.calendar_future_days).into());
                ui.set_flag_reminders(settings.flag_reminders);
                ui.set_flag_clear_completes(settings.flag_clear_completes);
                ui.set_send_through_draft(send_through_draft);
                ui.set_message_limit(days(settings.message_limit_kb.div_ceil(1024)).into());
                ui.set_body_days(days(settings.body_days).into());
                ui.set_force_sign_in(force);
                ui.set_edit_account_id(account_id);
            });
        });
    });

    let weak = app.as_weak();
    let (pending_for_submit, runtime_for_submit, updates_for_submit) =
        (pending.clone(), runtime.clone(), updates.clone());
    ui.on_submit_pasted(move |pasted| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let Some(manual) = pending_for_submit.borrow_mut().take() else {
            return;
        };
        let (weak, updates) = (app.as_weak(), updates_for_submit.clone());
        app.set_sync_status(UiMessage::plain(
            "Checking the sign-in with Microsoft Graph…",
        ));
        let pasted = pasted.to_string();
        runtime_for_submit.spawn(async move {
            let PendingManual {
                core,
                settings,
                proxy,
                request,
                email,
                display_name,
                edit,
            } = manual;
            match core
                .file_core()
                .exchange_finish_manual(&settings, &request, &pasted)
                .await
            {
                Ok(tokens) => {
                    let args = AddExchangeAccountArgs {
                        email,
                        display_name,
                        exchange: settings,
                        proxy: Some(proxy),
                    };
                    finish(core, args, edit, tokens, weak, updates).await;
                }
                Err(error) => {
                    reset_steps(weak);
                    let _ = updates.send(failed(error)).await;
                }
            }
        });
    });

    let weak = app.as_weak();
    let opener_for_link = opener.clone();
    ui.on_open_link(move || {
        if let Some(app) = weak.upgrade() {
            let link = app.global::<ExchangeSetupUi>().get_link().to_string();
            if !link.is_empty() {
                open_in_thread(opener_for_link.clone(), link);
            }
        }
    });

    let weak = app.as_weak();
    let (state_for_cancel, pending_for_cancel) = (Rc::clone(state), pending.clone());
    ui.on_cancel(move || {
        let Some(app) = weak.upgrade() else {
            return;
        };
        pending_for_cancel.borrow_mut().take();
        if let Some(core) = state_for_cancel.borrow().core.as_ref() {
            core.file_core().cancel_oauth();
        }
        let ui = app.global::<ExchangeSetupUi>();
        ui.set_step("".into());
        ui.set_link("".into());
        ui.set_device_code("".into());
        ui.set_pasted("".into());
        app.set_account_setup_in_progress(false);
        app.set_sync_status(UiMessage::plain("Exchange sign-in cancelled."));
    });

    let (state, runtime, updates, opener) = (
        Rc::clone(state),
        runtime.clone(),
        updates.clone(),
        opener.clone(),
    );
    move |app: &AppWindow, email: &str| {
        begin(
            app, &state, &runtime, &updates, &opener, &pending, &original, email,
        );
    }
}

#[cfg(test)]
mod proxy_form_tests {
    use super::*;

    #[test]
    fn the_proxy_fields_become_one_proxy_or_a_clear_error() {
        let proxy = proxy_from_fields("socks5", " proxy.example.org ", "1080", " ben ", "sesame")
            .unwrap();
        assert_eq!(proxy.kind, rustmail_core::models::ProxyKind::Socks5);
        assert_eq!((proxy.host.as_str(), proxy.port), ("proxy.example.org", 1080));
        assert_eq!(proxy.username, "ben");
        assert_eq!(proxy.password.expose(), "sesame");
        assert_eq!(
            proxy.url().unwrap().as_deref(),
            Some("socks5h://ben:sesame@proxy.example.org:1080")
        );
        // No proxy: the other fields are ignored.
        let none = proxy_from_fields("none", "ignored", "", "ben", "x").unwrap();
        assert_eq!(none.url().unwrap(), None);
        // A bad port is refused, and a proxy without host or port has no URL.
        assert!(proxy_from_fields("http", "h", "70000", "", "").is_err());
        assert!(proxy_from_fields("http", "h", "0", "", "").is_err());
        assert!(proxy_from_fields("http", "", "3128", "", "").unwrap().url().is_err());
        assert!(proxy_from_fields("http", "h", "", "", "").unwrap().url().is_err());
    }

    #[test]
    fn a_saved_proxy_fills_the_form_without_its_password_and_reads_back() {
        let saved = proxy_from_fields("socks5", "proxy.example.org", "1080", "ben", "sesame")
            .unwrap();
        let [kind, host, port, username] = proxy_form_texts(&saved);
        assert_eq!(
            (kind.as_str(), host.as_str(), port.as_str(), username.as_str()),
            ("socks5", "proxy.example.org", "1080", "ben")
        );
        // Saving with the password field left empty keeps the user name.
        let back = proxy_from_fields(&kind, &host, &port, &username, "").unwrap();
        assert_eq!(back.kind, rustmail_core::models::ProxyKind::Socks5);
        assert_eq!((back.host.as_str(), back.port), ("proxy.example.org", 1080));
        assert_eq!(back.username, "ben");
        assert!(back.password.is_empty());
        // An account without a proxy clears the fields an earlier edit left.
        assert_eq!(
            proxy_form_texts(&ExchangeProxy::default()),
            ["none".to_owned(), String::new(), String::new(), String::new()]
        );
    }
}
