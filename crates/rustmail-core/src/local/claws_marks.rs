//! Claws Mail's per-folder `.claws_mark` file, read (and, for existing files,
//! updated) for Maildir folders.
//!
//! **Checked against the Claws Mail 4.4.0 source** (Debian copy,
//! `src/common/defs.h`, `src/msgcache.c`, `src/procmsg.h`, `src/folder.c`):
//!
//! - file name `.claws_mark` (`MARK_FILE`), older name `.sylpheed_mark`;
//! - `MARK_VERSION` is 2; the file is a `u32` version followed by `(message
//!   number, permanent flags)` pairs of `u32`;
//! - every value goes through `bswap_32`, which does nothing on a little-endian
//!   host and swaps on a big-endian one, so the file is little-endian on any
//!   machine; a reader that finds the version swapped retries with swapped
//!   values (old files written in native order). This module accepts both;
//! - flag bits `MSG_NEW` 1<<0, `MSG_UNREAD` 1<<1, `MSG_MARKED` 1<<2,
//!   `MSG_DELETED` 1<<3, `MSG_REPLIED` 1<<4, `MSG_FORWARDED` 1<<5 (`MSG_LOCKED`
//!   is 1<<11, not used here);
//! - the file sits in the folder's own directory and the number is the folder's
//!   message number, i.e. the numeric file name of an MH folder.
//!
//! **Not confirmed, and the reason this is only a best effort:** Claws Mail's
//! core registers only MH, IMAP and news folder classes (`folder_system_init`);
//! `mbox.c` is import/export, with no marks, and there is no Maildir class, so
//! Claws never writes `.claws_mark` into a Maildir or next to an mbox file. The
//! Maildir reading below only helps for a folder that was an MH folder whose
//! message files were renamed in place (numeric keys), or a third-party Maildir
//! plugin that uses the same file; nothing was seen from either. There is no
//! mbox support for that reason (an earlier `<mbox>.claws_mark` convention was
//! invented and has been removed). The meaning of a message the file does not
//! mention (Claws treats it as new) was not read in the source, and the unknown
//! flag bits are only kept, never interpreted.
//!
//! Rules: the file is only used when it already exists; a file that is a
//! symbolic link, not a regular file, over 16 MiB, of another version or
//! truncated is ignored (a trailing partial pair is dropped) and never makes a
//! scan fail; a message the file does not mention keeps the flags its own
//! file name gives it; only the read and starred state are taken (replied,
//! forwarded and deleted marks are not); writing (Maildir flag changes made
//! here) updates the one entry, keeps every other entry and unknown flag bit,
//! keeps the byte order and goes through a temporary file and a rename.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::Path;

pub const FILE_NAME: &str = ".claws_mark";
const VERSION: u32 = 2;
const NEW: u32 = 1 << 0;
const UNREAD: u32 = 1 << 1;
const MARKED: u32 = 1 << 2;
/// 8 bytes per message; a bigger file is not read.
const MAX_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Marks {
    little: bool,
    entries: BTreeMap<u32, u32>,
}

fn is_regular(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file())
}

impl Marks {
    /// Parse the bytes of a mark file; `None` for another version or no header.
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let head: [u8; 4] = bytes.get(..4)?.try_into().ok()?;
        let little = if u32::from_le_bytes(head) == VERSION {
            true
        } else if u32::from_be_bytes(head) == VERSION {
            false
        } else {
            return None;
        };
        let word = |chunk: &[u8]| {
            let raw: [u8; 4] = chunk.try_into().unwrap_or_default();
            if little {
                u32::from_le_bytes(raw)
            } else {
                u32::from_be_bytes(raw)
            }
        };
        let entries = bytes[4..]
            .as_chunks::<8>()
            .0
            .iter()
            .map(|pair| (word(&pair[..4]), word(&pair[4..])))
            .collect();
        Some(Self { little, entries })
    }

    /// Read a mark file that exists; `None` when it does not, is not a plain
    /// file, is too big or cannot be understood.
    pub fn read(path: &Path) -> Option<Self> {
        if !is_regular(path) || fs::metadata(path).ok()?.len() > MAX_BYTES {
            return None;
        }
        Self::parse(&fs::read(path).ok()?)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let word = |value: u32| {
            if self.little {
                value.to_le_bytes()
            } else {
                value.to_be_bytes()
            }
        };
        let mut out = Vec::with_capacity(4 + self.entries.len() * 8);
        out.extend_from_slice(&word(VERSION));
        for (number, flags) in &self.entries {
            out.extend_from_slice(&word(*number));
            out.extend_from_slice(&word(*flags));
        }
        out
    }

    /// `(seen, starred)` of a message the file mentions.
    pub fn state(&self, number: u32) -> Option<(bool, bool)> {
        self.entries
            .get(&number)
            .map(|flags| (flags & (NEW | UNREAD) == 0, flags & MARKED != 0))
    }

    /// Set the read and starred state of one message, keeping its other bits.
    pub fn set(&mut self, number: u32, seen: bool, starred: bool) {
        let flags = self.entries.entry(number).or_insert(0);
        if seen {
            *flags &= !(NEW | UNREAD);
        } else {
            *flags = (*flags & !NEW) | UNREAD;
        }
        if starred {
            *flags |= MARKED;
        } else {
            *flags &= !MARKED;
        }
    }
}

