//! "Open in a new window" in the message menu: the selected message, as plain
//! text, in a window of its own. Several can be open at once.

use crate::window_sizes::{self, Which};

use super::*;
use chrono::TimeZone;
use std::cell::RefCell as Cell_;

thread_local! {
    /// Windows kept alive while they are open (a Slint window closes when its
    /// last handle is dropped).
    static OPEN: Cell_<Vec<MessageWindow>> = const { Cell_::new(Vec::new()) };
}

thread_local! {
    /// The message a window asked to answer, read once by the composer action
    /// in place of the main window's selection.
    static TARGET: Cell_<Option<Target>> = const { Cell_::new(None) };
}

/// A list row and, within a conversation, the message of it.
pub(super) type Target = (MailMessage, Option<i64>);

pub(super) fn take_target() -> Option<Target> {
    TARGET.with(|target| target.borrow_mut().take())
}

/// Most windows kept open; opening more closes the oldest.
const MAX_WINDOWS: usize = 12;

/// Keep the window's size and close it.
fn close(window: &slint::Weak<MessageWindow>) {
    if let Some(window) = window.upgrade() {
        window_sizes::remember(window.window(), Which::Message);
        let _ = window.hide();
    }
}

/// Keep the size of a message window still open when the app quits: the
/// newest one's.
pub(crate) fn remember_open() {
    OPEN.with(|open| {
        if let Some(window) = open.borrow().iter().rev().find(|w| w.window().is_visible()) {
            window_sizes::remember(window.window(), Which::Message);
        }
    });
}

fn show(
    app: slint::Weak<AppWindow>,
    state: Rc<RefCell<InboxState>>,
    runtime: Rc<tokio::runtime::Runtime>,
    target: Target,
    text: rustmail_core::message_window::MessageText,
    risks: Vec<rustmail_core::risk::RiskSignal>,
    privacy: rustmail_core::privacy::PrivacyReport,
) {
    let Ok(window) = MessageWindow::new() else {
        return;
    };
    let date = chrono::Local
        .timestamp_millis_opt(text.date_ms)
        .single()
        .map(|date| crate::date_style::detail(&date))
        .unwrap_or_default();
    window.set_subject(text.subject.into());
    window.set_from(text.from.into());
    window.set_to(text.to.into());
    window.set_cc(text.cc.into());
    window.set_date(date.into());
    window.set_attachments(text.attachments.join(", ").into());
    window.set_body(crate::email_document::layout_safe(text.body).into());
    let rows: Vec<RiskRow> = risks.into_iter().map(crate::risk_controller::row).collect();
    window
        .global::<RiskUi>()
        .set_rows(ModelRc::new(VecModel::from(rows)));
    let count = |n: u32| i32::try_from(n).unwrap_or(i32::MAX);
    let ui = window.global::<RiskUi>();
    ui.set_hidden_images(count(privacy.hidden_images));
    ui.set_tracked_links(count(privacy.tracked_links));
    let own = window.as_weak();
    window.window().on_close_requested({
        let own = own.clone();
        move || {
            if let Some(window) = own.upgrade() {
                window_sizes::remember(window.window(), Which::Message);
            }
            slint::CloseRequestResponse::HideWindow
        }
    });
    let files = text.files.clone();
    window.on_act(move |action| {
        if action == "save_attachments" {
            let core = state.borrow().core.as_ref().map(|core| core.file_core());
            if let Some(core) = core
                && !files.is_empty()
            {
                runtime.spawn(crate::attachment_controller::save_all(
                    core,
                    crate::documents::default_provider(),
                    files.clone(),
                    app.clone(),
                ));
            }
            return;
        }
        if action == "close" {
            // After the key press has returned to the window.
            let own = own.clone();
            slint::Timer::single_shot(std::time::Duration::ZERO, move || close(&own));
            return;
        }
        let Some(app) = app.upgrade() else {
            return;
        };
        crate::window_controller::activate(&app, None);
        // Nothing being written is replaced. Filing, forwarding on as it is
        // and saving the sender do not touch the composer.
        let writes = !matches!(
            action.as_str(),
            "create_filter" | "add_contact" | "redirect"
        );
        if writes && app.get_compose_open() {
            crate::composer_window::keep_writing(&app);
            return;
        }
        if action == "show" {
            if let Some(id) = target.0.thread_id.and_then(|id| i32::try_from(id).ok()) {
                crate::tasks_controller::open_linked_mail(&app, &state, &runtime, id, "", None);
            }
            return;
        }
        TARGET.with(|slot| *slot.borrow_mut() = Some(target.clone()));
        app.invoke_compose_message_action(action);
    });
    present(window);
}

