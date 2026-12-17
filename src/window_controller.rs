//! Native window and system-tray lifecycle wiring.
//!
//! Window close behavior, tray actions, background resource release, and
//! persistence of the close-to-tray, sign-in and window-frame preferences form
//! one lifecycle boundary. Keeping that boundary here makes the application
//! composition root independent of platform window policy.

use super::*;
use crate::tray_ui::RustmailTray;

#[cfg(target_os = "macos")]
mod macos;

/// How long the window must stay minimized before its rendering buffers are
/// released. Shorter interruptions keep the rendered message ready.
#[cfg(desktop)]
const MINIMIZED_RELEASE_DELAY: Duration = Duration::from_secs(10);
/// Let Slint destroy the native surface and process pending property changes
/// that may still own image references before returning memory.
const TRIM_DELAY: Duration = Duration::from_millis(250);
/// Coalesces the burst of startup updates applied while the window is hidden.
const HIDDEN_TRIM_DELAY: Duration = Duration::from_secs(1);

thread_local! {
    static LIFECYCLE: Lifecycle = Lifecycle::default();
}

#[derive(Default)]
struct Lifecycle {
    minimized_release: Timer,
    hidden_trim: Timer,
    /// The last minimized state reported by the platform.
    minimized: Cell<bool>,
    /// Rendering was suspended because the window stayed minimized.
    released_while_minimized: Cell<bool>,
    /// Deferred until the window is first shown after a background start.
    first_show: RefCell<Vec<Box<dyn FnOnce()>>>,
    /// Maximized and full-screen state when the window was hidden.
    hidden_state: Cell<(bool, bool)>,
}

thread_local! {
    /// The tray icon, so the unread count can reach its tooltip without a timer.
    static TRAY: RefCell<Option<slint::Weak<RustmailTray>>> = const { RefCell::new(None) };
}

const TRAY_ICON_PNG: &[u8] = include_bytes!("../resources/app-icon/rustmail-tray.png");

/// The tray icon with a red dot (white ring) in its top-right corner, as RGBA
/// pixels, to show there is unread mail. The dot is about a third of the
/// icon's width so it still reads at 16 px. `None` when the PNG cannot be
/// decoded or is too small to carry a dot.
pub(crate) fn badged_icon_pixels(png: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let image = image::load_from_memory_with_format(png, image::ImageFormat::Png)
        .ok()?
        .into_rgba8();
    let (width, height) = image.dimensions();
    if width < 16 || height < 16 {
        return None;
    }
    let mut pixels = image.into_raw();
    let radius = f64::from(width.min(height)) * 0.2;
    let (cx, cy) = (f64::from(width) - radius - 1.0, radius + 1.0);
    for y in 0..height {
        for x in 0..width {
            let distance = ((f64::from(x) + 0.5 - cx).powi(2) + (f64::from(y) + 0.5 - cy).powi(2)).sqrt();
            let colour = if distance <= radius * 0.78 {
                [0xE5, 0x39, 0x35, 0xFF]
            } else if distance <= radius {
                [0xFF, 0xFF, 0xFF, 0xFF]
            } else {
                continue;
            };
            let at = ((y * width + x) * 4) as usize;
            pixels[at..at + 4].copy_from_slice(&colour);
        }
    }
    Some((width, height, pixels))
}

/// 3x5 pixel shapes of the digits and of `+`, one row per entry (bit 2 is the
/// left column).
const GLYPHS: [[u8; 5]; 11] = [
    [0b111, 0b101, 0b101, 0b101, 0b111],
    [0b010, 0b110, 0b010, 0b010, 0b111],
    [0b111, 0b001, 0b111, 0b100, 0b111],
    [0b111, 0b001, 0b111, 0b001, 0b111],
    [0b101, 0b101, 0b111, 0b001, 0b001],
    [0b111, 0b100, 0b111, 0b001, 0b111],
    [0b111, 0b100, 0b111, 0b101, 0b111],
    [0b111, 0b001, 0b001, 0b001, 0b001],
    [0b111, 0b101, 0b111, 0b101, 0b111],
    [0b111, 0b101, 0b111, 0b001, 0b111],
    [0b000, 0b010, 0b111, 0b010, 0b000],
];

