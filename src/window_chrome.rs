//! Integrated window frame and window controls.
//!
//! The "system" frame leaves decorations to the platform. The "integrated"
//! frame removes the title bar, draws the window controls over the top
//! corners of the application's own toolbars, and lets empty toolbar space
//! move the window. Each platform keeps the window-manager behavior users
//! already rely on:
//!
//! - Windows keeps its native frame, so DWM still provides the shadow, rounded
//!   corners, Aero Snap and the system menu. Only the caption is removed, and
//!   the drawn caption buttons are reported to Windows through non-client
//!   hit-testing, which also enables the Snap Layouts flyout.
//! - macOS keeps the native traffic lights over a transparent, full-size
//!   title bar and follows the system's title-bar double-click preference.
//! - Linux draws GTK-style controls in the order configured for GTK and KDE
//!   windows, follows the desktop's title-bar click actions, and asks the
//!   window manager for its window menu.

use crate::{AppWindow, WindowChrome};
use rustmail_core::models::normalized_window_frame;
use slint::ComponentHandle;
#[cfg(desktop)]
use slint::winit_030::{EventResult, WinitWindowAccessor, winit};
use std::cell::Cell;

#[cfg(linux_desktop)]
mod activation;
#[cfg(linux_desktop)]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod windows;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum WindowFrame {
    #[default]
    System,
    Integrated,
}

impl WindowFrame {
    pub(crate) fn parse(value: &str) -> Self {
        match normalized_window_frame(value) {
            "integrated" => Self::Integrated,
            _ => Self::System,
        }
    }

    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Integrated => "integrated",
        }
    }
}

/// What a title-bar gesture does, in the vocabulary GNOME and KWin share.
/// Linux follows every configurable action; Windows and macOS only map the
/// gestures their own title bars support.
#[cfg_attr(not(linux_desktop), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TitleBarAction {
    ToggleMaximize,
    Minimize,
    Close,
    Menu,
    Lower,
}

/// Platform name shared with the window controls; empty where the platform
/// always owns the window frame.
const PLATFORM: &str = if cfg!(target_os = "windows") {
    "windows"
} else if cfg!(target_os = "macos") {
    "macos"
} else if cfg!(linux_desktop) {
    "linux"
} else {
    ""
};

thread_local! {
    static STARTUP_FRAME: Cell<WindowFrame> = const { Cell::new(WindowFrame::System) };
}

/// Native window attributes for the main window, applied by the backend
/// selector before the window is created.
#[cfg(any(target_os = "windows", target_os = "macos"))]
#[cfg_attr(target_os = "windows", allow(unused_variables))]
pub(crate) fn window_attributes(
    startup: WindowFrame,
) -> impl Fn(winit::window::WindowAttributes) -> winit::window::WindowAttributes + 'static {
    move |attributes| {
        #[cfg(target_os = "windows")]
        let attributes = windows::window_attributes(attributes);
        #[cfg(target_os = "macos")]
        let attributes = macos::window_attributes(attributes, startup);
        attributes
    }
}

/// Prepare platform hooks that must observe native window creation. Call
/// after selecting the backend and before showing the main window.
pub(crate) fn prepare(startup: WindowFrame) {
    STARTUP_FRAME.set(startup);
    #[cfg(target_os = "windows")]
    windows::prepare(startup);
}

pub(crate) fn register(app: &AppWindow, runtime: &tokio::runtime::Runtime) {
    let chrome = app.global::<WindowChrome>();
    chrome.set_platform(PLATFORM.into());

    let weak = app.as_weak();
    chrome.on_minimize(move || {
        if let Some(app) = weak.upgrade() {
            app.window().set_minimized(true);
        }
    });
    let weak = app.as_weak();
    chrome.on_toggle_maximize(move || {
        if let Some(app) = weak.upgrade() {
            toggle_maximized(app.window());
        }
    });
    let weak = app.as_weak();
    chrome.on_close(move || {
        if let Some(app) = weak.upgrade() {
            close(app.window());
        }
    });

    #[cfg(linux_desktop)]
    linux::register(app, runtime);
    #[cfg(target_os = "windows")]
    windows::register(app);
    #[cfg(target_os = "macos")]
    macos::register(app);
    #[cfg(not(linux_desktop))]
    let _ = runtime;
    apply_preference(app, STARTUP_FRAME.get());

    #[cfg(desktop)]
    register_desktop_events(app);
}

