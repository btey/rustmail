//! Marking a file that came from a message as downloaded from outside, so the
//! operating system warns before it is opened (Windows "Mark of the Web", the
//! macOS quarantine flag). Without it a program or script saved from a
//! message opens with no warning at all.
//!
//! Linux has no such flag the desktop acts on, so nothing is written there.

use std::path::Path;

/// The `com.apple.quarantine` value: flags `0083` (a download by an app), the
/// time in hexadecimal seconds, and the app's name.
#[cfg(any(target_os = "macos", test))]
fn quarantine_value(seconds: u64) -> String {
    format!("0083;{seconds:x};Rustmail;")
}

/// The `Zone.Identifier` stream's text: zone 3 is the Internet.
#[cfg(any(windows, test))]
const ZONE_IDENTIFIER: &str = "[ZoneTransfer]\r\nZoneId=3\r\n";

/// Mark `path` as downloaded. A failure to mark is returned, but the callers
/// only log it: the file is still saved.
pub fn mark_downloaded(path: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        let seconds = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or_default();
        rustix::fs::setxattr(
            path,
            "com.apple.quarantine",
            quarantine_value(seconds).as_bytes(),
            rustix::fs::XattrFlags::empty(),
        )
        .map_err(std::io::Error::from)
    }
    #[cfg(windows)]
    {
        let mut stream = path.as_os_str().to_owned();
        stream.push(":Zone.Identifier");
        std::fs::write(stream, ZONE_IDENTIFIER)
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = path;
        Ok(())
    }
}

/// [`mark_downloaded`], logging a failure instead of returning it.
pub fn mark_downloaded_logged(path: &Path) {
    if let Err(error) = mark_downloaded(path) {
        tracing::warn!(%error, path = %path.display(), "could not mark a saved file as downloaded");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_marks_have_the_formats_the_systems_read() {
        assert_eq!(quarantine_value(0x5e0b6c31), "0083;5e0b6c31;Rustmail;");
        assert!(ZONE_IDENTIFIER.starts_with("[ZoneTransfer]\r\nZoneId=3"));
    }

    #[test]
    fn a_saved_file_carries_the_mark_where_the_system_has_one() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("invoice.pdf");
        std::fs::write(&file, b"data").unwrap();
        mark_downloaded(&file).unwrap();
        #[cfg(target_os = "macos")]
        {
            let mut buffer = [0u8; 128];
            let length = rustix::fs::getxattr(&file, "com.apple.quarantine", &mut buffer).unwrap();
            let value = std::str::from_utf8(&buffer[..length]).unwrap();
            assert!(
                value.starts_with("0083;") && value.contains(";Rustmail;"),
                "{value}"
            );
        }
        #[cfg(windows)]
        {
            let stream = format!("{}:Zone.Identifier", file.display());
            assert_eq!(std::fs::read_to_string(stream).unwrap(), ZONE_IDENTIFIER);
        }
        // The file itself is untouched.
        assert_eq!(std::fs::read(&file).unwrap(), b"data");
        // A file that is not there cannot be marked, and says so.
        #[cfg(any(target_os = "macos", windows))]
        assert!(mark_downloaded(&dir.path().join("missing")).is_err());
    }
}
