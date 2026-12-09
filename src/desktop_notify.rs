//! Native desktop notifications. Text arrives already translated; the app
//! owns the on/off setting and passes only what should be shown.

/// One button on a notification. The id `"default"` is the notification
/// itself being clicked. `run` is called on the notification thread. Only
/// Linux notification servers report actions back, so elsewhere the fields
/// are never read.
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
pub(crate) struct NotificationAction {
    pub(crate) id: String,
    pub(crate) label: String,
    pub(crate) run: Box<dyn FnOnce() + Send>,
}

/// Show one notification without blocking the UI thread. Failures (no
/// notification service, a sandbox without access) are logged and never
/// reach the user: the in-app card is the primary announcement.
///
/// `on_click` runs on the notification thread when the user clicks the
/// notification (Linux notification servers only; elsewhere it is dropped).
/// The thread stays alive until the server closes the notification.
pub(crate) fn show(
    summary: String,
    body: String,
    sound: bool,
    on_click: Option<(String, Box<dyn FnOnce() + Send>)>,
) {
    let actions = on_click
        .into_iter()
        .map(|(label, run)| NotificationAction {
            id: "default".into(),
            label,
            run,
        })
        .collect();
    show_with_actions(summary, body, sound, actions);
}

/// [`show`] with any number of actions. Servers that support actions show the
/// non-default ones as buttons; others ignore them, so an action must never be
/// the only way to do something.
pub(crate) fn show_with_actions(
    summary: String,
    body: String,
    sound: bool,
    actions: Vec<NotificationAction>,
) {
    let spawned = std::thread::Builder::new()
        .name("desktop-notify".into())
        .spawn(move || {
            let mut notification = notify_rust::Notification::new();
            notification
                .appname("Rustmail")
                .summary(&summary)
                .body(&body);
            #[cfg(all(unix, not(target_os = "macos")))]
            if sound {
                notification.sound_name("message-new-instant");
            }
            #[cfg(not(all(unix, not(target_os = "macos"))))]
            let _ = sound;
            #[cfg(all(unix, not(target_os = "macos")))]
            for action in &actions {
                notification.action(&action.id, &action.label);
            }
            let handle = match notification.show() {
                Ok(handle) => handle,
                Err(error) => {
                    tracing::debug!("desktop notification not shown: {error}");
                    return;
                }
            };
            #[cfg(all(unix, not(target_os = "macos")))]
            if !actions.is_empty() {
                let mut actions = actions;
                handle.wait_for_action(|chosen| {
                    if let Some(at) = actions.iter().position(|action| action.id == chosen) {
                        (actions.remove(at).run)();
                    }
                });
            }
            #[cfg(not(all(unix, not(target_os = "macos"))))]
            let _ = (handle, actions);
        });
    if let Err(error) = spawned {
        tracing::debug!("desktop notification thread not started: {error}");
    }
}