/// Put a window on screen at the usual size and keep it while it is open.
fn present(window: MessageWindow) {
    window_sizes::restore(window.window(), Which::Message);
    if window.show().is_err() {
        return;
    }
    OPEN.with(|open| {
        let mut open = open.borrow_mut();
        // A window the person closed is no longer visible: let it go.
        open.retain(|other| other.window().is_visible());
        if open.len() >= MAX_WINDOWS {
            let oldest = open.remove(0);
            let _ = oldest.hide();
        }
        open.push(window);
    });
}

/// A message as it was received, headers included.
pub(crate) fn show_original(subject: &str, text: String) {
    let Ok(window) = MessageWindow::new() else {
        return;
    };
    window.set_original(true);
    window.set_subject(subject.into());
    window.set_body(crate::email_document::layout_safe(text).into());
    let own = window.as_weak();
    window.window().on_close_requested({
        let own = own.clone();
        move || {
            if let Some(window) = own.upgrade() {
                window_sizes::remember(window.window(), Which::Message);
            }
            slint::CloseRequestResponse::HideWindow
        }
    });
    window.on_act(move |action| {
        if action == "close" {
            let own = own.clone();
            slint::Timer::single_shot(std::time::Duration::ZERO, move || close(&own));
        }
    });
    present(window);
}

pub(super) fn register(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &Rc<tokio::runtime::Runtime>,
) {
    let (weak, state, runtime) = (app.as_weak(), Rc::clone(state), Rc::clone(runtime));
    app.global::<OwnWindowUi>().on_open(move || {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let (core, row, conversation_message_id) = {
            let state = state.borrow();
            let row = state
                .selected_id
                .and_then(|id| state.messages.iter().find(|message| message.id == id))
                .cloned();
            let conversation_message_id = row.as_ref().and_then(|row| {
                (state.conversation_owner_id == Some(row.id))
                    .then(|| {
                        state
                            .conversation_messages
                            .get(state.conversation_selected_index)
                            .map(|message| i64::from(message.id))
                    })
                    .flatten()
            });
            (state.core.clone(), row, conversation_message_id)
        };
        let (Some(core), Some(row)) = (core, row) else {
            app.set_render_status(UiMessage::plain("Choose a message first."));
            return;
        };
        let engine = core.file_core();
        let weak = weak.clone();
        let target = (row.clone(), conversation_message_id);
        runtime.spawn(async move {
            let text = async {
                let source = core
                    .load_compose_source(&row, conversation_message_id)
                    .await
                    .map_err(|error| error.to_string())?;
                let text = engine
                    .message_text(source.message_id)
                    .await
                    .map_err(|error| error.to_string())?;
                // A failed check leaves the window without warnings.
                let risks = engine
                    .message_risks(source.message_id, false)
                    .await
                    .unwrap_or_default();
                let privacy = engine
                    .message_privacy(source.message_id, false)
                    .await
                    .unwrap_or_default();
                Ok::<_, String>((text, risks, privacy))
            }
            .await;
            let _ = weak.upgrade_in_event_loop(move |app| match text {
                Ok((text, risks, privacy)) => {
                    if let Some((state, runtime)) =
                        window_sizes::context()
                    {
                        show(app.as_weak(), state, runtime, target, text, risks, privacy);
                    }
                }
                Err(error) => app.set_render_status(UiMessage::detail(
                    "Could not open the message: {}",
                    error,
                )),
            });
        });
    });
}
