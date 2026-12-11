//! Settings > Preferences > Qubes OS features: the master switch and the
//! options (see `rustmail_core::qubes` and ROADMAP Phase 16). The card is only
//! shown in Qubes OS. Saving applies the options at once.
use super::*;

/// Shows the saved Qubes settings in the UI.
pub(super) fn show(ui: &QubesUi<'_>, settings: &rustmail_core::models::Settings) {
    ui.set_available(rustmail_core::qubes::is_qubes());
    ui.set_enabled(settings.qubes_features);
    ui.set_neutral_hello(settings.qubes_neutral_hello);
    ui.set_link_mode(i32::from(settings.qubes_link_mode.min(1)));
    ui.set_link_qube(settings.qubes_link_qube.clone().into());
    ui.set_preview_disposable(settings.qubes_preview_disposable);
}

/// The qube name for links as it will be saved: empty or valid, else refused.
pub(super) fn checked_qube(text: &str) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() || rustmail_core::qubes::valid_qube(text) {
        Ok(text.to_owned())
    } else {
        Err("The qube name is not valid.".to_owned())
    }
}

pub(super) fn register(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &Rc<tokio::runtime::Runtime>,
) {
    let ui = app.global::<QubesUi>();
    ui.set_available(rustmail_core::qubes::is_qubes());
    let (weak, state, runtime) = (app.as_weak(), Rc::clone(state), Rc::clone(runtime));
    ui.on_save(move || {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let ui = app.global::<QubesUi>();
        let Some(core) = state.borrow().core.clone() else {
            return;
        };
        let qube = match checked_qube(ui.get_link_qube().as_str()) {
            Ok(qube) => qube,
            Err(message) => {
                app.set_sync_status(UiMessage::detail(
                    "Could not save the Qubes OS settings: {}",
                    message,
                ));
                return;
            }
        };
        let (enabled, hello, mode, preview) = (
            ui.get_enabled(),
            ui.get_neutral_hello(),
            u8::try_from(ui.get_link_mode()).unwrap_or(0).min(1),
            ui.get_preview_disposable(),
        );
        // Saved before the next link or preview, so the choice applies at once.
        if let Err(error) =
            runtime.block_on(core.set_qubes_features(enabled, hello, mode, qube, preview))
        {
            app.set_sync_status(UiMessage::detail(
                "Could not save the Qubes OS settings: {}",
                error,
            ));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::checked_qube;

    #[test]
    fn a_link_qube_is_empty_or_a_valid_name() {
        assert_eq!(checked_qube("  work ").unwrap(), "work");
        assert_eq!(checked_qube("").unwrap(), "");
        assert_eq!(checked_qube("@dispvm:viewer").unwrap(), "@dispvm:viewer");
        assert!(checked_qube("-x").is_err());
        assert!(checked_qube("a b").is_err());
        assert!(checked_qube(&"a".repeat(65)).is_err());
    }
}