#[cfg(desktop)]
fn register_desktop_events(app: &AppWindow) {
    let chrome = app.global::<WindowChrome>();
    let weak = app.as_weak();
    chrome.on_title_bar_gesture(move |gesture, x, y| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        if let Some(action) = title_bar_action(&app, &gesture) {
            perform(&app, action, x, y);
        }
    });

    // Slint keeps one winit event filter per window; this module owns it.
    let weak = app.as_weak();
    let pointer = Cell::new((0.0_f64, 0.0_f64));
    let modifiers = Cell::new(winit::keyboard::ModifiersState::empty());
    // Files dropped on the window arrive one event each; they are gathered and
    // handed to the composer once, a moment after the last one.
    let dropped = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
    let drop_timer = std::rc::Rc::new(slint::Timer::default());
    // Shift was held when a file of this drop was let go: pictures go into
    // the text instead of being attached.
    let drop_pictures = std::rc::Rc::new(Cell::new(false));
    app.window().on_winit_window_event(move |_, event| {
        let Some(app) = weak.upgrade() else {
            return EventResult::Propagate;
        };
        if matches!(
            event,
            winit::event::WindowEvent::CursorMoved { .. }
                | winit::event::WindowEvent::KeyboardInput { .. }
                | winit::event::WindowEvent::MouseInput { .. }
                | winit::event::WindowEvent::MouseWheel { .. }
                | winit::event::WindowEvent::Touch(_)
        ) {
            crate::profile_lock::touch();
        }
        match event {
            winit::event::WindowEvent::ModifiersChanged(state) => modifiers.set(state.state()),
            winit::event::WindowEvent::CursorMoved { position, .. } => {
                pointer.set((position.x, position.y));
            }
            // "Reverse scroll direction": the wheel is delivered to Slint again
            // with its vertical direction flipped, as Slint's own backend would.
            winit::event::WindowEvent::MouseWheel { delta, .. } if reverse_scroll() => {
                let scale = app.window().scale_factor();
                let (dx, dy) = match delta {
                    winit::event::MouseScrollDelta::LineDelta(x, y) => (x * 60.0, y * 60.0),
                    winit::event::MouseScrollDelta::PixelDelta(d) => {
                        (d.x as f32 / scale, d.y as f32 / scale)
                    }
                };
                let (x, y) = pointer.get();
                app.window()
                    .dispatch_event(slint::platform::WindowEvent::PointerScrolled {
                        position: slint::LogicalPosition::new(x as f32 / scale, y as f32 / scale),
                        delta_x: dx,
                        delta_y: -dy,
                    });
                return EventResult::PreventDefault;
            }
            // New message and Settings keys work wherever focus is, unless a
            // message is being written.
            winit::event::WindowEvent::KeyboardInput { event, .. }
                if event.state.is_pressed()
                    && !crate::composer_window::in_main_window(&app)
                    && crate::tabs::app_shortcut(&event.logical_key, modifiers.get()).is_some() =>
            {
                match crate::tabs::app_shortcut(&event.logical_key, modifiers.get()) {
                    Some(crate::tabs::AppShortcut::NewMessage) => {
                        if !app.get_settings_open() {
                            app.invoke_open_compose();
                        }
                    }
                    Some(crate::tabs::AppShortcut::Settings) => {
                        // With tabs, Settings gets a tab of its own.
                        if app.global::<crate::TabsUi>().get_enabled() {
                            app.global::<crate::TabsUi>().invoke_command("settings".into());
                        } else {
                            app.set_settings_open(true);
                        }
                    }
                    Some(crate::tabs::AppShortcut::Lock) => {
                        app.global::<crate::VaultUi>().invoke_lock_now();
                    }
                    None => {}
                }
                return EventResult::PreventDefault;
            }
            // Tab shortcuts work wherever focus is, as in a browser.
            winit::event::WindowEvent::KeyboardInput { event, .. }
                if event.state.is_pressed()
                    && app.global::<crate::TabsUi>().get_enabled()
                    && !crate::composer_window::in_main_window(&app) =>
            {
                if let Some(command) = crate::tabs::shortcut(&event.logical_key, modifiers.get()) {
                    app.global::<crate::TabsUi>()
                        .invoke_command(command.key().into());
                    return EventResult::PreventDefault;
                }
            }
            winit::event::WindowEvent::HoveredFile(_) if accepts_dropped_files(&app) => {
                app.set_compose_file_hover(true);
            }
            winit::event::WindowEvent::HoveredFileCancelled => {
                app.set_compose_file_hover(false);
            }
            winit::event::WindowEvent::DroppedFile(path) if accepts_dropped_files(&app) => {
                app.set_compose_file_hover(false);
                // A name with a line break cannot be passed on in a list of
                // lines; such a file is not attached.
                if let Some(path) = path.to_str().filter(|path| !path.contains(['\n', '\r'])) {
                    dropped.borrow_mut().push(path.to_owned());
                }
                if modifiers.get().shift_key() {
                    drop_pictures.set(true);
                }
                let (weak, dropped, drop_pictures) =
                    (app.as_weak(), dropped.clone(), drop_pictures.clone());
                drop_timer.start(
                    slint::TimerMode::SingleShot,
                    std::time::Duration::from_millis(80),
                    move || {
                        let paths = dropped.borrow_mut().drain(..).collect::<Vec<_>>().join("\n");
                        if let Some(app) = weak.upgrade() {
                            // Files dropped on the mail view start a message
                            // that carries them.
                            if !app.get_compose_open() && accepts_dropped_files(&app) {
                                app.invoke_open_compose();
                            }
                            if drop_pictures.replace(false) {
                                app.invoke_drop_compose_pictures(paths.into());
                            } else {
                                app.invoke_drop_compose_attachments(paths.into());
                            }
                        }
                    },
                );
                return EventResult::PreventDefault;
            }
            winit::event::WindowEvent::Focused(focused) => {
                let chrome = app.global::<WindowChrome>();
                chrome.set_active(*focused);
                chrome.invoke_focus_changed(*focused);
                #[cfg(linux_desktop)]
                if *focused && chrome.get_integrated() {
                    linux::refresh(&app);
                }
                #[cfg(target_os = "macos")]
                macos::refresh(&app);
                report_minimized(&app);
            }
            winit::event::WindowEvent::Resized(size) => {
                // AppKit lays the title bar out again on resize and full-screen
                // transitions, which moves the traffic lights back.
                #[cfg(target_os = "macos")]
                macos::refresh(&app);
                // Windows reports minimizing as a resize to zero.
                if size.width == 0
                    || size.height == 0
                    || crate::window_controller::reported_minimized()
                {
                    report_minimized(&app);
                }
            }
            winit::event::WindowEvent::Occluded(_) => report_minimized(&app),
            // X11 may restore a window without another event; its first frame
            // is the earliest reliable signal.
            winit::event::WindowEvent::RedrawRequested
                if crate::window_controller::reported_minimized() =>
            {
                report_minimized(&app);
            }
            _ => {}
        }
        EventResult::Propagate
    });
}

