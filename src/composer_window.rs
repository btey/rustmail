//! "Move to a separate window" in the composer. There is one composer: the
//! main window keeps its text, editor and sending. The second window shows the
//! same state and hands every action back. A Slint window has its own copy of
//! every global, so the state is carried across by `Bridge::sync`.

use super::*;
use slint::winit_030::{EventResult, WinitWindowAccessor, winit};

/// How often the two windows are brought into step while the window is open.
const SYNC_EVERY: std::time::Duration = std::time::Duration::from_millis(30);

/// One value kept equal in both windows.
type Link = Box<dyn FnMut(&AppWindow, &ComposerWindow)>;

/// Copy whichever side changed since the last pass; the window wins when both
/// did, since that is where the person is typing.
fn link<T: Clone + PartialEq + 'static>(
    get_main: impl Fn(&AppWindow) -> T + 'static,
    set_main: impl Fn(&AppWindow, T) + 'static,
    get_own: impl Fn(&ComposerWindow) -> T + 'static,
    set_own: impl Fn(&ComposerWindow, T) + 'static,
) -> Link {
    let mut last: Option<T> = None;
    Box::new(move |main, own| {
        let (theirs, ours) = (get_main(main), get_own(own));
        let next = match &last {
            Some(last) if ours != *last => {
                set_main(main, ours.clone());
                ours
            }
            Some(last) if theirs == *last => return,
            _ => {
                set_own(own, theirs.clone());
                theirs
            }
        };
        last = Some(next);
    })
}

macro_rules! window_values {
    ($($get:ident / $set:ident),* $(,)?) => {
        vec![$(link(
            |main: &AppWindow| main.$get(),
            |main: &AppWindow, value| main.$set(value),
            |own: &ComposerWindow| own.$get(),
            |own: &ComposerWindow, value| own.$set(value),
        )),*]
    };
}

macro_rules! global_values {
    ($global:ty: $($get:ident / $set:ident),* $(,)?) => {
        vec![$(link(
            |main: &AppWindow| main.global::<$global>().$get(),
            |main: &AppWindow, value| main.global::<$global>().$set(value),
            |own: &ComposerWindow| own.global::<$global>().$get(),
            |own: &ComposerWindow, value| own.global::<$global>().$set(value),
        )),*]
    };
}