/// The tray icon with the unread count in a red badge (a white ring around it)
/// in the top-right corner, as RGBA pixels: `1` to `99`, `99+` above that. The
/// digits are 3x5 pixel shapes scaled to the icon (a quarter of the icon's
/// width per four pixels of its height), so they stay crisp; at the 22 to 24
/// pixels most trays show they are small but readable. `None` when the PNG
/// cannot be decoded or is too small, or when `count` is 0 (no badge).
pub(crate) fn counted_icon_pixels(png: &[u8], count: usize) -> Option<(u32, u32, Vec<u8>)> {
    if count == 0 {
        return None;
    }
    let image = image::load_from_memory_with_format(png, image::ImageFormat::Png)
        .ok()?
        .into_rgba8();
    let (width, height) = image.dimensions();
    if width < 32 || height < 32 {
        return None;
    }
    let mut pixels = image.into_raw();
    let text: Vec<usize> = if count > 99 {
        vec![9, 9, 10]
    } else {
        count
            .to_string()
            .bytes()
            .map(|digit| usize::from(digit - b'0'))
            .collect()
    };
    let scale = f64::from(width.min(height) / 16).max(1.0);
    let text_width = (text.len() as f64) * 3.0 * scale + (text.len() as f64 - 1.0) * scale;
    let text_height = 5.0 * scale;
    let padding = scale;
    let radius = text_height / 2.0 + padding;
    // A capsule: its two end centres are `span` apart (a circle for one digit).
    let span = (text_width + 2.0 * padding - 2.0 * radius).max(0.0);
    let right = f64::from(width) - 1.0;
    let (cx_right, cy) = (right - radius, radius + 1.0);
    let cx_left = cx_right - span;
    let ring = (scale / 2.0).max(1.0);
    for y in 0..height {
        for x in 0..width {
            let (px, py) = (f64::from(x) + 0.5, f64::from(y) + 0.5);
            let nearest = px.clamp(cx_left, cx_right);
            let distance = ((px - nearest).powi(2) + (py - cy).powi(2)).sqrt();
            let colour = if distance <= radius {
                [0xE5, 0x39, 0x35, 0xFF]
            } else if distance <= radius + ring {
                [0xFF, 0xFF, 0xFF, 0xFF]
            } else {
                continue;
            };
            let at = ((y * width + x) * 4) as usize;
            pixels[at..at + 4].copy_from_slice(&colour);
        }
    }
    // The text, centred in the capsule.
    let left = (cx_left + cx_right) / 2.0 - text_width / 2.0;
    let top = cy - text_height / 2.0;
    for (index, glyph) in text.iter().enumerate() {
        for (row, bits) in GLYPHS[*glyph].iter().enumerate() {
            for column in 0..3 {
                if bits & (0b100 >> column) == 0 {
                    continue;
                }
                let x0 = left + (index as f64 * 4.0 + f64::from(column)) * scale;
                let y0 = top + (row as f64) * scale;
                for dy in 0..(scale as u32) {
                    for dx in 0..(scale as u32) {
                        let (x, y) = ((x0 + f64::from(dx)).round() as u32, (y0 + f64::from(dy)).round() as u32);
                        if x < width && y < height {
                            let at = ((y * width + x) * 4) as usize;
                            pixels[at..at + 4].copy_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF]);
                        }
                    }
                }
            }
        }
    }
    Some((width, height, pixels))
}

fn counted_tray_icon(count: usize) -> Option<slint::Image> {
    let (width, height, pixels) = counted_icon_pixels(TRAY_ICON_PNG, count)?;
    let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&pixels, width, height);
    Some(slint::Image::from_rgba8(buffer))
}

fn badged_tray_icon() -> Option<slint::Image> {
    let (width, height, pixels) = badged_icon_pixels(TRAY_ICON_PNG)?;
    let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&pixels, width, height);
    Some(slint::Image::from_rgba8(buffer))
}

