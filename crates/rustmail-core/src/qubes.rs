//! Qubes OS integration switches (Settings > "Qubes OS features").
//!
//! Everything here is optional and off by default: with the master switch off
//! the app behaves exactly as it does elsewhere. The settings are applied to a
//! few process-wide values (like the offline switch) so the network and link
//! code can read them without a database round trip.
//!
//! - **Neutral SMTP greeting:** the greeting of an outgoing mail session names
//!   the computer. In a qube that name is the qube's name, so with this option
//!   the greeting is the address literal `[127.0.0.1]` instead.
//! - **Links:** a web link of an opened message can go to another qube or a
//!   new disposable (`qvm-open-in-vm`) instead of this qube's browser.
//!
//! See ROADMAP Phase 16.

use crate::models::Settings;
use std::path::Path;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

/// Present in every Qubes qube.
pub const MARKER: &str = "/usr/share/qubes/marker-vm";

/// Qubes' own name for "a new disposable qube".
pub const DEFAULT_QUBE: &str = "@dispvm";

static NEUTRAL_HELLO: AtomicBool = AtomicBool::new(false);
static LINK_QUBE: Mutex<Option<String>> = Mutex::new(None);

/// Tests change the process-wide switches, so they take turns.
#[cfg(test)]
pub(crate) static TEST_LOCK: Mutex<()> = Mutex::new(());

/// `RUSTMAIL_QUBES=on|off` wins over looking for the marker file.
pub fn decide(override_value: Option<&str>, marker_exists: bool) -> bool {
    match override_value.map(str::trim) {
        Some("on") => true,
        Some("off") => false,
        _ => marker_exists,
    }
}

/// True when the Qubes settings should be offered on this system.
pub fn is_qubes() -> bool {
    static FOUND: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FOUND.get_or_init(|| {
        decide(
            std::env::var("RUSTMAIL_QUBES").ok().as_deref(),
            Path::new(MARKER).exists(),
        )
    })
}

/// Qube names are letters, digits, `-`, `_`, `.` and `:`; `@dispvm` and
/// `@dispvm:name` select a disposable. A name never starts with `-`, so it
/// cannot be read as an option.
pub fn valid_qube(name: &str) -> bool {
    let rest = name.strip_prefix('@').unwrap_or(name);
    !name.is_empty()
        && name.len() <= 64
        && !rest.starts_with('-')
        && rest
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
}

/// Takes the saved settings: nothing is active unless the master switch is on.
pub fn apply(settings: &Settings) {
    let on = settings.qubes_features;
    NEUTRAL_HELLO.store(on && settings.qubes_neutral_hello, Ordering::Relaxed);
    let link = (on && settings.qubes_link_mode == 1).then(|| {
        let qube = settings.qubes_link_qube.trim();
        if qube.is_empty() {
            DEFAULT_QUBE.to_owned()
        } else {
            qube.to_owned()
        }
    });
    *LINK_QUBE.lock().unwrap_or_else(|e| e.into_inner()) = link;
}

/// True when outgoing mail sessions must not name this computer.
pub fn neutral_hello() -> bool {
    NEUTRAL_HELLO.load(Ordering::Relaxed)
}

/// The qube links go to, when that is switched on.
pub fn link_target() -> Option<String> {
    LINK_QUBE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The program and arguments that send a web address to a qube. Without a
/// shell; only `http` and `https` addresses go.
pub fn link_command(qube: &str, url: &str) -> Result<(String, Vec<String>), String> {
    if !valid_qube(qube) {
        return Err("The qube name for links is not valid.".into());
    }
    let parsed = url::Url::parse(url.trim()).map_err(|_| "The link is not valid.".to_owned())?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err("Only web links are sent to another qube.".into());
    }
    Ok((
        "qvm-open-in-vm".into(),
        vec![qube.to_owned(), parsed.as_str().to_owned()],
    ))
}

/// Sends a web link to the chosen qube. `None` when links are not routed to a
/// qube (the caller then opens it as before). When they are, a failure is an
/// error: the link is never opened in this qube instead.
pub fn open_link(url: &str) -> Option<Result<(), String>> {
    let qube = link_target()?;
    // Other schemes (mailto, tel) are handled here as before.
    let wanted = url::Url::parse(url.trim())
        .map(|u| matches!(u.scheme(), "http" | "https"))
        .unwrap_or(false);
    if !wanted {
        return None;
    }
    Some(link_command(&qube, url).and_then(|(program, args)| {
        std::process::Command::new(&program)
            .args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(|mut child| {
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
            })
            .map_err(|error| format!("Could not send the link to {qube}: {error}"))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qubes_is_found_by_the_marker_unless_the_variable_says_otherwise() {
        assert!(decide(None, true));
        assert!(!decide(None, false));
        assert!(decide(Some("on"), false));
        assert!(!decide(Some("off"), true));
        assert!(decide(Some("maybe"), true));
    }

    #[test]
    fn nothing_is_active_with_the_master_switch_off() {
        let _turn = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut settings = Settings {
            qubes_neutral_hello: true,
            qubes_link_mode: 1,
            qubes_link_qube: "viewer".into(),
            ..Settings::default()
        };
        apply(&settings);
        assert!(!neutral_hello());
        assert_eq!(link_target(), None);
        assert!(open_link("https://example.org/").is_none());
        settings.qubes_features = true;
        apply(&settings);
        assert!(neutral_hello());
        assert_eq!(link_target().as_deref(), Some("viewer"));
        settings.qubes_link_qube = "  ".into();
        apply(&settings);
        assert_eq!(link_target().as_deref(), Some(DEFAULT_QUBE));
        // A mail link is not routed; only web links are.
        assert!(open_link("mailto:a@example.org").is_none());
        settings.qubes_link_mode = 0;
        settings.qubes_neutral_hello = false;
        apply(&settings);
        assert!(!neutral_hello());
        assert_eq!(link_target(), None);
    }

    #[test]
    fn a_link_command_has_no_shell_and_only_web_links() {
        let (program, args) = link_command("@dispvm", "https://example.org/a b?x=1").unwrap();
        assert_eq!(program, "qvm-open-in-vm");
        assert_eq!(args, ["@dispvm", "https://example.org/a%20b?x=1"]);
        assert!(link_command("-x", "https://example.org/").is_err());
        assert!(link_command("work", "file:///etc/passwd").is_err());
        assert!(link_command("work", "javascript:alert(1)").is_err());
        assert!(link_command("work", "mailto:a@example.org").is_err());
        assert!(link_command("work", "not a url").is_err());
        assert!(valid_qube("sys-net.1") && valid_qube("@dispvm:viewer"));
        assert!(!valid_qube("") && !valid_qube("a b") && !valid_qube("@-x"));
    }
}