fn links() -> Vec<Link> {
    // The look comes first, so the editor is measured with the right fonts.
    let mut links = global_values!(AppTheme:
        get_preset / set_preset,
        get_custom_light_primary / set_custom_light_primary,
        get_custom_light_page_bg / set_custom_light_page_bg,
        get_custom_light_surface / set_custom_light_surface,
        get_custom_light_text / set_custom_light_text,
        get_custom_light_border / set_custom_light_border,
        get_custom_dark_primary / set_custom_dark_primary,
        get_custom_dark_page_bg / set_custom_dark_page_bg,
        get_custom_dark_surface / set_custom_dark_surface,
        get_custom_dark_text / set_custom_dark_text,
        get_custom_dark_border / set_custom_dark_border,
    );
    links.extend(global_values!(CornerUi: get_index / set_index));
    links.extend(global_values!(ComposeNews:
        get_news_account / set_news_account,
        get_newsgroups / set_newsgroups,
    ));
    links.extend(global_values!(WindowChrome:
        get_text_size / set_text_size,
        get_send_plain_text / set_send_plain_text,
    ));
    // Main window only: what it computes and the composer shows.
    links.push(link(
        |main| main.get_theme_mode(),
        |_, _| {},
        |own| own.get_theme_mode(),
        |own, value| own.set_theme_mode(value),
    ));
    links.push(link(
        |main| main.get_compose_notice(),
        |_, _| {},
        |own| own.get_compose_notice(),
        |own, value| own.set_compose_notice(value),
    ));
    links.push(link(
        |main| main.get_connected_accounts(),
        |_, _| {},
        |own| own.get_compose_accounts(),
        |own, value| own.set_compose_accounts(value),
    ));
    links.extend(window_values!(
        get_compose_mode / set_compose_mode,
        get_compose_to / set_compose_to,
        get_compose_cc / set_compose_cc,
        get_compose_bcc / set_compose_bcc,
        get_compose_subject / set_compose_subject,
        get_compose_body / set_compose_body,
        get_compose_sending / set_compose_sending,
        get_compose_account_id / set_compose_account_id,
        get_compose_contact_suggestions / set_compose_contact_suggestions,
        get_compose_attachments / set_compose_attachments,
        get_compose_templates / set_compose_templates,
        get_compose_attachment_summary / set_compose_attachment_summary,
        get_compose_from_label / set_compose_from_label,
        get_compose_notice_is_error / set_compose_notice_is_error,
        get_compose_selection_start / set_compose_selection_start,
        get_compose_selection_end / set_compose_selection_end,
        get_compose_editor_tiles / set_compose_editor_tiles,
        get_compose_editor_content_height / set_compose_editor_content_height,
        get_compose_editor_caret_x / set_compose_editor_caret_x,
        get_compose_editor_caret_y / set_compose_editor_caret_y,
        get_compose_editor_caret_height / set_compose_editor_caret_height,
        get_compose_bold_active / set_compose_bold_active,
        get_compose_italic_active / set_compose_italic_active,
        get_compose_underline_active / set_compose_underline_active,
        get_compose_strike_active / set_compose_strike_active,
        get_compose_code_active / set_compose_code_active,
        get_compose_active_link_url / set_compose_active_link_url,
    ));
    links.extend(global_values!(ComposeMode:
        get_mode / set_mode,
        get_quote_present / set_quote_present,
        get_quote_removed / set_quote_removed,
        get_quote_forward / set_quote_forward,
        get_quote_expanded / set_quote_expanded,
        get_quote_tiles / set_quote_tiles,
        get_quote_height / set_quote_height,
    ));
    links.extend(global_values!(AccountMailPreferences:
        get_composer_signature_picture / set_composer_signature_picture,
        get_composer_signature_names / set_composer_signature_names,
        get_composer_signature_index / set_composer_signature_index,
        get_composer_security / set_composer_security,
        get_composer_preferences_ready / set_composer_preferences_ready,
        get_composer_sender_identities / set_composer_sender_identities,
        get_composer_sender_names / set_composer_sender_names,
        get_composer_sender_index / set_composer_sender_index,
        get_composer_sender_email / set_composer_sender_email,
    ));
    links.extend(global_values!(SpellingUi: get_entries / set_entries));
    links.extend(global_values!(ComposeSecurityUi:
        get_available / set_available,
        get_smime / set_smime,
        get_touched / set_touched,
        get_sign / set_sign,
        get_encrypt / set_encrypt,
        get_open / set_open,
        get_busy / set_busy,
        get_own_names / set_own_names,
        get_own_fingerprints / set_own_fingerprints,
        get_own_index / set_own_index,
        get_recipients / set_recipients,
    ));
    links.extend(global_values!(ComposeScheduleUi:
        get_when / set_when,
        get_picking / set_picking,
        get_date / set_date,
        get_time / set_time,
        get_importance / set_importance,
    ));
    links.extend(global_values!(TaskComposeUi:
        get_active / set_active,
        get_after / set_after,
        get_follow_up / set_follow_up,
        get_follow_up_date / set_follow_up_date,
        get_follow_up_event / set_follow_up_event,
        get_calendar_name / set_calendar_name,
        get_calendar_menu / set_calendar_menu,
        get_checklist_menu / set_checklist_menu,
        get_tick_item / set_tick_item,
        get_tick_name / set_tick_name,
    ));
    links.extend(global_values!(SendUndoUi:
        get_can_undo / set_can_undo,
        get_remaining / set_remaining,
    ));
    links.extend(global_values!(ShareLinkUi: get_busy / set_busy));
    links.extend(global_values!(UserActions: get_editor_available / set_editor_available));
    links
}

struct Bridge {
    main: slint::Weak<AppWindow>,
    own: ComposerWindow,
    links: RefCell<Vec<Link>>,
    timer: slint::Timer,
}

impl Bridge {
    fn sync(&self) {
        let Some(main) = self.main.upgrade() else {
            return;
        };
        // A callback run from here may come back in; that pass can be skipped.
        let Ok(mut links) = self.links.try_borrow_mut() else {
            return;
        };
        for link in links.iter_mut() {
            link(&main, &self.own);
        }
        let subject = main.get_compose_subject();
        if !subject.is_empty() {
            self.own.set_window_title(subject);
        }
    }
}

thread_local! {
    static OPEN: RefCell<Option<Rc<Bridge>>> = const { RefCell::new(None) };
}

fn bridge() -> Option<Rc<Bridge>> {
    OPEN.with(|open| open.borrow().clone())
}

/// Whether the composer is open over the main window, which then leaves its
/// shortcuts alone. In its own window it does not block the main one.
pub(crate) fn in_main_window(app: &AppWindow) -> bool {
    app.get_compose_open() && !app.global::<ComposerWindowUi>().get_detached()
}