static REVERSE_SCROLL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Turn the "Reverse scroll direction" setting on or off for the window.
pub(crate) fn set_reverse_scroll(enabled: bool) {
    REVERSE_SCROLL.store(enabled, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(desktop)]
fn reverse_scroll() -> bool {
    REVERSE_SCROLL.load(std::sync::atomic::Ordering::Relaxed)
}

/// Forward the platform's minimized state to the window lifecycle. Wayland
/// cannot report it, so nothing is released there.
#[cfg(desktop)]
fn report_minimized(app: &AppWindow) {
    if let Some(minimized) = app
        .window()
        .with_winit_window(|window| window.is_minimized())
        .flatten()
    {
        crate::window_controller::minimized_changed(app, minimized);
    }
}

/// Apply a saved preference. Every desktop platform switches immediately.
pub(crate) fn apply_preference(app: &AppWindow, frame: WindowFrame) {
    let chrome = app.global::<WindowChrome>();
    chrome.set_preference(frame.key().into());
    let integrated = !PLATFORM.is_empty() && frame == WindowFrame::Integrated;
    chrome.set_integrated(integrated);
    #[cfg(linux_desktop)]
    if integrated {
        linux::refresh(app);
    }
    #[cfg(target_os = "windows")]
    windows::set_enabled(integrated);
    #[cfg(target_os = "macos")]
    macos::set_integrated(app, integrated);
}

#[cfg(desktop)]
#[cfg_attr(not(linux_desktop), allow(unused_variables))]
fn title_bar_action(app: &AppWindow, gesture: &str) -> Option<TitleBarAction> {
    #[cfg(linux_desktop)]
    return linux::title_bar_action(app, gesture);
    #[cfg(target_os = "windows")]
    return windows::title_bar_action(gesture);
    #[cfg(target_os = "macos")]
    return macos::title_bar_action(gesture);
    #[allow(unreachable_code)]
    None
}

#[cfg(desktop)]
fn perform(app: &AppWindow, action: TitleBarAction, x: f32, y: f32) {
    let window = app.window();
    match action {
        TitleBarAction::ToggleMaximize => toggle_maximized(window),
        TitleBarAction::Minimize => window.set_minimized(true),
        TitleBarAction::Close => close(window),
        TitleBarAction::Menu => show_window_menu(window, x, y),
        TitleBarAction::Lower => {
            #[cfg(linux_desktop)]
            linux::lower(window);
        }
    }
}

/// Open the window manager's window menu at a window-relative position.
#[cfg(desktop)]
fn show_window_menu(window: &slint::Window, x: f32, y: f32) {
    // Winit implements the window menu on Windows and Wayland.
    #[cfg(linux_desktop)]
    if linux::show_x11_window_menu(window) {
        return;
    }
    let scale = window.scale_factor();
    window.with_winit_window(|window| {
        window.show_window_menu(winit::dpi::PhysicalPosition::new(
            f64::from(x * scale),
            f64::from(y * scale),
        ));
    });
}

fn toggle_maximized(window: &slint::Window) {
    window.set_maximized(!window.is_maximized());
}

/// The activation token this process was launched with, to forward to an
/// already running instance.
#[cfg(desktop)]
pub(crate) fn launch_activation_token() -> Option<String> {
    #[cfg(linux_desktop)]
    return activation::launch_token();
    #[cfg(not(linux_desktop))]
    None
}

/// Ask the platform to focus the main window, using a launcher's activation
/// token where the desktop requires one. A window shown from the tray is
/// created again first, so this waits for the native window.
#[cfg(desktop)]
pub(crate) fn focus(app: &AppWindow, activation_token: Option<String>) {
    let app = app.as_weak();
    let _ = slint::spawn_local(async move {
        let Some(app) = app.upgrade() else {
            return;
        };
        let Ok(window) = app.window().winit_window().await else {
            return;
        };
        #[cfg(linux_desktop)]
        if let Some(token) = activation_token.as_deref()
            && activation::activate(&window, token)
        {
            return;
        }
        #[cfg(not(linux_desktop))]
        let _ = activation_token;
        window.focus_window();
    });
}

/// Prepare platform hooks before the main window is shown again. Hiding it
/// destroys the native window, and Slint creates the new one without the
/// attributes hook passed to the backend selector.
pub(crate) fn before_show() {
    #[cfg(target_os = "windows")]
    windows::rearm();
}

/// Follow the same path as the platform close button so tray and
/// back-navigation policies apply unchanged.
fn close(window: &slint::Window) {
    window.dispatch_event(slint::platform::WindowEvent::CloseRequested);
}

/// Whether files dropped on the window are taken: while the composer is open,
/// or on the mail view with nothing else (settings, a dialog) in front, where
/// they start a new message.
fn accepts_dropped_files(app: &AppWindow) -> bool {
    app.get_compose_open() || (app.get_active_view() == "mail" && !app.get_settings_open())
}
