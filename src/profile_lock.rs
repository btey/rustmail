//! The encrypted profile and app lock (ROADMAP Phase 14). Locking restarts the
//! process, so the key, the open databases and everything in memory are gone
//! and the unlock window is shown again.
use super::*;
use rustmail_core::vault;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Idle minutes offered in Settings, in the order of the list.
const LOCK_MINUTES: [u32; 6] = [0, 1, 5, 15, 30, 60];
const FRAME_FILE: &str = "window-frame";

static LOCK_AFTER_MINUTES: AtomicU32 = AtomicU32::new(0);
static LAST_INPUT: AtomicU64 = AtomicU64::new(0);
static RESTART: AtomicBool = AtomicBool::new(false);

thread_local! {
    static IDLE_TIMER: Timer = Timer::default();
}

// Wall-clock time, so that time spent suspended counts as idle.
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs())
}

/// The user did something in the window.
pub(crate) fn touch() {
    LAST_INPUT.store(now(), Ordering::Relaxed);
}

fn idle_too_long(minutes: u32, last_input: u64, now: u64) -> bool {
    minutes > 0 && now.saturating_sub(last_input) >= u64::from(minutes) * 60
}

/// Show the saved idle time and start counting with it.
pub(crate) fn show_lock_choice(app: &AppWindow, minutes: u32) {
    LOCK_AFTER_MINUTES.store(minutes, Ordering::Relaxed);
    let choice = LOCK_MINUTES.iter().position(|&m| m == minutes).unwrap_or(0);
    app.global::<crate::VaultUi>()
        .set_lock_choice(choice as i32);
}

/// The window frame is needed before the encrypted settings can be read.
pub(crate) fn saved_window_frame(data_dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(data_dir.join(FRAME_FILE)).ok()?;
    Some(text.trim().to_owned())
}

pub(crate) fn remember_window_frame(data_dir: &Path, frame: Option<&str>) {
    let Some(frame) = frame else { return };
    if let Err(error) = std::fs::write(data_dir.join(FRAME_FILE), frame) {
        eprintln!("could not remember the window frame: {error}");
    }
}

/// Show the unlock window until the profile is open. `false` means the user
/// quit instead.
pub(crate) fn unlock(
    paths: &Paths,
    use_wgpu: bool,
) -> Result<bool, Box<dyn std::error::Error>> {
    let window = renderer_preferences::initialize_step(use_wgpu, UnlockWindow::new)?;
    let unlocked = Arc::new(AtomicBool::new(false));
    let failures = Rc::new(Cell::new(0_u32));

    let (result_tx, result_rx) = std::sync::mpsc::channel::<Result<(), String>>();
    window.set_has_recovery(vault::has_recovery_key(&paths.data_dir));
    let weak = window.as_weak();
    let paths = paths.clone();
    let recovery_paths = paths.clone();
    let flag = Arc::clone(&unlocked);
    let recovery_flag = Arc::clone(&unlocked);
    let recovery_tx = result_tx.clone();
    window.on_unlock(move |passphrase| {
        let Some(window) = weak.upgrade() else { return };
        window.set_busy(true);
        window.set_notice(0);
        let passphrase = zeroize::Zeroizing::new(passphrase.to_string());
        let paths = paths.clone();
        let flag = Arc::clone(&flag);
        let result_tx = result_tx.clone();
        let weak = weak.clone();
        // Key derivation and a first-time encryption take a while.
        std::thread::spawn(move || {
            let result = vault::unlock(&paths.data_dir, &passphrase)
                .and_then(|key| vault::activate(&paths, key))
                .map_err(|error| error.to_string());
            if result.is_ok() {
                flag.store(true, Ordering::SeqCst);
            }
            let _ = result_tx.send(result);
            let _ = weak.upgrade_in_event_loop(|window| window.invoke_finished());
        });
    });

    let weak = window.as_weak();
    window.on_finished(move || {
        let Some(window) = weak.upgrade() else { return };
        match result_rx.try_recv() {
            Ok(Ok(())) => {
                let _ = window.hide();
                let _ = slint::quit_event_loop();
            }
            Ok(Err(error)) => {
                failures.set(failures.get() + 1);
                window.set_detail(error.into());
                window.set_notice(1);
                // Each wrong attempt waits a little longer, up to 30 seconds.
                let wait = 1_u64 << (failures.get() - 1).min(5);
                let weak = weak.clone();
                Timer::single_shot(Duration::from_secs(wait.min(30)), move || {
                    if let Some(window) = weak.upgrade() {
                        window.set_busy(false);
                    }
                });
            }
            Err(_) => window.set_busy(false),
        }
    });

    let weak = window.as_weak();
    let paths = recovery_paths;
    window.on_recover(move |code, new, repeated| {
        let Some(window) = weak.upgrade() else { return };
        if let Some(notice) = new_passphrase_notice(&new, &repeated) {
            window.set_notice(notice + 1);
            return;
        }
        window.set_busy(true);
        window.set_notice(0);
        let code = zeroize::Zeroizing::new(code.to_string());
        let new = zeroize::Zeroizing::new(new.to_string());
        let paths = paths.clone();
        let flag = Arc::clone(&recovery_flag);
        let result_tx = recovery_tx.clone();
        let weak = weak.clone();
        std::thread::spawn(move || {
            let result = vault::recover(&paths.data_dir, &code, &new)
                .and_then(|key| vault::activate(&paths, key))
                .map_err(|error| error.to_string());
            if result.is_ok() {
                flag.store(true, Ordering::SeqCst);
            }
            let _ = result_tx.send(result);
            let _ = weak.upgrade_in_event_loop(|window| window.invoke_finished());
        });
    });

    let weak = window.as_weak();
    window.on_quit(move || {
        if let Some(window) = weak.upgrade() {
            let _ = window.hide();
        }
        let _ = slint::quit_event_loop();
    });
    window.run()?;
    Ok(unlocked.load(Ordering::SeqCst))
}

