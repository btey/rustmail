//! With the Qubes OS master switch and "Clear what I copy from the app" on, a
//! text the app put on the clipboard is removed again after a short time, and
//! only while the clipboard still holds exactly that text (ROADMAP Q7).

/// Call right after the app copied `text` for the user.
pub fn after_copy(text: &str) {
    if !rustmail_core::qubes::clear_clipboard() || text.is_empty() {
        return;
    }
    #[cfg(desktop)]
    {
        let text = text.to_owned();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(
                rustmail_core::qubes::clipboard_seconds(),
            ));
            let Ok(mut clipboard) = arboard::Clipboard::new() else {
                return;
            };
            let current = clipboard.get_text().ok();
            if rustmail_core::qubes::clipboard_still_ours(current.as_deref(), &text) {
                let _ = clipboard.clear();
            }
        });
    }
    #[cfg(not(desktop))]
    let _ = text;
}