/// Bring the composer's window to the front, if it has one.
pub(crate) fn raise() {
    if let Some(bridge) = bridge() {
        bridge.own.window().with_winit_window(|window| {
            window.set_minimized(false);
            window.focus_window();
        });
    }
}

/// Something tried to start another message: say why not, and show this one.
pub(crate) fn keep_writing(app: &AppWindow) {
    let message = UiMessage::plain("Finish or close the message you are writing first.");
    app.set_render_status(message.clone());
    app.set_compose_notice(message);
    app.set_compose_notice_is_error(false);
    raise();
}

/// Run `action` on the main window between two passes, so it sees what was
/// just typed and the window shows what it did.
fn forward<R: Default>(
    bridge: &std::rc::Weak<Bridge>,
    action: impl FnOnce(&AppWindow) -> R,
) -> R {
    let Some(bridge) = bridge.upgrade() else {
        return R::default();
    };
    bridge.sync();
    let Some(main) = bridge.main.upgrade() else {
        return R::default();
    };
    let result = action(&main);
    bridge.sync();
    result
}

macro_rules! hand_back {
    ($bridge:ident, $on:expr, $invoke:ident($($arg:ident),*)) => {{
        let weak = Rc::downgrade(&$bridge);
        $on(move |$($arg),*| forward(&weak, |main| main.$invoke($($arg),*)));
    }};
}

macro_rules! hand_back_global {
    ($bridge:ident, $global:ty, $on:ident, $invoke:ident($($arg:ident),*)) => {{
        let weak = Rc::downgrade(&$bridge);
        $bridge.own.global::<$global>().$on(move |$($arg),*| {
            forward(&weak, |main| main.global::<$global>().$invoke($($arg),*))
        });
    }};
}

fn connect(bridge: &Rc<Bridge>) {
    let own = &bridge.own;
    hand_back!(bridge, |f| own.on_close_compose(f), invoke_close_compose());
    hand_back!(bridge, |f| own.on_save_compose(f), invoke_save_compose(a, b, c, d, e, g, h));
    hand_back!(bridge, |f| own.on_pick_compose_attachments(f), invoke_pick_compose_attachments());
    hand_back!(bridge, |f| own.on_remove_compose_attachment(f), invoke_remove_compose_attachment(a));
    hand_back!(bridge, |f| own.on_format_compose(f), invoke_format_compose(a, b, c, d));
    hand_back!(bridge, |f| own.on_link_compose(f), invoke_link_compose(a, b, c, d));
    hand_back!(bridge, |f| own.on_edit_compose_body(f), invoke_edit_compose_body(a, b, c, d));
    hand_back!(bridge, |f| own.on_update_compose_selection(f), invoke_update_compose_selection(a, b, c));
    hand_back!(bridge, |f| own.on_compose_history(f), invoke_compose_history(a));
    hand_back!(bridge, |f| own.on_compose_editor_pointer_event(f), invoke_compose_editor_pointer_event(a, b, c, d, e, g, h));
    hand_back!(bridge, |f| own.on_compose_editor_key_event(f), invoke_compose_editor_key_event(a, b, c, d, e));
    hand_back!(bridge, |f| own.on_search_compose_contacts(f), invoke_search_compose_contacts(a, b));
    hand_back!(bridge, |f| own.on_select_compose_contact(f), invoke_select_compose_contact(a, b));
    hand_back!(bridge, |f| own.on_refresh_email_templates(f), invoke_refresh_email_templates());
    hand_back!(bridge, |f| own.on_use_email_template(f), invoke_use_email_template(a));
    hand_back!(bridge, |f| own.on_save_email_template(f), invoke_save_email_template(a, b, c, d, e));
    hand_back!(bridge, |f| own.on_delete_email_template(f), invoke_delete_email_template(a));

    // The editor is laid out for the size it has in this window.
    let weak = Rc::downgrade(bridge);
    own.on_compose_editor_layout_changed(move |width, height, scroll_y, preedit| {
        forward(&weak, |main| {
            main.set_compose_editor_width(width);
            main.set_compose_editor_viewport_height(height);
            main.set_compose_editor_scroll_y(scroll_y);
            main.set_compose_editor_preedit_text(preedit);
            main.invoke_compose_editor_layout_changed();
        })
    });

    hand_back_global!(bridge, ComposeMode, on_insert_picture, invoke_insert_picture());
    hand_back_global!(bridge, ComposeMode, on_edit_quote, invoke_edit_quote());
    hand_back_global!(bridge, ComposeMode, on_remove_quote, invoke_remove_quote());
    hand_back_global!(bridge, ComposeMode, on_restore_quote, invoke_restore_quote());
    hand_back_global!(bridge, AccountMailPreferences, on_composer_account_changed, invoke_composer_account_changed(a));
    hand_back_global!(bridge, AccountMailPreferences, on_composer_signature, invoke_composer_signature(a));
    hand_back_global!(bridge, AccountMailPreferences, on_composer_sender, invoke_composer_sender(a));
    hand_back_global!(bridge, SpellingUi, on_menu_requested, invoke_menu_requested(a, b));
    hand_back_global!(bridge, SpellingUi, on_action, invoke_action(a));
    hand_back_global!(bridge, TaskComposeUi, on_choose_after, invoke_choose_after(a));
    hand_back_global!(bridge, TaskComposeUi, on_choose_follow_up, invoke_choose_follow_up(a));
    hand_back_global!(bridge, TaskComposeUi, on_choose_calendar, invoke_choose_calendar(a));
    hand_back_global!(bridge, TaskComposeUi, on_choose_tick, invoke_choose_tick(a));
    hand_back_global!(bridge, ScheduledUi, on_request, invoke_request());
    hand_back_global!(bridge, ComposeSecurityUi, on_load, invoke_load());
    hand_back_global!(bridge, ComposeSecurityUi, on_refresh_keys, invoke_refresh_keys());
    hand_back_global!(bridge, ComposeSecurityUi, on_find_key, invoke_find_key(a));
    hand_back_global!(bridge, ComposeSecurityUi, on_attach_key, invoke_attach_key());
    hand_back_global!(bridge, ComposeSecurityUi, on_pick, invoke_pick(a, b));
    hand_back_global!(bridge, ShareLinkUi, on_share, invoke_share());
    hand_back_global!(bridge, SendUndoUi, on_undo_send, invoke_undo_send());
    hand_back_global!(bridge, UserActions, on_edit_externally, invoke_edit_externally());

    // Closing the window closes the message, which asks before discarding.
    let weak = Rc::downgrade(bridge);
    own.window().on_close_requested(move || {
        if let Some(bridge) = weak.upgrade() {
            bridge.own.invoke_request_close();
        }
        slint::CloseRequestResponse::KeepWindowShown
    });

    let weak = Rc::downgrade(bridge);
    own.global::<ComposerWindowUi>().on_toggle(move || {
        let weak = weak.clone();
        // After the click has returned: its button goes with the window.
        slint::Timer::single_shot(std::time::Duration::ZERO, move || {
            if let Some(bridge) = weak.upgrade()
                && let Some(main) = bridge.main.upgrade()
            {
                bridge.sync();
                attach(&main);
            }
        });
    });
}