fn request_restart(app: &AppWindow) {
    RESTART.store(true, Ordering::SeqCst);
    crate::clipboard_clear::on_exit();
    let _ = app.hide();
    let _ = slint::quit_event_loop();
}

pub(crate) fn restart_requested() -> bool {
    RESTART.load(Ordering::SeqCst)
}

/// Start Rustmail again; on Unix this does not return.
pub(crate) fn restart() -> Result<(), Box<dyn std::error::Error>> {
    let mut command = std::process::Command::new(std::env::current_exe()?);
    command.args(std::env::args_os().skip(1).filter(|argument| {
        argument != crate::autostart::BACKGROUND_ARGUMENT
            && !argument.to_str().is_some_and(crate::mailto::is_mailto)
    }));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(command.exec().into())
    }
    #[cfg(not(unix))]
    {
        command.spawn()?;
        Ok(())
    }
}

fn new_passphrase_notice(passphrase: &str, repeated: &str) -> Option<i32> {
    if passphrase != repeated {
        Some(1)
    } else if passphrase.chars().count() < vault::MIN_PASSPHRASE_CHARS {
        Some(2)
    } else {
        None
    }
}

fn failed(ui: &crate::VaultUi<'_>, error: impl std::fmt::Display) {
    ui.set_detail(error.to_string().into());
    ui.set_notice(5);
}

