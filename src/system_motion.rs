//! Whether the operating system asks for less animation. The app's own "Reduce
//! motion" switch still works; this only adds the system's wish to it. Read
//! once per run with the system's own command line tool; any failure means
//! "no".

use std::sync::OnceLock;

/// `gsettings get org.gnome.desktop.interface enable-animations` says `false`
/// when animations are off.
pub(crate) fn parse_gsettings(output: &str) -> bool {
    output.trim() == "false"
}

/// `defaults read com.apple.universalaccess reduceMotion` says `1`.
pub(crate) fn parse_defaults(output: &str) -> bool {
    output.trim() == "1"
}

fn ask(program: &str, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// True when the system asks for reduced motion.
pub(crate) fn reduces_motion() -> bool {
    static ASKED: OnceLock<bool> = OnceLock::new();
    *ASKED.get_or_init(|| {
        if cfg!(target_os = "macos") {
            ask("defaults", &["read", "com.apple.universalaccess", "reduceMotion"])
                .is_some_and(|text| parse_defaults(&text))
        } else if cfg!(target_os = "linux") {
            ask(
                "gsettings",
                &["get", "org.gnome.desktop.interface", "enable-animations"],
            )
            .is_some_and(|text| parse_gsettings(&text))
        } else {
            false
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_two_system_answers_are_read() {
        assert!(parse_gsettings("false\n"));
        assert!(!parse_gsettings("true\n"));
        assert!(!parse_gsettings(""));
        assert!(parse_defaults("1\n"));
        assert!(!parse_defaults("0\n"));
        assert!(!parse_defaults("The domain does not exist"));
    }
}