/// Files dropped on the composer's window are attached; with Shift held,
/// pictures go into the text. They arrive one event each, so they are gathered.
fn accept_files(bridge: &Rc<Bridge>) {
    let weak = Rc::downgrade(bridge);
    let dropped = Rc::new(RefCell::new(Vec::<String>::new()));
    let gather = Rc::new(slint::Timer::default());
    let shift = std::cell::Cell::new(false);
    let pictures = Rc::new(std::cell::Cell::new(false));
    bridge.own.window().on_winit_window_event(move |_, event| {
        match event {
            winit::event::WindowEvent::ModifiersChanged(state) => {
                shift.set(state.state().shift_key());
            }
            winit::event::WindowEvent::DroppedFile(path) => {
                // A name with a line break cannot be passed on in a list of lines.
                if let Some(path) = path.to_str().filter(|path| !path.contains(['\n', '\r'])) {
                    dropped.borrow_mut().push(path.to_owned());
                }
                if shift.get() {
                    pictures.set(true);
                }
                let (weak, dropped, pictures) = (weak.clone(), dropped.clone(), pictures.clone());
                gather.start(
                    slint::TimerMode::SingleShot,
                    std::time::Duration::from_millis(80),
                    move || {
                        let paths = dropped.borrow_mut().drain(..).collect::<Vec<_>>();
                        let paths = slint::SharedString::from(paths.join("\n"));
                        let as_pictures = pictures.replace(false);
                        forward(&weak, |main| {
                            if as_pictures {
                                main.invoke_drop_compose_pictures(paths);
                            } else {
                                main.invoke_drop_compose_attachments(paths);
                            }
                        });
                    },
                );
                return EventResult::PreventDefault;
            }
            _ => {}
        }
        EventResult::Propagate
    });
}

