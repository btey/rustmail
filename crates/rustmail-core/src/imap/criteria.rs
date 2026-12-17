//! The IMAP `SEARCH` criteria for a search typed in the search box, so that a
//! server can look for mail Rustmail has not downloaded (RFC 3501 section
//! 6.4.4). Only what a server can answer is sent: free words (`TEXT`), the
//! sender, recipients, read and starred state, dates and sizes. A word that is
//! not plain ASCII is not sent at all, because a quoted string with other
//! characters is not valid IMAP without the `UTF8=ACCEPT` extension; such a
//! search gets no server criteria.

use crate::search::ParsedQuery;

/// A word as an IMAP quoted string, or `None` when it cannot be one.
fn quoted(word: &str) -> Option<String> {
    if word.is_empty()
        || word.len() > 200
        || !word.is_ascii()
        || word.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return None;
    }
    Some(format!(
        "\"{}\"",
        word.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

/// `1-Feb-2026`, the date form of IMAP, from a time in milliseconds (read in
/// the local time zone, like the day in the search box).
fn imap_date(millis: i64) -> Option<String> {
    use chrono::TimeZone;
    let time = chrono::Local.timestamp_millis_opt(millis).single()?;
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    use chrono::Datelike;
    Some(format!(
        "{}-{}-{}",
        time.day(),
        MONTHS[time.month0() as usize],
        time.year()
    ))
}

/// The criteria for `query`, joined with spaces (all must match), or `None`
/// when there is nothing a server can be asked or a word cannot be sent.
pub fn search_criteria(query: &ParsedQuery) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for word in query.text.split_whitespace() {
        parts.push(format!("TEXT {}", quoted(word)?));
    }
    for (key, value) in [
        ("FROM", &query.from),
        ("TO", &query.to),
        ("CC", &query.cc),
        ("BCC", &query.bcc),
    ] {
        if let Some(value) = value {
            parts.push(format!("{key} {}", quoted(value)?));
        }
    }
    if query.is_unread == Some(true) {
        parts.push("UNSEEN".into());
    }
    if query.is_read == Some(true) {
        parts.push("SEEN".into());
    }
    if query.is_starred == Some(true) {
        parts.push("FLAGGED".into());
    }
    if query.not_starred {
        parts.push("UNFLAGGED".into());
    }
    if query.is_draft == Some(true) {
        parts.push("DRAFT".into());
    }
    if let Some(after) = query.after_ms {
        parts.push(format!("SINCE {}", imap_date(after)?));
    }
    if let Some(before) = query.before_ms {
        parts.push(format!("BEFORE {}", imap_date(before)?));
    }
    if let Some(larger) = query.larger_bytes {
        // IMAP's LARGER means "more than"; ours means "at least".
        parts.push(format!("LARGER {}", (larger - 1).max(0)));
    }
    if let Some(smaller) = query.smaller_bytes {
        parts.push(format!("SMALLER {}", smaller.saturating_add(1)));
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::parse;

    #[test]
    fn words_senders_flags_dates_and_sizes_become_criteria() {
        let found = search_criteria(&parse(
            "quarterly report from:ann to:bob is:unread is:starred after:2026-01-31 before:2026-03-01 larger:1M smaller:5M",
        ))
        .unwrap();
        for wanted in [
            "TEXT \"quarterly\"",
            "TEXT \"report\"",
            "FROM \"ann\"",
            "TO \"bob\"",
            "UNSEEN",
            "FLAGGED",
            "SINCE 31-Jan-2026",
            "BEFORE 1-Mar-2026",
            "LARGER 1048575",
            "SMALLER 5242881",
        ] {
            assert!(found.contains(wanted), "{wanted} in {found}");
        }
    }

    #[test]
    fn quotes_and_backslashes_are_escaped_and_odd_words_are_not_sent() {
        assert_eq!(quoted("a\"b\\c").as_deref(), Some("\"a\\\"b\\\\c\""));
        assert!(quoted("café").is_none(), "not ASCII");
        assert!(quoted("").is_none());
        assert!(quoted("line\nbreak").is_none());
        // One word that cannot be sent: no criteria at all (never half a search).
        assert!(search_criteria(&parse("report café")).is_none());
        assert!(search_criteria(&parse("")).is_none());
        assert!(search_criteria(&parse("-draft")).is_none());
    }
}