/// Show the unread count of the inboxes in the tray icon's tooltip. A no-op
/// when there is no tray (the Flatpak build, or before it exists).
pub(super) fn set_tray_unread(count: usize) {
    // The Dock icon's badge shows the same number on macOS.
    #[cfg(target_os = "macos")]
    macos::set_dock_badge(count);
    TRAY.with(|tray| {
        if let Some(tray) = tray.borrow().as_ref().and_then(|tray| tray.upgrade()) {
            let text = if count > 0 { count.to_string() } else { String::new() };
            // The badge shows the number; without one (the icon could not be
            // drawn) the dot made at start stays.
            if let Some(icon) = counted_tray_icon(count) {
                tray.set_badged_icon(icon);
            }
            tray.set_unread_text(text.into());
        }
    });
}

pub(super) fn create_and_register_window_lifecycle(
    app: &AppWindow,
) -> Result<Option<RustmailTray>, slint::PlatformError> {
    #[cfg(not(feature = "flatpak"))]
    let tray = Some(RustmailTray::new()?);
    #[cfg(feature = "flatpak")]
    let tray: Option<RustmailTray> = None;

    #[cfg(feature = "flatpak")]
    app.set_close_to_tray(false);

    if let Some(tray) = tray.as_ref() {
        TRAY.with(|slot| *slot.borrow_mut() = Some(tray.as_weak()));
        if let Some(icon) = badged_tray_icon() {
            tray.set_badged_icon(icon);
            tray.set_has_badged_icon(true);
        }
        tray.set_enabled(app.get_close_to_tray());

        let app_for_tray = app.as_weak();
        tray.on_show_window(move || {
            if let Some(app) = app_for_tray.upgrade() {
                activate(&app, None);
            }
        });
        let app_for_tray_quit = app.as_weak();
        tray.on_quit_app(move || {
            if let Some(app) = app_for_tray_quit.upgrade() {
                let _ = app.hide();
            }
            let _ = slint::quit_event_loop();
        });
    }

    // Opening the running app from the Dock or Finder shows its window.
    #[cfg(target_os = "macos")]
    {
        let app = app.as_weak();
        slint::Timer::single_shot(Duration::ZERO, move || {
            let app_for_url = app.clone();
            macos::on_reopen(move || {
                if let Some(app) = app.upgrade() {
                    activate(&app, None);
                }
            });
            // A `mailto:` link from another program (Rustmail chosen as the
            // mail app) arrives as an Apple Event, not on the command line.
            macos::on_open_url(move |link| {
                if let Some(app) = app_for_url.upgrade()
                    && crate::mailto::is_mailto(&link)
                {
                    activate(&app, None);
                    crate::mailto::open(&app, &link);
                }
            });
        });
    }

    let app_for_close = app.as_weak();
    app.window().on_close_requested(move || {
        let Some(app) = app_for_close.upgrade() else {
            return slint::CloseRequestResponse::HideWindow;
        };
        if app.invoke_system_back_requested() {
            return slint::CloseRequestResponse::KeepWindowShown;
        }
        if app.get_close_to_tray() {
            prepare_for_tray(&app);
            slint::CloseRequestResponse::HideWindow
        } else {
            crate::clipboard_clear::on_exit();
            let _ = slint::quit_event_loop();
            slint::CloseRequestResponse::HideWindow
        }
    });

    Ok(tray)
}

pub(super) fn prepare_for_tray(app: &AppWindow) {
    let window = app.window();
    let state = (window.is_maximized(), window.is_fullscreen());
    LIFECYCLE.with(|lifecycle| {
        lifecycle.minimized_release.stop();
        lifecycle.released_while_minimized.set(false);
        lifecycle.hidden_state.set(state);
    });
    app.invoke_suspend_rendering(true);
    slint::Timer::single_shot(TRIM_DELAY, release_free_memory);
}

pub(super) fn show_from_tray(app: &AppWindow) {
    crate::window_chrome::before_show();
    if let Err(error) = app.show() {
        eprintln!("could not restore window: {error}");
        return;
    }
    let (maximized, fullscreen) = LIFECYCLE.with(|lifecycle| {
        lifecycle.minimized.set(false);
        lifecycle.hidden_state.take()
    });
    restore_window_state(app, maximized, fullscreen);
    app.invoke_suspend_rendering(false);
    app.window().request_redraw();
    for hook in LIFECYCLE.with(|lifecycle| lifecycle.first_show.take()) {
        hook();
    }
}