/// Move the composer into a window of its own.
fn detach(app: &AppWindow) -> Result<(), slint::PlatformError> {
    if bridge().is_some() || !app.get_compose_open() {
        return Ok(());
    }
    let own = ComposerWindow::new()?;
    crate::theme::register_composer_theme(&own);
    own.set_attachment_picker_supported(app.get_document_apis_supported());
    own.global::<ComposerWindowUi>().set_detached(true);
    let bridge = Rc::new(Bridge {
        main: app.as_weak(),
        own,
        links: RefCell::new(links()),
        timer: slint::Timer::default(),
    });
    bridge.sync();
    connect(&bridge);
    accept_files(&bridge);
    crate::window_sizes::restore(bridge.own.window(), crate::window_sizes::Which::Composer);
    bridge.own.show()?;
    app.global::<ComposerWindowUi>().set_detached(true);
    let weak = Rc::downgrade(&bridge);
    bridge
        .timer
        .start(slint::TimerMode::Repeated, SYNC_EVERY, move || {
            let Some(bridge) = weak.upgrade() else {
                return;
            };
            let Some(main) = bridge.main.upgrade() else {
                return;
            };
            if main.get_compose_open() {
                bridge.sync();
            } else {
                // Sent, saved or discarded.
                attach(&main);
            }
        });
    OPEN.with(|open| *open.borrow_mut() = Some(bridge));
    Ok(())
}

/// Bring the composer back into the main window.
fn attach(app: &AppWindow) {
    let Some(bridge) = OPEN.with(|open| open.borrow_mut().take()) else {
        return;
    };
    bridge.timer.stop();
    crate::window_sizes::remember(bridge.own.window(), crate::window_sizes::Which::Composer);
    let _ = bridge.own.hide();
    app.global::<ComposerWindowUi>().set_detached(false);
}

/// Keep the size of a composer window still open when the app quits.
pub(crate) fn remember_open() {
    if let Some(bridge) = bridge() {
        crate::window_sizes::remember(bridge.own.window(), crate::window_sizes::Which::Composer);
    }
}

pub(super) fn register(app: &AppWindow) {
    let weak = app.as_weak();
    app.global::<ComposerWindowUi>().on_toggle(move || {
        let weak = weak.clone();
        // After the click has returned: its button is about to be removed.
        slint::Timer::single_shot(std::time::Duration::ZERO, move || {
            let Some(app) = weak.upgrade() else { return };
            if let Err(error) = detach(&app) {
                app.set_compose_notice(UiMessage::detail(
                    "Could not open the message: {}",
                    error.to_string(),
                ));
                app.set_compose_notice_is_error(true);
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};

    /// A window of its own for each component, with no display.
    struct Headless;
    impl slint::platform::Platform for Headless {
        fn create_window_adapter(
            &self,
        ) -> Result<Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError> {
            Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
        }
    }

    #[test]
    fn the_two_windows_stay_in_step_and_actions_reach_the_main_one() {
        slint::platform::set_platform(Box::new(Headless)).unwrap();
        let app = AppWindow::new().unwrap();
        register(&app);
        app.set_compose_open(true);
        app.set_compose_to("ann@example.org".into());
        app.global::<ComposeMode>().set_quote_present(true);
        let closed = Rc::new(std::cell::Cell::new(0));
        let seen = Rc::clone(&closed);
        let weak = app.as_weak();
        app.on_save_compose(move |_, _, _, _, _, _, _| {
            // What was typed in the window is there when the action runs.
            let app = weak.upgrade().unwrap();
            assert_eq!(app.get_compose_to(), "bob@example.org");
            assert_eq!(app.get_compose_subject(), "Hi");
            seen.set(seen.get() + 1);
        });
        detach(&app).unwrap();
        assert!(!in_main_window(&app));
        let bridge = bridge().unwrap();
        let own = &bridge.own;
        assert_eq!(own.get_compose_to(), "ann@example.org");
        assert!(own.global::<ComposeMode>().get_quote_present());
        assert!(own.global::<ComposerWindowUi>().get_detached());

        // Typed in the window.
        own.set_compose_to("bob@example.org".into());
        own.global::<ComposeMode>().set_mode("plain".into());
        bridge.sync();
        assert_eq!(app.get_compose_to(), "bob@example.org");
        assert_eq!(app.global::<ComposeMode>().get_mode(), "plain");
        // Changed by the main window, such as by an automatic Cc.
        app.set_compose_cc("team@example.org".into());
        bridge.sync();
        assert_eq!(own.get_compose_cc(), "team@example.org");

        own.set_compose_subject("Hi".into());
        own.invoke_save_compose(1, "".into(), "".into(), "".into(), "".into(), "".into(), true);
        assert_eq!(closed.get(), 1);

        attach(&app);
        assert!(!app.global::<ComposerWindowUi>().get_detached());
        assert_eq!(app.get_compose_to(), "bob@example.org");
    }
}
