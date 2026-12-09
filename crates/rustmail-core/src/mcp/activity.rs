//! What agents did: one line per tool call in `mcp-activity.log` in the data
//! directory (readable by the user only), newest last. The log is cut when it
//! grows past 256 KB, keeping the last half, so it stays small. A request
//! that was refused is recorded too.

use std::io::Write;
use std::path::Path;

pub const ACTIVITY_FILE: &str = "mcp-activity.log";
const MOST_BYTES: u64 = 256 * 1024;
const MOST_DETAIL: usize = 160;

fn one_line(text: &str) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if flat.chars().count() > MOST_DETAIL {
        let cut: String = flat.chars().take(MOST_DETAIL).collect();
        format!("{cut}...")
    } else {
        flat
    }
}

/// Adds a line: when, the tool, what it was asked, and how it went.
pub(super) fn record(data_dir: &Path, tool: &str, asked: &str, outcome: &str) {
    let path = data_dir.join(ACTIVITY_FILE);
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > MOST_BYTES)
        && let Ok(text) = std::fs::read_to_string(&path)
    {
        let keep = text.len() / 2;
        let from = text
            .char_indices()
            .map(|(at, _)| at)
            .find(|at| *at >= keep)
            .unwrap_or(0);
        let tail = text[from..]
            .split_once('\n')
            .map(|(_, rest)| rest)
            .unwrap_or("");
        let _ = std::fs::write(&path, tail);
    }
    let line = format!(
        "{} {} {} {}\n",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
        one_line(tool),
        one_line(asked),
        one_line(outcome),
    );
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    if let Ok(mut file) = options.open(&path) {
        let _ = file.write_all(line.as_bytes());
    }
}

/// The last `count` lines, newest last.
pub fn recent(data_dir: &Path, count: usize) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(data_dir.join(ACTIVITY_FILE)) else {
        return Vec::new();
    };
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(count)..]
        .iter()
        .map(|line| (*line).to_owned())
        .collect()
}

/// Empties the log.
pub fn clear(data_dir: &Path) {
    let _ = std::fs::remove_file(data_dir.join(ACTIVITY_FILE));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_kept_short_and_in_order_and_can_be_cleared() {
        let temp = tempfile::tempdir().unwrap();
        record(temp.path(), "read_message", "{\"message_id\":1}", "ok");
        record(temp.path(), "x\ny", &"a".repeat(500), "error");
        let lines = recent(temp.path(), 10);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].ends_with("read_message {\"message_id\":1} ok"));
        assert!(lines[1].contains("x y") && lines[1].contains("...") && lines[1].len() < 260);
        assert_eq!(recent(temp.path(), 1).len(), 1);
        clear(temp.path());
        assert!(recent(temp.path(), 10).is_empty());
    }

    #[test]
    fn a_long_log_is_cut_to_its_newer_half() {
        let temp = tempfile::tempdir().unwrap();
        let big = format!("{}\n", "x".repeat(1000)).repeat(300);
        std::fs::write(temp.path().join(ACTIVITY_FILE), big).unwrap();
        record(temp.path(), "list_accounts", "", "ok");
        let size = std::fs::metadata(temp.path().join(ACTIVITY_FILE))
            .unwrap()
            .len();
        assert!(size < MOST_BYTES, "{size}");
        assert!(recent(temp.path(), 1)[0].contains("list_accounts"));
    }
}
