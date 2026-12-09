//! Variables in message templates: `{{name}}`, `{{date}}` and so on.
//!
//! A template is the person's own text, but the values come from the message
//! being written, which can hold anything a contact's name holds. So values are
//! inserted as plain text, once (a value that itself looks like `{{date}}` is
//! not expanded again), and a variable that cannot be filled (no recipient yet)
//! stays as written so the person sees it and fills it in.

use chrono::{DateTime, Datelike, Local, Timelike};

/// What the variables can say about the message being written.
#[derive(Debug, Clone, Default)]
pub(crate) struct Variables {
    /// The first recipient's display name, when the address has one.
    pub recipient_name: Option<String>,
    pub recipient_email: Option<String>,
    pub sender_name: Option<String>,
    pub sender_email: Option<String>,
}

/// The names a template may use, for the help text.
#[cfg(test)]
pub(crate) const NAMES: [&str; 8] = [
    "name",
    "first_name",
    "email",
    "sender_name",
    "sender_email",
    "date",
    "time",
    "weekday",
];

/// First recipient of a comma- or semicolon-separated address list, as
/// `(display name, email)`. Understands `Name <a@b.c>`, `"Name, Jr" <a@b.c>`
/// and a bare `a@b.c`.
pub(crate) fn first_recipient(list: &str) -> Option<(Option<String>, String)> {
    let mut in_quotes = false;
    let end = list
        .char_indices()
        .find(|&(_, c)| {
            if c == '"' {
                in_quotes = !in_quotes;
            }
            !in_quotes && (c == ',' || c == ';')
        })
        .map_or(list.len(), |(i, _)| i);
    let entry = list[..end].trim();
    if entry.is_empty() {
        return None;
    }
    if let (Some(open), Some(close)) = (entry.rfind('<'), entry.rfind('>'))
        && open < close
    {
        let email = entry[open + 1..close].trim();
        let name = entry[..open].trim().trim_matches('"').trim();
        return (!email.is_empty()).then(|| {
            (
                (!name.is_empty()).then(|| name.to_owned()),
                email.to_owned(),
            )
        });
    }
    entry.contains('@').then(|| (None, entry.to_owned()))
}

fn weekday(now: &DateTime<Local>) -> &'static str {
    ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"]
        [now.weekday().num_days_from_monday() as usize]
}

fn value(name: &str, vars: &Variables, now: &DateTime<Local>) -> Option<String> {
    let recipient_name = || {
        vars.recipient_name
            .clone()
            .filter(|name| !name.trim().is_empty())
    };
    match name {
        "name" => recipient_name(),
        "first_name" => recipient_name()
            .and_then(|name| name.split_whitespace().next().map(str::to_owned)),
        "email" => vars.recipient_email.clone(),
        "sender_name" => vars.sender_name.clone().filter(|name| !name.trim().is_empty()),
        "sender_email" => vars.sender_email.clone(),
        "date" => Some(format!(
            "{:04}-{:02}-{:02}",
            now.year(),
            now.month(),
            now.day()
        )),
        "time" => Some(format!("{:02}:{:02}", now.hour(), now.minute())),
        "weekday" => Some(weekday(now).to_owned()),
        _ => None,
    }
}

/// Replace every known `{{variable}}` in `text`. Names are case-insensitive
/// and may have spaces inside the braces. Unknown names and variables without
/// a value stay as written.
pub(crate) fn expand(text: &str, vars: &Variables, now: &DateTime<Local>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            out.push_str(&rest[start..]);
            return out;
        };
        let name = after[..end].trim().to_ascii_lowercase();
        match value(&name, vars, now) {
            Some(value) => out.push_str(&value),
            None => out.push_str(&rest[start..start + 2 + end + 2]),
        }
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn now() -> DateTime<Local> {
        // 2026-12-07 was a Monday.
        Local.with_ymd_and_hms(2026, 12, 7, 9, 5, 0).unwrap()
    }

    fn vars() -> Variables {
        Variables {
            recipient_name: Some("Ada Lovelace".into()),
            recipient_email: Some("ada@example.com".into()),
            sender_name: Some("Grace".into()),
            sender_email: Some("grace@example.org".into()),
        }
    }

    #[test]
    fn every_variable_is_filled() {
        let text = NAMES.map(|name| format!("{{{{{name}}}}}")).join("|");
        assert_eq!(
            expand(&text, &vars(), &now()),
            "Ada Lovelace|Ada|ada@example.com|Grace|grace@example.org|2026-12-07|09:05|Monday"
        );
    }

    #[test]
    fn names_ignore_case_and_inner_spaces() {
        assert_eq!(
            expand("Hi {{ First_Name }}, on {{DATE}}.", &vars(), &now()),
            "Hi Ada, on 2026-12-07."
        );
    }

    #[test]
    fn unknown_names_and_missing_values_stay_as_written() {
        let none = Variables::default();
        assert_eq!(
            expand("Dear {{name}}, {{nothing}} {{date}}", &none, &now()),
            "Dear {{name}}, {{nothing}} 2026-12-07"
        );
        assert_eq!(expand("open {{name", &vars(), &now()), "open {{name");
        assert_eq!(expand("{{}} {{ }}", &vars(), &now()), "{{}} {{ }}");
    }

    #[test]
    fn a_value_is_not_expanded_again() {
        let tricky = Variables {
            recipient_name: Some("{{sender_email}}".into()),
            ..vars()
        };
        assert_eq!(expand("{{name}}", &tricky, &now()), "{{sender_email}}");
    }

    #[test]
    fn text_without_variables_and_odd_braces_is_unchanged() {
        for text in ["", "plain", "a { b } c", "}} {{", "{{{{name}}"] {
            let out = expand(text, &Variables::default(), &now());
            assert_eq!(out, text, "{text:?}");
        }
        assert_eq!(expand("{{{name}}}", &vars(), &now()), "{{{name}}}");
    }

    #[test]
    fn the_first_recipient_is_read_from_a_list() {
        assert_eq!(
            first_recipient("Ada Lovelace <ada@example.com>, bob@example.com"),
            Some((Some("Ada Lovelace".into()), "ada@example.com".into()))
        );
        assert_eq!(
            first_recipient("\"Lovelace, Ada\" <ada@example.com>; b@x.test"),
            Some((Some("Lovelace, Ada".into()), "ada@example.com".into()))
        );
        assert_eq!(
            first_recipient("bob@example.com"),
            Some((None, "bob@example.com".into()))
        );
        assert_eq!(first_recipient(""), None);
        assert_eq!(first_recipient("  , x@y.z"), None);
        assert_eq!(first_recipient("not an address"), None);
    }
}
