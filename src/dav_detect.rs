//! "Find server" next to the CalDAV and CardDAV addresses (D2): asks the
//! email's own domain for its well-known address and fills the field.
use super::*;
use rustmail_core::autoconfig::DavKind;

pub(super) fn register(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &Rc<tokio::runtime::Runtime>,
) {
    let (weak, state, runtime) = (app.as_weak(), Rc::clone(state), Rc::clone(runtime));
    app.global::<DavDetectUi>().on_detect(move |kind, email| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let ui = app.global::<DavDetectUi>();
        if ui.get_busy() {
            return;
        }
        let Some(core) = state.borrow().core.as_ref().map(|c| c.file_core()) else {
            return;
        };
        let kind = if kind.as_str() == "contacts" {
            DavKind::Contacts
        } else {
            DavKind::Calendar
        };
        ui.set_busy(true);
        ui.set_status("".into());
        let (weak, email) = (weak.clone(), email.to_string());
        runtime.spawn(async move {
            let result = core.detect_dav_address(&email, kind).await;
            let _ = weak.upgrade_in_event_loop(move |app| {
                let ui = app.global::<DavDetectUi>();
                ui.set_busy(false);
                match result {
                    Ok(Some(address)) => {
                        match kind {
                            DavKind::Calendar => app.set_caldav_url(address.into()),
                            DavKind::Contacts => app.set_carddav_url(address.into()),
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