/// The Settings card and the idle lock.
pub(crate) fn register(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &Rc<tokio::runtime::Runtime>,
    data_dir: std::path::PathBuf,
) {
    let ui = app.global::<crate::VaultUi>();
    ui.set_enabled(vault::is_enabled(&data_dir));
    ui.set_has_recovery(vault::has_recovery_key(&data_dir));

    let weak = app.as_weak();
    let dir = data_dir.clone();
    ui.on_create_recovery(move |current| {
        let Some(app) = weak.upgrade() else { return };
        let ui = app.global::<crate::VaultUi>();
        match vault::create_recovery_key(&dir, &current) {
            Ok(code) => {
                ui.set_notice(0);
                ui.set_recovery_code(code.as_str().into());
                ui.set_has_recovery(true);
            }
            Err(error) => failed(&ui, error),
        }
    });

    let weak = app.as_weak();
    let dir = data_dir.clone();
    ui.on_remove_recovery(move |current| {
        let Some(app) = weak.upgrade() else { return };
        let ui = app.global::<crate::VaultUi>();
        match vault::remove_recovery_key(&dir, &current) {
            Ok(()) => {
                ui.set_recovery_code(Default::default());
                ui.set_has_recovery(false);
                ui.set_notice(6);
            }
            Err(error) => failed(&ui, error),
        }
    });

    let weak = app.as_weak();
    let dir = data_dir.clone();
    ui.on_rotate_key(move |current| {
        let Some(app) = weak.upgrade() else { return };
        let ui = app.global::<crate::VaultUi>();
        if app.get_compose_open() {
            ui.set_notice(3);
        } else if let Err(error) = vault::request_rotate(&dir, &current) {
            failed(&ui, error);
        } else {
            remember_window_frame(
                &dir,
                Some(app.global::<crate::WindowChrome>().get_preference().as_str()),
            );
            request_restart(&app);
        }
    });
    touch();

    let weak = app.as_weak();
    let dir = data_dir.clone();
    ui.on_enable(move |passphrase, repeated| {
        let Some(app) = weak.upgrade() else { return };
        let ui = app.global::<crate::VaultUi>();
        if let Some(notice) = new_passphrase_notice(&passphrase, &repeated) {
            ui.set_notice(notice);
        } else if app.get_compose_open() {
            ui.set_notice(3);
        } else if let Err(error) = vault::request_enable(&dir, &passphrase) {
            failed(&ui, error);
        } else {
            remember_window_frame(
                &dir,
                Some(app.global::<crate::WindowChrome>().get_preference().as_str()),
            );
            request_restart(&app);
        }
    });

    let weak = app.as_weak();
    let dir = data_dir.clone();
    ui.on_change_passphrase(move |current, new, repeated| {
        let Some(app) = weak.upgrade() else { return };
        let ui = app.global::<crate::VaultUi>();
        if let Some(notice) = new_passphrase_notice(&new, &repeated) {
            ui.set_notice(notice);
        } else if let Err(error) = vault::change_passphrase(&dir, &current, &new) {
            failed(&ui, error);
        } else {
            ui.set_notice(4);
        }
    });

    let weak = app.as_weak();
    ui.on_disable(move |current| {
        let Some(app) = weak.upgrade() else { return };
        let ui = app.global::<crate::VaultUi>();
        if app.get_compose_open() {
            ui.set_notice(3);
        } else if let Err(error) = vault::request_disable(&data_dir, &current) {
            failed(&ui, error);
        } else {
            request_restart(&app);
        }
    });

    let weak = app.as_weak();
    ui.on_lock_now(move || {
        let Some(app) = weak.upgrade() else { return };
        if app.get_compose_open() {
            app.global::<crate::VaultUi>().set_notice(3);
        } else if app.global::<crate::VaultUi>().get_enabled() {
            request_restart(&app);
        }
    });

    let weak = app.as_weak();
    let state = Rc::clone(state);
    let runtime = Rc::clone(runtime);
    ui.on_lock_choice_changed(move |choice| {
        let Some(app) = weak.upgrade() else { return };
        let minutes = usize::try_from(choice)
            .ok()
            .and_then(|choice| LOCK_MINUTES.get(choice).copied())
            .unwrap_or(0);
        show_lock_choice(&app, minutes);
        let core = state.borrow().core.clone();
        if let Some(core) = core
            && let Err(error) = runtime.block_on(core.set_lock_after_minutes(minutes))
        {
            failed(&app.global::<crate::VaultUi>(), error);
        }
    });

    let weak = app.as_weak();
    IDLE_TIMER.with(|timer| {
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_secs(10),
            move || {
                let Some(app) = weak.upgrade() else { return };
                // A message being written would be lost by the restart.
                if app.global::<crate::VaultUi>().get_enabled()
                    && !app.get_compose_open()
                    && idle_too_long(
                        LOCK_AFTER_MINUTES.load(Ordering::Relaxed),
                        LAST_INPUT.load(Ordering::Relaxed),
                        now(),
                    )
                {
                    request_restart(&app);
                }
            },
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locks_only_after_the_chosen_idle_time() {
        assert!(!idle_too_long(0, 0, 10_000));
        assert!(!idle_too_long(5, 1_000, 1_299));
        assert!(idle_too_long(5, 1_000, 1_300));
        // The clock was set back.
        assert!(!idle_too_long(5, 1_000, 10));
    }

    #[test]
    fn a_new_passphrase_must_match_and_be_long_enough() {
        assert_eq!(new_passphrase_notice("long enough", "different"), Some(1));
        assert_eq!(new_passphrase_notice("short", "short"), Some(2));
        assert_eq!(new_passphrase_notice("long enough", "long enough"), None);
    }
}
