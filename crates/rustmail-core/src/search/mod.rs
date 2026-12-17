//! Search query parser: extracts `from:` / `to:` / `in:` / `is:` / `has:` /
//! `exclude:` operators, everything else becomes an FTS5 prefix query.
//! `exclude:term` (and the Gmail-style `-term`) drops any thread whose messages
//! match `term` from the results.

/// Lowercase and strip diacritics for accent-insensitive matching, so that
/// unaccented input ("be don dep") matches accented text ("Bé Dọn Dẹp").
pub fn fold(s: &str) -> String {
    deunicode::deunicode(s).to_lowercase()
}

#[derive(Debug, Default, Clone)]
pub struct ParsedQuery {
    pub fts: String,
    /// Same terms joined with OR - the relaxed fallback used when the
    /// all-terms-must-match query comes up empty.
    pub fts_or: String,
    /// Excluded terms (`exclude:foo` / `-foo`) joined with OR, as an FTS5 match
    /// string. A thread is dropped when any of its messages matches this. Empty
    /// when the query has no exclusions.
    pub fts_not: String,
    /// Free-text terms with operators stripped, joined by spaces and unquoted -
    /// used as the semantic-search embedding query.
    pub text: String,
    /// Folded (lowercase, diacritic-stripped) free-text terms - used to boost
    /// results whose sender name/address matches the query.
    pub terms: Vec<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    /// `cc:carol`: a Cc address or name contains this.
    pub cc: Option<String>,
    /// `bcc:dave`: a Bcc address or name (kept on mail you sent).
    pub bcc: Option<String>,
    /// `is:draft`, `is:sent` (written by you), `is:automated` (bulk or
    /// no-reply mail) and `has:unsubscribe` (carries a List-Unsubscribe).
    pub is_draft: Option<bool>,
    pub is_sent: Option<bool>,
    pub is_automated: Option<bool>,
    pub has_unsubscribe: Option<bool>,
    /// `has:invite`: a calendar invitation (a `text/calendar` part or an
    /// `.ics` file) came with the message.
    pub has_invite: Option<bool>,
    /// Negated operators: `-from:x`, `-to:x`, `-cc:x`, `-label:x` leave out mail
    /// that matches; `-is:starred`, `-is:important` and `-has:attachment` leave
    /// out mail that is starred, important or has a file. (`-is:read` is
    /// `is:unread` and `-is:unread` is `is:read`.)
    pub not_from: Option<String>,
    pub not_to: Option<String>,
    pub not_cc: Option<String>,
    pub not_label: Option<String>,
    /// `-in:spam` or `-in:Projects`: leave out mail in that place (a standard
    /// place by its role, anything else by a folder's name).
    pub not_in_role: Option<String>,
    pub not_in_name: Option<String>,
    pub not_starred: bool,
    pub not_important: bool,
    pub no_attachment: bool,
    /// `to:me` and `cc:me`: one of the account's own addresses (or one of its
    /// sender identities) is among the To or the Cc addresses.
    pub to_me: Option<bool>,
    pub cc_me: Option<bool>,
    /// `filename:report`: an attachment's file name contains this.
    pub filename: Option<String>,
    /// `label:work`: the message carries a label of exactly this name.
    pub label: Option<String>,
    pub in_folder: Option<String>,
    /// `in:Projects`: any other word after `in:` names a folder of that name
    /// (its whole name or its last part, in any case).
    pub in_folder_name: Option<String>,
    pub is_unread: Option<bool>,
    pub is_starred: Option<bool>,
    /// `is:read`: only messages already read.
    pub is_read: Option<bool>,
    /// `is:important`: the sender marked it high importance.
    pub is_important: Option<bool>,
    pub has_attachment: Option<bool>,
    /// `after:2026-01-31`: messages dated on or after the start of that day
    /// (local time), in milliseconds.
    pub after_ms: Option<i64>,
    /// `before:2026-01-31`: messages dated before the start of that day.
    pub before_ms: Option<i64>,
    /// `larger:5M`: messages of at least this many bytes.
    pub larger_bytes: Option<i64>,
    /// `smaller:200k`: messages of at most this many bytes.
    pub smaller_bytes: Option<i64>,
    /// Scope results to a single account. `None` searches every account. Not
    /// parsed from the query string - set by the caller from the UI's active
    /// account selection.
    pub account_id: Option<i64>,
}