/// The recreated native window starts out normal, while Slint still records
/// the old state and so ignores a request to set it again. Apply it to the
/// native window directly; Slint follows the resulting resize.
fn restore_window_state(app: &AppWindow, maximized: bool, fullscreen: bool) {
    #[cfg(desktop)]
    if maximized || fullscreen {
        use slint::winit_030::{WinitWindowAccessor, winit::window::Fullscreen};
        let app = app.as_weak();
        // The native window is created again after `show` returns.
        let _ = slint::spawn_local(async move {
            let Some(app) = app.upgrade() else {
                return;
            };
            let Ok(window) = app.window().winit_window().await else {
                return;
            };
            if fullscreen {
                window.set_fullscreen(Some(Fullscreen::Borderless(None)));
            } else {
                window.set_maximized(true);
            }
        });
    }
}

/// Bring the window to the user from the tray or another launch: show it if
/// it is hidden, restore it if it is minimized, and ask for focus with the
/// launcher's activation token when one was forwarded.
pub(super) fn activate(app: &AppWindow, activation_token: Option<String>) {
    let window = app.window();
    if !window.is_visible() {
        show_from_tray(app);
    } else if window.is_minimized() {
        window.set_minimized(false);
    }
    #[cfg(desktop)]
    crate::window_chrome::focus(app, activation_token);
}

/// Return memory freed by startup work that ran while the window is hidden,
/// as after a start in the tray. Hiding the window trims on its own.
pub(super) fn trim_while_hidden(app: &AppWindow) {
    if app.window().is_visible() {
        return;
    }
    LIFECYCLE.with(|lifecycle| {
        lifecycle.hidden_trim.start(
            slint::TimerMode::SingleShot,
            HIDDEN_TRIM_DELAY,
            release_free_memory,
        );
    });
}

/// Run `hook` once the window is visible: now, or when a background start
/// first shows it.
pub(super) fn when_first_shown(app: &AppWindow, hook: impl FnOnce() + 'static) {
    if app.window().is_visible() {
        hook();
    } else {
        LIFECYCLE.with(|lifecycle| lifecycle.first_show.borrow_mut().push(Box::new(hook)));
    }
}

/// Follow platform minimize reports. A window that stays minimized releases
/// the same rendering buffers as one closed to the tray, and renders them
/// again as soon as it is restored. Platforms that cannot report minimization
/// (Wayland) keep everything rendered.
#[cfg(desktop)]
pub(crate) fn minimized_changed(app: &AppWindow, minimized: bool) {
    let changed = LIFECYCLE.with(|lifecycle| lifecycle.minimized.replace(minimized) != minimized);
    if !changed {
        return;
    }
    if minimized {
        let app = app.as_weak();
        LIFECYCLE.with(|lifecycle| {
            lifecycle.minimized_release.start(
                slint::TimerMode::SingleShot,
                MINIMIZED_RELEASE_DELAY,
                move || {
                    let Some(app) = app.upgrade() else {
                        return;
                    };
                    // Hiding to the tray already released everything.
                    if !LIFECYCLE.with(|lifecycle| lifecycle.minimized.get())
                        || !app.window().is_visible()
                        || app.get_render_suspended()
                    {
                        return;
                    }
                    LIFECYCLE.with(|lifecycle| lifecycle.released_while_minimized.set(true));
                    app.invoke_suspend_rendering(true);
                    slint::Timer::single_shot(TRIM_DELAY, release_free_memory);
                },
            );
        });
        return;
    }
    let resume = LIFECYCLE.with(|lifecycle| {
        lifecycle.minimized_release.stop();
        lifecycle.released_while_minimized.replace(false)
    });
    if resume {
        app.invoke_suspend_rendering(false);
        app.window().request_redraw();
    }
}

/// Whether the window was last reported minimized. Lets the platform event
/// filter skip minimize queries on ordinary frames and resizes.
#[cfg(desktop)]
pub(crate) fn reported_minimized() -> bool {
    LIFECYCLE.with(|lifecycle| lifecycle.minimized.get())
}

/// Whether a background start can rely on a tray icon to bring the window
/// back. Linux needs a StatusNotifier host, which some desktops (GNOME without
/// an extension) do not provide; Windows and macOS always have one.
#[cfg(desktop)]
pub(super) fn tray_host_available(runtime: &tokio::runtime::Runtime) -> bool {
    if cfg!(feature = "flatpak") {
        return false;
    }
    #[cfg(linux_desktop)]
    return runtime.block_on(status_notifier_host_registered());
    #[cfg(not(linux_desktop))]
    {
        let _ = runtime;
        true
    }
}

