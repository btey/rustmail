//! With the Qubes OS master switch and "Clear what I copy from the app" on, a
//! text the app put on the clipboard is removed again after a short time (or
//! when the app closes), and only while the clipboard still holds exactly that
//! text (ROADMAP Q7).

use std::sync::Mutex;

/// What the app put on the clipboard and has not yet removed.
static PENDING: Mutex<Option<String>> = Mutex::new(None);

/// Removes `text` from the clipboard when it is still what the clipboard holds.
#[cfg(desktop)]
fn clear_if_ours(text: &str) {
    let Ok(mut clipboard) = arboard::Clipboard::new() else {
        return;
    };
    let current = clipboard.get_text().ok();
    if rustmail_core::qubes::clipboard_still_ours(current.as_deref(), text) {
        let _ = clipboard.clear();
    }
}

/// Call right after the app copied `text` for the user.
pub fn after_copy(text: &str) {
    if !rustmail_core::qubes::clear_clipboard() || text.is_empty() {
        return;
    }
    *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = Some(text.to_owned());
    #[cfg(desktop)]
    {
        let text = text.to_owned();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(
                rustmail_core::qubes::clipboard_seconds(),
            ));
            let mine = {
                let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
                if pending.as_deref() == Some(text.as_str()) {
                    pending.take()
                } else {
                    None
                }
            };
            if let Some(text) = mine {
                clear_if_ours(&text);
            }
        });
    }
}

/// Call when the app quits: a text still waiting to be removed goes now.
pub fn on_exit() {
    let pending = PENDING.lock().unwrap_or_else(|e| e.into_inner()).take();
    #[cfg(desktop)]
    if let Some(text) = pending {
        clear_if_ours(&text);
    }
    #[cfg(not(desktop))]
    let _ = pending;
}