/// The message number a Maildir key stands for: digits only, at most 10.
pub fn number_of_key(key: &str) -> Option<u32> {
    if key.is_empty() || key.len() > 10 || !key.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    key.parse().ok()
}

/// Let the marks of `<maildir>/.claws_mark` decide the read and starred state of
/// the messages it mentions.
pub fn overlay_maildir(dir: &Path, entries: &mut [super::maildir::Entry]) {
    let Some(marks) = Marks::read(&dir.join(FILE_NAME)) else {
        return;
    };
    for entry in entries {
        if let Some((seen, starred)) = number_of_key(&entry.key).and_then(|n| marks.state(n)) {
            entry.flags.seen = seen;
            entry.flags.flagged = starred;
        }
    }
}

/// After a flag change made here: update the Maildir's mark file when one
/// exists and the key is numeric. Returns whether it was written; nothing is
/// created and a file that cannot be read is left alone.
pub fn record_maildir(dir: &Path, key: &str, seen: bool, starred: bool) -> io::Result<bool> {
    let Some(number) = number_of_key(key) else {
        return Ok(false);
    };
    let path = dir.join(FILE_NAME);
    let Some(mut marks) = Marks::read(&path) else {
        return Ok(false);
    };
    if marks.state(number) == Some((seen, starred)) {
        return Ok(false);
    }
    marks.set(number, seen, starred);
    let tmp = dir.join(format!("{FILE_NAME}.rustmail-{}", std::process::id()));
    {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(&marks.to_bytes())?;
        file.sync_all()?;
    }
    fs::rename(&tmp, &path)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(entries: &[(u32, u32)], little: bool) -> Vec<u8> {
        let w = |v: u32| {
            if little {
                v.to_le_bytes()
            } else {
                v.to_be_bytes()
            }
        };
        let mut out = w(VERSION).to_vec();
        for (n, f) in entries {
            out.extend_from_slice(&w(*n));
            out.extend_from_slice(&w(*f));
        }
        out
    }

    #[test]
    fn both_byte_orders_round_trip_and_keep_unknown_bits() {
        for little in [true, false] {
            let bytes = file(&[(1, MARKED | 1 << 20), (2, UNREAD)], little);
            let mut marks = Marks::parse(&bytes).unwrap();
            assert_eq!(marks.to_bytes(), bytes);
            assert_eq!(marks.state(1), Some((true, true)));
            assert_eq!(marks.state(2), Some((false, false)));
            assert_eq!(marks.state(3), None);
            marks.set(1, false, false);
            assert_eq!(marks.entries[&1], UNREAD | 1 << 20);
            marks.set(9, true, true);
            assert_eq!(marks.state(9), Some((true, true)));
            assert_eq!(Marks::parse(&marks.to_bytes()).unwrap(), marks);
        }
    }

    #[test]
    fn broken_files_are_ignored_without_failing() {
        assert!(Marks::parse(&[]).is_none());
        assert!(Marks::parse(&[2, 0]).is_none());
        // Wrong version.
        assert!(Marks::parse(&7u32.to_le_bytes()).is_none());
        // A trailing partial pair is dropped.
        let mut bytes = file(&[(1, MARKED)], true);
        bytes.extend_from_slice(&[9, 0, 0]);
        let marks = Marks::parse(&bytes).unwrap();
        assert_eq!(marks.entries.len(), 1);
        // Header only.
        assert!(Marks::parse(&file(&[], true)).unwrap().entries.is_empty());
        // Arbitrary garbage never panics.
        for seed in 0u8..=255 {
            let junk: Vec<u8> = (0..37u8)
                .map(|i| i.wrapping_mul(seed).wrapping_add(seed))
                .collect();
            let _ = Marks::parse(&junk);
        }
    }

    #[test]
    fn a_huge_file_a_directory_and_a_symlink_are_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big");
        let f = fs::File::create(&big).unwrap();
        f.set_len(MAX_BYTES + 1).unwrap();
        assert!(Marks::read(&big).is_none());
        assert!(Marks::read(dir.path()).is_none());
        assert!(Marks::read(&dir.path().join("missing")).is_none());
        #[cfg(unix)]
        {
            let real = dir.path().join("real");
            fs::write(&real, file(&[(1, MARKED)], true)).unwrap();
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            assert!(Marks::read(&real).is_some());
            assert!(Marks::read(&link).is_none());
        }
    }

    #[test]
    fn only_digit_keys_are_numbers() {
        assert_eq!(number_of_key("42"), Some(42));
        assert_eq!(number_of_key("1700000000.M1P2.host"), None);
        assert_eq!(number_of_key("99999999999"), None);
        assert_eq!(number_of_key(""), None);
        assert_eq!(number_of_key("4294967296"), None);
    }

    fn maildir_with(names: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for sub in ["cur", "new", "tmp"] {
            fs::create_dir(dir.path().join(sub)).unwrap();
        }
        for name in names {
            fs::write(dir.path().join("cur").join(name), b"Subject: x\r\n\r\nbody").unwrap();
        }
        dir
    }

    #[test]
    fn a_maildir_mark_file_decides_the_state_of_numeric_keys_only() {
        let dir = maildir_with(&["1:2,S", "2:2,", "7.abc:2,"]);
        // No mark file: nothing changes and nothing is created.
        let plain = super::super::maildir::list(dir.path()).unwrap();
        assert!(plain.iter().find(|e| e.key == "1").unwrap().flags.seen);
        assert!(!dir.path().join(FILE_NAME).exists());
        assert!(!record_maildir(dir.path(), "1", false, false).unwrap());
        assert!(!dir.path().join(FILE_NAME).exists());

        fs::write(
            dir.path().join(FILE_NAME),
            file(&[(1, UNREAD), (2, MARKED)], true),
        )
        .unwrap();
        let entries = super::super::maildir::list(dir.path()).unwrap();
        let get = |k: &str| entries.iter().find(|e| e.key == k).unwrap().flags;
        assert!(!get("1").seen && !get("1").flagged);
        assert!(get("2").seen && get("2").flagged);
        // A key that is not a number and a message the file omits are untouched.
        assert!(!get("7.abc").seen);
    }

    #[test]
    fn a_flag_change_updates_one_entry_and_a_missing_file_is_never_created() {
        let dir = maildir_with(&["1:2,", "2:2,"]);
        let path = dir.path().join(FILE_NAME);
        let original = file(&[(1, UNREAD | 1 << 9), (5, MARKED)], false);
        fs::write(&path, &original).unwrap();
        assert!(record_maildir(dir.path(), "1", true, true).unwrap());
        let marks = Marks::read(&path).unwrap();
        assert_eq!(marks.state(1), Some((true, true)));
        assert_eq!(marks.entries[&1] & (1 << 9), 1 << 9);
        assert_eq!(marks.state(5), Some((true, true)));
        assert!(!marks.little, "the byte order is kept");
        // Same state again: no write. A non-numeric key: no write.
        assert!(!record_maildir(dir.path(), "1", true, true).unwrap());
        assert!(!record_maildir(dir.path(), "x.y", true, true).unwrap());
        // An unreadable file is left exactly as it is.
        fs::write(&path, b"junk").unwrap();
        assert!(!record_maildir(dir.path(), "2", true, true).unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"junk");
    }

    #[test]
    fn the_layout_matches_the_claws_source_byte_for_byte() {
        // version 2, then (1, MSG_MARKED) and (2, MSG_UNREAD), little-endian.
        let bytes = [
            2, 0, 0, 0, //
            1, 0, 0, 0, 4, 0, 0, 0, //
            2, 0, 0, 0, 2, 0, 0, 0,
        ];
        let marks = Marks::parse(&bytes).unwrap();
        assert_eq!(marks.state(1), Some((true, true)));
        assert_eq!(marks.state(2), Some((false, false)));
        assert_eq!(marks.to_bytes(), bytes);
        assert_eq!(VERSION, 2);
    }
}