#[cfg(linux_desktop)]
async fn status_notifier_host_registered() -> bool {
    use ashpd::zbus;
    let query = async {
        let connection = zbus::Connection::session().await.ok()?;
        let watcher = zbus::Proxy::new(
            &connection,
            "org.kde.StatusNotifierWatcher",
            "/StatusNotifierWatcher",
            "org.kde.StatusNotifierWatcher",
        )
        .await
        .ok()?;
        watcher
            .get_property::<bool>("IsStatusNotifierHostRegistered")
            .await
            .ok()
    };
    matches!(
        tokio::time::timeout(Duration::from_secs(1), query).await,
        Ok(Some(true))
    )
}

/// Return already-free allocator pages to the operating system at an explicit
/// idle boundary. Working caches are never purged periodically.
fn release_free_memory() {
    #[cfg(glibc)]
    // SAFETY: malloc_trim only releases free heap pages; no pointers change.
    unsafe {
        libc::malloc_trim(0);
    }
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
        }
        // SAFETY: a null zone asks every malloc zone to release free pages.
        unsafe {
            malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
        }
    }
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::System::{
            Memory::{GetProcessHeap, HeapCompact, SetProcessWorkingSetSizeEx},
            Threading::GetCurrentProcess,
        };
        // SAFETY: both calls act on this process's own heap and working set.
        // Trimming moves idle pages to the standby list, which is what Task
        // Manager reports; pages touched later by sync fault back cheaply.
        unsafe {
            HeapCompact(GetProcessHeap(), 0);
            SetProcessWorkingSetSizeEx(GetCurrentProcess(), usize::MAX, usize::MAX, 0);
        }
    }
}

pub(super) fn register_window_preference_callbacks(
    app: &AppWindow,
    tray: Option<&RustmailTray>,
    state: &Rc<RefCell<InboxState>>,
    runtime: &Rc<tokio::runtime::Runtime>,
    ui_task_tx: &UiSender<UiTaskUpdate>,
) {
    #[cfg(desktop)]
    let launch_at_login = LaunchAtLogin::register(app, runtime);
    let app_weak = app.as_weak();
    app.on_toggle_settings(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let open = !app.get_settings_open();
        app.set_settings_open(open);
        // The entry can also change in the system's own startup settings.
        #[cfg(desktop)]
        if open {
            launch_at_login.refresh(&app, false);
        }
    });

    let app_weak = app.as_weak();
    let state_for_frame = Rc::clone(state);
    let runtime_for_frame = Rc::clone(runtime);
    app.global::<WindowChrome>().on_choose(move |integrated| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let frame = if integrated {
            window_chrome::WindowFrame::Integrated
        } else {
            window_chrome::WindowFrame::System
        };
        window_chrome::apply_preference(&app, frame);
        let Some(core) = state_for_frame.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain(
                "Window frame updated for this session.",
            ));
            return;
        };
        match runtime_for_frame.block_on(core.set_window_frame(frame.key())) {
            Ok(()) => app.set_sync_status(UiMessage::plain("Window frame preference saved.")),
            Err(error) => app.set_sync_status(UiMessage::detail(
                "Could not save window frame preference: {}",
                error,
            )),
        }
    });

    let app_weak = app.as_weak();
    let tray_for_close_setting = tray.map(RustmailTray::as_weak);
    let state_for_close_setting = Rc::clone(state);
    let runtime_for_close_setting = Rc::clone(runtime);
    let ui_task_tx_for_close_setting = ui_task_tx.clone();
    app.on_set_close_to_tray(move |enabled| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if cfg!(feature = "flatpak") {
            app.set_close_to_tray(false);
            app.set_sync_status(UiMessage::plain(
                "System tray behavior is unavailable in this package.",
            ));
            return;
        }
        app.set_close_to_tray(enabled);
        if let Some(tray) = tray_for_close_setting
            .as_ref()
            .and_then(slint::Weak::upgrade)
        {
            tray.set_enabled(enabled);
        }

        let Some(core) = state_for_close_setting.borrow().core.clone() else {
            app.set_sync_status(UiMessage::plain(
                "Close-to-tray is active for this session.",
            ));
            return;
        };
        app.set_sync_status(UiMessage::plain("Saving close behavior…"));
        let updates = ui_task_tx_for_close_setting.clone();
        runtime_for_close_setting.spawn(async move {
            let update = match core.set_close_to_tray(enabled).await {
                Ok(()) => UiTaskUpdate {
                    message: if enabled {
                        UiMessage::plain(
                            "Closing the window will now keep Rustmail in the tray.",
                        )
                    } else {
                        UiMessage::plain("Closing the window will now quit Rustmail.")
                    },
                    accounts: None,
                    calendar_connections: None,
                    carddav_connections: None,
                    calendar_error: None,
                    account_removal: None,
                    clear_account_form: false,
                    finishes_oauth: false,
                    finishes_account_setup: false,
                    close_to_tray: None,
                },
                Err(error) => UiTaskUpdate {
                    message: UiMessage::detail("Could not save close behavior: {}", error),
                    accounts: None,
                    calendar_connections: None,
                    carddav_connections: None,
                    calendar_error: None,
                    account_removal: None,
                    clear_account_form: false,
                    finishes_oauth: false,
                    finishes_account_setup: false,
                    // Restore both the setting and tray visibility if the
                    // preference could not be persisted.
                    close_to_tray: Some(!enabled),
                },
            };
            let _ = updates.send(update).await;
        });
    });
}

