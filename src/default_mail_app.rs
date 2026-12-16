//! Making Rustmail the desktop's handler for `mailto:` links (Linux, through
//! `xdg-mime`). The desktop file already declares the scheme; this only asks
//! which program the desktop has chosen and, when the person presses the
//! button, sets it to this one. Any failure means "not known" or "failed" and
//! never an error on screen. macOS and Windows have no handler registration
//! built, so they report "unsupported" and the row is hidden.

use crate::{AppWindow, DefaultAppUi};
use slint::ComponentHandle;

const DESKTOP_ID: &str = "org.rustmail.mail.desktop";

/// `xdg-mime query default x-scheme-handler/mailto` prints the desktop file id.
pub(crate) fn is_ours(output: &str) -> bool {
    output.trim() == DESKTOP_ID
}

fn xdg_mime(args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("xdg-mime")
        .args(args)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// "yes", "no" or "unsupported".
pub(crate) fn current() -> &'static str {
    if !cfg!(target_os = "linux") {
        return "unsupported";
    }
    match xdg_mime(&["query", "default", "x-scheme-handler/mailto"]) {
        Some(text) if is_ours(&text) => "yes",
        Some(_) => "no",
        None => "unsupported",
    }
}

/// Sets this app as the handler, then asks again. "failed" when it did not take.
pub(crate) fn make_default() -> &'static str {
    let _ = xdg_mime(&["default", DESKTOP_ID, "x-scheme-handler/mailto"]);
    match current() {
        "yes" => "yes",
        _ => "failed",
    }
}

pub(crate) fn register(app: &AppWindow) {
    let weak = app.as_weak();
    // `xdg-mime` is a script that can take a moment; the window does not wait.
    std::thread::spawn({
        let weak = weak.clone();
        move || {
            let state = current();
            let _ = weak.upgrade_in_event_loop(move |app| {
                app.global::<DefaultAppUi>().set_state(state.into());
            });
        }
    });
    app.global::<DefaultAppUi>().on_make_default(move || {
        let weak = weak.clone();
        std::thread::spawn(move || {
            let state = make_default();
            let _ = weak.upgrade_in_event_loop(move |app| {
                app.global::<DefaultAppUi>().set_state(state.into());
            });
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_this_apps_desktop_file_counts() {
        assert!(is_ours("org.rustmail.mail.desktop\n"));
        assert!(!is_ours("thunderbird.desktop\n"));
        assert!(!is_ours(""));
        assert!(!is_ours("org.rustmail.mail.desktop.other"));
    }
}