/// A raw query token: a bare word or a `"quoted phrase"`. A phrase can be
/// column-scoped when it directly follows `subject:` / `body:`, e.g.
/// `subject:"quarterly report"` carries `Some("subject")`.
enum Token {
    Word(String),
    Phrase(Option<String>, String),
}

/// `subject:` / `body:` (the column-scoped operators that accept a quoted
/// value) mapped to their FTS5 column name; anything else is `None`. A `!` or
/// `!!` case marker directly before the quote (`body:!"phrase"`,
/// `body:!!"Phrase"` - documented in the search help as "ignore case" /
/// "match case exactly") is tolerated here so the phrase still gets column
/// scoping; the marker itself is a no-op today since FTS5's unicode61
/// tokenizer already folds case unconditionally; case-exact matching isn't
/// implemented.
fn scoped_col(token: &str) -> Option<&'static str> {
    let token = token
        .strip_suffix("!!")
        .or_else(|| token.strip_suffix('!'))
        .unwrap_or(token);
    match token.strip_suffix(':')?.to_ascii_lowercase().as_str() {
        "subject" => Some("subject"),
        "body" => Some("body"),
        _ => None,
    }
}

/// Split on whitespace, keeping double-quoted spans together as phrases.
/// An unterminated quote still yields a phrase from what follows it.
fn tokenize(input: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quote = false;
    // Column carried from a `subject:`/`body:` prefix into the phrase that opens
    // immediately after it.
    let mut pending_col: Option<String> = None;
    for c in input.chars() {
        match c {
            '"' => {
                if in_quote {
                    if !cur.is_empty() {
                        out.push(Token::Phrase(pending_col.take(), std::mem::take(&mut cur)));
                    } else {
                        pending_col = None;
                    }
                    in_quote = false;
                } else {
                    // A bare `subject:`/`body:` right before the quote scopes it.
                    if !cur.is_empty() {
                        if let Some(col) = scoped_col(&cur) {
                            pending_col = Some(col.to_string());
                            cur.clear();
                        } else {
                            out.push(Token::Word(std::mem::take(&mut cur)));
                        }
                    }
                    in_quote = true;
                }
            }
            c if c.is_whitespace() && !in_quote => {
                if !cur.is_empty() {
                    out.push(Token::Word(std::mem::take(&mut cur)));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(if in_quote {
            Token::Phrase(pending_col.take(), cur)
        } else {
            Token::Word(cur)
        });
    }
    out
}

pub fn parse(input: &str) -> ParsedQuery {
    let mut q = ParsedQuery::default();
    let mut fts_terms: Vec<String> = Vec::new();
    let mut text_terms: Vec<String> = Vec::new();
    let mut not_terms: Vec<String> = Vec::new();

    for token in tokenize(input) {
        let token = match token {
            // Quoted phrase: exact (non-prefix) FTS phrase match, optionally
            // scoped to a column (`subject:"quarterly report"`).
            Token::Phrase(col, p) => {
                let words: Vec<String> = p
                    .split_whitespace()
                    .map(clean_token)
                    .filter(|w| !w.is_empty())
                    .collect();
                if !words.is_empty() {
                    let phrase = words.join(" ");
                    match col {
                        Some(c) => fts_terms.push(format!("{c}:\"{phrase}\"")),
                        None => {
                            fts_terms.push(format!("\"{phrase}\""));
                            // Sender-boost only applies to unscoped free text.
                            q.terms.push(fold(&phrase));
                        }
                    }
                    text_terms.push(phrase);
                }
                continue;
            }
            Token::Word(w) => w,
        };
        // Gmail-style negation: a token starting with '-' excludes the rest of
        // it (e.g. "-draft"). A bare "-" or "-:" cleans to nothing and is
        // dropped. Handled before operator parsing so "-from" is a text
        // exclusion, not a malformed operator.
        if let Some(rest) = token.strip_prefix('-')
            && let Some((key, value)) = rest.split_once(':')
            && !value.is_empty()
            && matches!(
                key.to_ascii_lowercase().as_str(),
                "from" | "to" | "cc" | "label" | "is" | "has" | "in"
            )
        {
            let value = value.trim_matches([',', ';']);
            let handled = match (
                key.to_ascii_lowercase().as_str(),
                value.to_ascii_lowercase().as_str(),
            ) {
                ("from", _) => {
                    q.not_from = Some(value.to_owned());
                    true
                }
                ("to", _) => {
                    q.not_to = Some(value.to_owned());
                    true
                }
                ("cc", _) => {
                    q.not_cc = Some(value.to_owned());
                    true
                }
                ("label", _) => {
                    q.not_label = Some(value.to_owned());
                    true
                }
                ("in", "inbox" | "sent" | "drafts" | "trash" | "spam") => {
                    q.not_in_role = Some(value.to_ascii_lowercase());
                    true
                }
                ("in", "archive" | "done") => {
                    q.not_in_role = Some("archive".into());
                    true
                }
                ("in", name) => {
                    q.not_in_name = Some(name.to_owned());
                    true
                }
                ("is", "read") => {
                    q.is_unread = Some(true);
                    true
                }
                ("is", "unread") => {
                    q.is_read = Some(true);
                    true
                }
                ("is", "starred" | "flagged") => {
                    q.not_starred = true;
                    true
                }
                ("is", "important") => {
                    q.not_important = true;
                    true
                }
                ("has", "attachment") => {
                    q.no_attachment = true;
                    true
                }
                _ => false,
            };
            // A value we do not know is no operator: the word is excluded.
            if handled {
                continue;
            }
        }
        if let Some(rest) = token.strip_prefix('-') {
            let clean = clean_token(rest.trim_start_matches('-'));
            if !clean.is_empty() {
                not_terms.push(fts_term(&clean));
            }
            continue;
        }
        // Operators are case-insensitive on both the key ("In:" == "in:") and
        // the value ("in:Sent" == "in:sent"); users type them however they like.
        let (key, value) = match token.split_once(':') {
            Some((k, v)) => (k.to_ascii_lowercase(), v),
            None => (String::new(), ""),
        };
        // Tolerate list punctuation around operator values:
        // `from:a@b.com, report` must not poison the address filter.
        let value = value.trim_matches([',', ';']);
        match key.as_str() {
            // Address operators keep the value's original case (matched
            // case-insensitively downstream); a bare "from:" is a no-op.
            // `from:me`: mail you wrote yourself, whichever address it went out from.
            "from" if value.eq_ignore_ascii_case("me") => q.is_sent = Some(true),
            "from" => {
                if !value.is_empty() {
                    q.from = Some(value.to_string());
                }
            }
            "to" if value.eq_ignore_ascii_case("me") => q.to_me = Some(true),
            "to" => {
                if !value.is_empty() {
                    q.to = Some(value.to_string());
                }
            }
            "cc" if value.eq_ignore_ascii_case("me") => q.cc_me = Some(true),
            "cc" => {
                if !value.is_empty() {
                    q.cc = Some(value.to_string());
                }
            }
            "bcc" => {
                if !value.is_empty() {
                    q.bcc = Some(value.to_string());
                }
            }
            "filename" => {
                if !value.is_empty() {
                    q.filename = Some(value.to_string());
                }
            }
            "label" => {
                if !value.is_empty() {
                    q.label = Some(value.to_string());
                }
            }
            "in" => {
                match value.to_ascii_lowercase().as_str() {
                    "inbox" => q.in_folder = Some("inbox".into()),
                    "sent" => q.in_folder = Some("sent".into()),
                    "drafts" => q.in_folder = Some("drafts".into()),
                    "trash" => q.in_folder = Some("trash".into()),
                    "spam" => q.in_folder = Some("spam".into()),
                    "archive" | "done" => q.in_folder = Some("archive".into()),
                    // Not a standard place: a folder with that name.
                    "" => {}
                    _ => q.in_folder_name = Some(value.to_lowercase()),
                }
            }
            "is" => match value.to_ascii_lowercase().as_str() {
                "unread" => q.is_unread = Some(true),
                "read" => q.is_read = Some(true),
                "important" => q.is_important = Some(true),
                "starred" | "flagged" => q.is_starred = Some(true),
                "draft" => q.is_draft = Some(true),
                "sent" => q.is_sent = Some(true),
                "automated" | "bulk" => q.is_automated = Some(true),
                _ => {}
            },
            "has" => {
                if value.eq_ignore_ascii_case("attachment") {
                    q.has_attachment = Some(true);
                } else if value.eq_ignore_ascii_case("unsubscribe") {
                    q.has_unsubscribe = Some(true);
                } else if value.eq_ignore_ascii_case("invite") {
                    q.has_invite = Some(true);
                }
            }
            "after" => {
                if let Some(bound) = parse_day_start(value) {
                    q.after_ms = Some(q.after_ms.map_or(bound, |old| old.max(bound)));
                }
            }
            "before" => {
                if let Some(bound) = parse_day_start(value) {
                    q.before_ms = Some(q.before_ms.map_or(bound, |old| old.min(bound)));
                }
            }
            // Relative dates: `newer_than:7d` / `older_than:3m`. They set the
            // same bounds as `after:`/`before:`; when both forms are given the
            // tighter bound wins.
            "newer_than" => {
                if let Some(ms) = parse_age_ms(value) {
                    let bound = now_ms() - ms;
                    q.after_ms = Some(q.after_ms.map_or(bound, |old| old.max(bound)));
                }
            }
            "older_than" => {
                if let Some(ms) = parse_age_ms(value) {
                    let bound = now_ms() - ms;
                    q.before_ms = Some(q.before_ms.map_or(bound, |old| old.min(bound)));
                }
            }
            "larger" => q.larger_bytes = parse_size(value),
            "smaller" => q.smaller_bytes = parse_size(value),
            // Column-scoped text: `subject:foo` / `body:foo` restrict the FTS
            // match to that column. A bare `subject:` / `body:` is a no-op.
            // Free-text (embedding) still sees the word; sender-boost does not.
            "subject" | "body" => {
                let clean = clean_token(value);
                if !clean.is_empty() {
                    fts_terms.push(fts_col_term(Some(key.as_str()), &clean));
                    text_terms.push(clean);
                }
            }
            // Exclude a term from results: "exclude:draft" drops any thread
            // whose messages match "draft". A bare "exclude:" is a no-op.
            "exclude" => {
                let clean = clean_token(value);
                if !clean.is_empty() {
                    not_terms.push(fts_term(&clean));
                }
            }
            // Not an operator (includes non-operator tokens with ':' like "12:30").
            _ => {
                let clean = clean_token(&token);
                if !clean.is_empty() {
                    fts_terms.push(fts_term(&clean));
                    q.terms.push(fold(&clean));
                    text_terms.push(clean);
                }
            }
        }
    }

    // Explicit AND: FTS5 rejects implicit-AND juxtaposition of the
    // parenthesized groups fts_term() can produce.
    q.fts = fts_terms.join(" AND ");
    q.fts_or = fts_terms.join(" OR ");
    q.fts_not = not_terms.join(" OR ");
    q.text = text_terms.join(" ");
    q
}

/// `YYYY-MM-DD` (or with `/` or `.`) as the start of that day in local time,
/// in milliseconds. Anything else, including a day that does not exist, makes
/// the operator a no-op.
fn parse_day_start(value: &str) -> Option<i64> {
    use chrono::{LocalResult, NaiveDate, TimeZone};
    let normalized = value.replace(['/', '.'], "-");
    let day = NaiveDate::parse_from_str(&normalized, "%Y-%m-%d").ok()?;
    let start = day.and_hms_opt(0, 0, 0)?;
    match chrono::Local.from_local_datetime(&start) {
        LocalResult::Single(time) => Some(time.timestamp_millis()),
        LocalResult::Ambiguous(first, _) => Some(first.timestamp_millis()),
        // Midnight skipped by a daylight-saving change: use the UTC reading.
        LocalResult::None => Some(start.and_utc().timestamp_millis()),
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// An age such as `12h`, `7d`, `2w`, `3m` (30 days) or `1y` (365 days) in
/// milliseconds. A bare number or another unit is a no-op operator.
fn parse_age_ms(value: &str) -> Option<i64> {
    let lower = value.trim().to_ascii_lowercase();
    let unit = lower.chars().last()?;
    let hour = 3_600_000_i64;
    let factor = match unit {
        'h' => hour,
        'd' => 24 * hour,
        'w' => 7 * 24 * hour,
        'm' => 30 * 24 * hour,
        'y' => 365 * 24 * hour,
        _ => return None,
    };
    let count: i64 = lower[..lower.len() - 1].parse().ok()?;
    // Ten thousand years of anything is a typo, and would overflow.
    (0..=10_000).contains(&count).then(|| count * factor)
}

/// A size such as `500`, `200k`, `5M`, `1.5mb` or `2G` in bytes (1024-based).
/// Anything else is a no-op operator.
fn parse_size(value: &str) -> Option<i64> {
    let lower = value.trim().to_ascii_lowercase();
    let lower = lower.strip_suffix('b').unwrap_or(&lower);
    let (number, factor) = match lower.chars().last()? {
        'k' => (&lower[..lower.len() - 1], 1024.0),
        'm' => (&lower[..lower.len() - 1], 1024.0 * 1024.0),
        'g' => (&lower[..lower.len() - 1], 1024.0 * 1024.0 * 1024.0),
        _ => (lower, 1.0),
    };
    let amount: f64 = number.parse().ok()?;
    if !amount.is_finite() || amount < 0.0 {
        return None;
    }
    let bytes = amount * factor;
    // Bounded so a silly value cannot overflow the integer column.
    (bytes <= 1.0e13).then_some(bytes as i64)
}

/// Escape FTS special syntax by dropping everything but word-ish characters.
fn clean_token(token: &str) -> String {
    token
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '@' || *c == '.' || *c == '-' || *c == '_')
        .collect()
}

/// One FTS5 prefix term for a cleaned token. The index tokenizer
/// (unicode61 remove_diacritics 2) folds Vietnamese vowel diacritics but not
/// đ/Đ - a distinct letter, not a combining mark - so a leading unaccented
/// "d" also tries the "đ" variant ("don" matches both "dọn" and "đơn").
fn fts_term(clean: &str) -> String {
    fts_col_term(None, clean)
}

/// Like `fts_term`, but optionally constrained to a single FTS5 column
/// (`subject` / `body`) so `subject:foo` only matches the subject. FTS5 accepts
/// a column filter in front of a phrase or a parenthesized group.
fn fts_col_term(col: Option<&str>, clean: &str) -> String {
    let base = if let Some(rest) = clean.strip_prefix(['d', 'D']) {
        format!("(\"{clean}\"* OR \"đ{rest}\"*)")
    } else {
        format!("\"{clean}\"*")
    };
    match col {
        Some(c) => format!("{c}:{base}"),
        None => base,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_operators() {
        let q = parse("from:alice in:inbox is:unread has:attachment quarterly report");
        assert_eq!(q.from.as_deref(), Some("alice"));
        assert_eq!(q.in_folder.as_deref(), Some("inbox"));
        assert_eq!(q.is_unread, Some(true));
        assert_eq!(q.has_attachment, Some(true));
        assert_eq!(q.fts, "\"quarterly\"* AND \"report\"*");
    }

    #[test]
    fn a_minus_before_an_operator_leaves_that_mail_out() {
        let q = parse(
            "-from:ann -to:bob -cc:cy -label:work -is:starred -is:important -has:attachment budget",
        );
        assert_eq!(q.not_from.as_deref(), Some("ann"));
        assert_eq!(q.not_to.as_deref(), Some("bob"));
        assert_eq!(q.not_cc.as_deref(), Some("cy"));
        assert_eq!(q.not_label.as_deref(), Some("work"));
        assert!(q.not_starred && q.not_important && q.no_attachment);
        let places = parse("-in:spam -in:Projects -in:done");
        assert_eq!(places.not_in_name.as_deref(), Some("projects"));
        assert_eq!(places.not_in_role.as_deref(), Some("archive"));
        assert_eq!(q.fts, "\"budget\"*");
        assert!(q.from.is_none() && q.is_starred.is_none());
        // Read and unread swap; a word is still excluded as before.
        let q = parse("-is:read -draft");
        assert_eq!(q.is_unread, Some(true));
        assert!(!q.fts_not.is_empty());
        let q = parse("-is:unread");
        assert_eq!(q.is_read, Some(true));
        // An unknown value is a plain excluded word.
        let q = parse("-is:nonsense");
        assert!(q.is_read.is_none() && !q.fts_not.is_empty());
    }

    #[test]
    fn cc_filename_and_label_operators_are_read_and_stay_out_of_the_text() {
        let q = parse("to:me cc:Me");
        assert_eq!((q.to_me, q.cc_me), (Some(true), Some(true)));
        assert!(q.to.is_none() && q.cc.is_none());
        let q = parse("from:me has:invite");
        assert_eq!((q.is_sent, q.has_invite), (Some(true), Some(true)));
        assert!(q.from.is_none());
        let q = parse("bcc:dave is:draft is:sent is:automated has:unsubscribe");
        assert_eq!(q.bcc.as_deref(), Some("dave"));
        assert_eq!(
            (q.is_draft, q.is_sent, q.is_automated, q.has_unsubscribe),
            (Some(true), Some(true), Some(true), Some(true))
        );
        assert!(q.fts.is_empty());
        let q = parse("cc:carol filename:report.pdf label:Work is:flagged budget");
        assert_eq!(q.cc.as_deref(), Some("carol"));
        assert_eq!(q.filename.as_deref(), Some("report.pdf"));
        assert_eq!(q.label.as_deref(), Some("Work"));
        assert_eq!(q.is_starred, Some(true));
        assert_eq!(q.fts, "\"budget\"*");
        // A bare operator is no filter.
        let q = parse("cc: filename: label:");
        assert!(q.cc.is_none() && q.filename.is_none() && q.label.is_none());
    }

    #[test]
    fn in_names_a_standard_place_or_any_folder() {
        let q = parse("in:Projects budget");
        assert!(q.in_folder.is_none());
        assert_eq!(q.in_folder_name.as_deref(), Some("projects"));
        assert_eq!(q.fts, "\"budget\"*");
        let q = parse("in:sent");
        assert_eq!(q.in_folder.as_deref(), Some("sent"));
        assert!(q.in_folder_name.is_none());
        assert!(parse("in:").in_folder_name.is_none());
    }

    #[test]
    fn date_and_size_operators_are_read_and_bad_values_ignored() {
        let q = parse("after:2026-01-31 before:2026/02/01 larger:5M smaller:200k report");
        let (after, before) = (q.after_ms.unwrap(), q.before_ms.unwrap());
        let day = 3_600_000;
        assert!(
            before - after >= 23 * day && before - after <= 25 * day,
            "about a day apart"
        );
        assert_eq!(q.larger_bytes, Some(5 * 1024 * 1024));
        assert_eq!(q.smaller_bytes, Some(200 * 1024));
        assert_eq!(q.fts, "\"report\"*", "operators must not leak into text");

        for bad in [
            "after:",
            "after:yesterday",
            "before:2026-02-30",
            "larger:big",
            "smaller:-3",
            "larger:1e99g",
        ] {
            let q = parse(bad);
            assert!(
                q.after_ms.is_none()
                    && q.before_ms.is_none()
                    && q.larger_bytes.is_none()
                    && q.smaller_bytes.is_none(),
                "{bad}"
            );
            assert!(q.fts.is_empty(), "{bad}");
        }
        assert_eq!(parse("larger:1.5mb").larger_bytes, Some(1_572_864));
        assert_eq!(parse("smaller:900").smaller_bytes, Some(900));
    }

    #[test]
    fn relative_ages_and_read_are_parsed() {
        let before = now_ms();
        let q = parse("newer_than:7d older_than:1y is:read");
        let week = 7 * 24 * 3_600_000;
        let after = q.after_ms.unwrap();
        assert!(after >= before - week && after <= now_ms() - week);
        assert!(q.before_ms.unwrap() < q.after_ms.unwrap());
        assert_eq!(q.is_read, Some(true));
        // The tighter bound wins when both forms are given.
        let q = parse("newer_than:1d after:2000-01-01");
        assert!(q.after_ms.unwrap() > before - 2 * 24 * 3_600_000);
        for bad in [
            "newer_than:7",
            "newer_than:d",
            "older_than:-1d",
            "older_than:5x",
            "newer_than:99999999y",
        ] {
            let q = parse(bad);
            assert!(q.after_ms.is_none() && q.before_ms.is_none(), "{bad}");
        }
    }

    #[test]
    fn operators_are_case_insensitive() {
        // "in:Sent" (capitalised) must resolve the same as "in:sent".
        let q = parse("in:Sent");
        assert_eq!(q.in_folder.as_deref(), Some("sent"));
        assert!(q.fts.is_empty(), "operator token must not leak into FTS");

        let q = parse("IN:INBOX IS:Unread HAS:Attachment");
        assert_eq!(q.in_folder.as_deref(), Some("inbox"));
        assert_eq!(q.is_unread, Some(true));
        assert_eq!(q.has_attachment, Some(true));
    }

    #[test]
    fn subject_and_body_scope_to_their_column() {
        let q = parse("subject:invoice body:overdue report");
        // Column-scoped terms carry an FTS5 column filter; free text does not.
        assert_eq!(
            q.fts,
            "subject:\"invoice\"* AND body:\"overdue\"* AND \"report\"*"
        );
        // "invoice"/"overdue" reach the embedding text but not sender-boost terms.
        assert!(q.text.contains("invoice") && q.text.contains("overdue"));
        assert_eq!(q.terms, vec!["report"]);
        // A bare operator is a no-op.
        assert!(parse("subject:").fts.is_empty());
    }

    #[test]
    fn subject_quoted_value_scopes_the_phrase() {
        let q = parse("subject:\"quarterly report\" budget");
        // The quoted value is an exact, column-scoped phrase; "budget" is free.
        assert_eq!(q.fts, "subject:\"quarterly report\" AND \"budget\"*");
        // Column-scoped phrases feed embedding text but not sender-boost.
        assert!(q.text.contains("quarterly report"));
        assert_eq!(q.terms, vec!["budget"]);
    }

    #[test]
    fn body_quoted_value_scopes_the_phrase() {
        let q = parse("body:\"past due\"");
        assert_eq!(q.fts, "body:\"past due\"");
    }

    #[test]
    fn case_marker_before_quote_still_scopes_the_phrase() {
        // `!`/`!!` right before the quote (documented as "ignore case" /
        // "match case exactly") must not break column scoping - previously
        // `body:!"..."` lost the "body" prefix entirely and fell through as
        // an unscoped, ungated positive term.
        let q = parse("body:!\"15.235.209.251\"");
        assert_eq!(q.fts, "body:\"15.235.209.251\"");

        let q = parse("subject:!!\"Exact Case\"");
        assert_eq!(q.fts, "subject:\"Exact Case\"");
    }

    #[test]
    fn subject_column_term_expands_dj_variant() {
        // d-initial values still get the đ variant, inside the column filter.
        let q = parse("subject:don");
        assert_eq!(q.fts, "subject:(\"don\"* OR \"đon\"*)");
    }

    #[test]
    fn non_operator_colon_token_is_free_text() {
        // A time like "12:30" is not an operator and stays searchable.
        let q = parse("12:30");
        assert_eq!(q.fts, "\"1230\"*");
    }

    #[test]
    fn leading_d_expands_to_dj_variant() {
        let q = parse("don dep");
        assert_eq!(q.fts, "(\"don\"* OR \"đon\"*) AND (\"dep\"* OR \"đep\"*)");
        assert_eq!(q.fts_or, "(\"don\"* OR \"đon\"*) OR (\"dep\"* OR \"đep\"*)");
    }

    #[test]
    fn fold_removes_accents() {
        assert_eq!(fold("Bé Dọn Dẹp"), "be don dep");
    }

    #[test]
    fn operator_value_tolerates_trailing_comma() {
        let q = parse("from:hoang.ngyen@nextwaves.com, software");
        assert_eq!(q.from.as_deref(), Some("hoang.ngyen@nextwaves.com"));
        assert_eq!(q.fts, "\"software\"*");
    }

    #[test]
    fn quoted_phrase_is_exact_match() {
        let q = parse("\"quarterly report\" budget");
        assert_eq!(q.fts, "\"quarterly report\" AND \"budget\"*");
        assert_eq!(q.text, "quarterly report budget");
        assert_eq!(q.terms, vec!["quarterly report", "budget"]);
    }

    #[test]
    fn unterminated_quote_is_still_a_phrase() {
        let q = parse("\"hello world");
        assert_eq!(q.fts, "\"hello world\"");
    }

    #[test]
    fn terms_are_folded_for_sender_matching() {
        let q = parse("Bé software");
        assert_eq!(q.terms, vec!["be", "software"]);
    }

    #[test]
    fn exclude_operator_collects_negated_terms() {
        // "draft" is d-initial, so it also gets the đ variant; "report" doesn't.
        let q = parse("report exclude:draft");
        assert_eq!(q.fts, "\"report\"*");
        assert_eq!(q.fts_not, "(\"draft\"* OR \"đraft\"*)");
        // Excluded terms must not leak into positive FTS, embedding text, or
        // the sender-boost terms.
        assert!(!q.text.contains("draft"));
        assert!(!q.terms.iter().any(|t| t.contains("draft")));
    }

    #[test]
    fn dash_prefix_is_exclusion() {
        let q = parse("report -draft -old");
        assert_eq!(q.fts, "\"report\"*");
        assert_eq!(q.fts_not, "(\"draft\"* OR \"đraft\"*) OR \"old\"*");
    }

    #[test]
    fn exclude_only_query_has_no_positive_fts() {
        let q = parse("-spam");
        assert!(q.fts.is_empty());
        assert_eq!(q.fts_not, "\"spam\"*");
    }

    #[test]
    fn bare_exclude_and_dash_are_noops() {
        let q = parse("hello exclude: -");
        assert_eq!(q.fts, "\"hello\"*");
        assert!(q.fts_not.is_empty());
    }

    #[test]
    fn exclude_preserves_value_case_like_positive_terms() {
        // The operator key is case-insensitive; the value keeps its case (FTS5
        // matches case-insensitively anyway). "Draft" is D-initial → đ variant.
        let q = parse("EXCLUDE:Draft");
        assert_eq!(q.fts_not, "(\"Draft\"* OR \"đraft\"*)");
    }
}