/// The "Start automatically" switch. The operating system's startup list is
/// read and written on the blocking pool; one lock and a request counter keep
/// overlapping toggles and refreshes from applying out of order.
#[cfg(desktop)]
#[derive(Clone)]
struct LaunchAtLogin {
    supported: bool,
    runtime: tokio::runtime::Handle,
    lock: Arc<Mutex<()>>,
    requests: Arc<std::sync::atomic::AtomicU64>,
}

#[cfg(desktop)]
impl LaunchAtLogin {
    fn register(app: &AppWindow, runtime: &tokio::runtime::Runtime) -> Self {
        let this = Self {
            supported: crate::autostart::supported(),
            runtime: runtime.handle().clone(),
            lock: Arc::default(),
            requests: Arc::default(),
        };
        app.set_launch_at_login_available(this.supported);
        if !this.supported {
            return this;
        }
        this.refresh(app, true);
        let toggle = this.clone();
        let app_weak = app.as_weak();
        app.on_set_launch_at_login(move |enabled| {
            if app_weak.upgrade().is_some() {
                toggle.set(app_weak.clone(), enabled);
            }
        });
        this
    }

    /// Read the entry into the switch. At startup, also re-point an entry
    /// whose executable was moved or replaced.
    fn refresh(&self, app: &AppWindow, repair: bool) {
        if !self.supported {
            return;
        }
        let this = self.clone();
        let app = app.as_weak();
        self.runtime.spawn_blocking(move || {
            use std::sync::atomic::Ordering;
            let _guard = this.lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let requests = this.requests.load(Ordering::SeqCst);
            if repair && let Err(error) = crate::autostart::repair() {
                eprintln!("could not update the sign-in entry: {error}");
            }
            match crate::autostart::is_enabled() {
                // A toggle requested meanwhile reports its own result.
                Ok(enabled) if this.requests.load(Ordering::SeqCst) == requests => {
                    let _ = app.upgrade_in_event_loop(move |app| app.set_launch_at_login(enabled));
                }
                Ok(_) => {}
                Err(error) => eprintln!("could not read the sign-in entry: {error}"),
            }
        });
    }

    fn set(&self, app: slint::Weak<AppWindow>, enabled: bool) {
        use std::sync::atomic::Ordering;
        let request = self.requests.fetch_add(1, Ordering::SeqCst) + 1;
        let this = self.clone();
        self.runtime.spawn_blocking(move || {
            let _guard = this.lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            // Only the latest request is applied; it supersedes this one.
            if this.requests.load(Ordering::SeqCst) != request {
                return;
            }
            use crate::autostart::Applied;
            let result = crate::autostart::set_enabled(enabled).map_err(|error| error.to_string());
            let actual = crate::autostart::is_enabled()
                .unwrap_or(enabled == matches!(result, Ok(Applied::Done)));
            let _ = app.upgrade_in_event_loop(move |app| {
                app.set_launch_at_login(actual);
                app.set_sync_status(match result {
                    Ok(Applied::Done) if enabled => {
                        UiMessage::plain("Rustmail will start when you sign in.")
                    }
                    Ok(Applied::Done) => UiMessage::plain(
                        "Rustmail will no longer start when you sign in.",
                    ),
                    Ok(Applied::NeedsApproval) => UiMessage::plain(
                        "Allow Rustmail under Login Items in System Settings to finish.",
                    ),
                    Err(error) => {
                        UiMessage::detail("Could not change startup behavior: {}", error)
                    }
                });
            });
        });
    }
}

#[cfg(test)]
mod tray_icon_tests {
    use super::*;

    #[test]
    fn the_unread_number_is_drawn_in_a_badge_in_the_top_right_corner_only() {
        let plain = image::load_from_memory(TRAY_ICON_PNG).unwrap().into_rgba8().into_raw();
        let red = |pixels: &[u8], width: u32| -> Vec<(u32, u32)> {
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .enumerate()
                .filter(|(_, p)| p[..3] == [0xE5, 0x39, 0x35])
                .map(|(i, _)| (i as u32 % width, i as u32 / width))
                .collect()
        };
        let (width, height, five) = counted_icon_pixels(TRAY_ICON_PNG, 5).expect("icon decodes");
        let (_, _, twenty_five) = counted_icon_pixels(TRAY_ICON_PNG, 25).unwrap();
        let (_, _, many) = counted_icon_pixels(TRAY_ICON_PNG, 4_000).unwrap();
        let span = |points: &[(u32, u32)]| {
            let xs: Vec<u32> = points.iter().map(|(x, _)| *x).collect();
            xs.iter().max().unwrap() - xs.iter().min().unwrap()
        };
        let (one_digit, two_digits, plus) = (red(&five, width), red(&twenty_five, width), red(&many, width));
        // The badge sits in the top right, and a longer number makes it wider.
        assert!(one_digit.iter().all(|(x, y)| *x > width / 2 && *y < height / 2));
        assert!(span(&two_digits) > span(&one_digit));
        assert!(span(&plus) > span(&two_digits));
        // The digit is white inside the red; the rest of the icon is the plain one.
        assert!(five.as_chunks::<4>().0.iter().zip(plain.as_chunks::<4>().0.iter()).any(|(a, b)| a[..3] == [0xFF; 3] && a != b));
        let at = |x: u32, y: u32| ((y * width + x) * 4) as usize;
        for (x, y) in [(0, height - 1), (width / 4, height / 2)] {
            assert_eq!(&five[at(x, y)..at(x, y) + 4], &plain[at(x, y)..at(x, y) + 4]);
        }
        // Different numbers look different, and nothing is drawn for 0 or a bad PNG.
        assert_ne!(five, twenty_five);
        assert!(counted_icon_pixels(TRAY_ICON_PNG, 0).is_none());
        assert!(counted_icon_pixels(b"not a png", 3).is_none());
    }

    #[test]
    fn the_unread_dot_is_drawn_in_the_top_right_corner_only() {
        let (width, height, badged) = badged_icon_pixels(TRAY_ICON_PNG).expect("icon decodes");
        let plain = image::load_from_memory(TRAY_ICON_PNG).unwrap().into_rgba8().into_raw();
        let at = |x: u32, y: u32| ((y * width + x) * 4) as usize;
        let radius = f64::from(width.min(height)) * 0.2;
        let (cx, cy) = ((f64::from(width) - radius - 1.0) as u32, (radius + 1.0) as u32);
        assert_eq!(&badged[at(cx, cy)..at(cx, cy) + 4], &[0xE5, 0x39, 0x35, 0xFF]);
        // The opposite corner and the middle are the plain icon.
        for (x, y) in [(0, height - 1), (width / 4, height / 2)] {
            assert_eq!(&badged[at(x, y)..at(x, y) + 4], &plain[at(x, y)..at(x, y) + 4]);
        }
        assert_eq!(badged.len(), plain.len());
        assert!(badged_icon_pixels(b"not a png").is_none());
    }
}
