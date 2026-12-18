//! An abook address book (`~/.abook/addressbook`) read as contacts.
//!
//! The layout is from abook's own `database.c` (`write_database` and
//! `parse_database`): a `# abook addressbook file` comment, a `[format]`
//! section (`program=`, `version=`), then one section per contact named
//! `[0]`, `[1]`, ... with `key=value` lines. Nothing is quoted or escaped. The
//! keys are `name`, `email` (one comma-separated line for all addresses),
//! `address`, `address2`, `city`, `state`, `zip`, `country`, `phone`,
//! `workphone`, `fax`, `mobile`, `nick`, `url`, `notes`, `anniversary` and
//! `groups` (comma-separated), plus custom keys. A line starting with `#` is a
//! comment; abook keeps a contact only when it has a name, so does this.
//! The file is untrusted text; nothing in it is run.

use crate::contacts_io::blank_record;
use crate::models::{ContactRecord, MAX_CONTACT_EXTRAS};

fn valid_email(email: &str) -> bool {
    email.len() <= 320
        && email.matches('@').count() == 1
        && !email.starts_with('@')
        && !email.ends_with('@')
        && !email
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '<' | '>' | '"' | ','))
}

/// One section's lines made into a contact; `None` when it has no name.
fn build(fields: &[(String, String)]) -> Option<(ContactRecord, bool)> {
    let get = |key: &str| {
        fields
            .iter()
            .find(|(k, v)| k == key && !v.trim().is_empty())
            .map(|(_, v)| v.trim().to_owned())
    };
    let name = get("name")?;
    let mut record = blank_record();
    record.name = name;
    let mut usable = false;
    for address in get("email").unwrap_or_default().split(',') {
        let address = address.trim();
        if !valid_email(address) {
            continue;
        }
        usable = true;
        if record.email.is_empty() {
            record.email = address.to_owned();
        } else if !record.extras.emails.iter().any(|e| e == address)
            && record.extras.emails.len() < MAX_CONTACT_EXTRAS
        {
            record.extras.emails.push(address.to_owned());
        }
    }
    // The first number is the contact's phone; the others keep their kind.
    for (key, kind) in [
        ("phone", "home"),
        ("workphone", "work"),
        ("mobile", "mobile"),
        ("fax", "other"),
    ] {
        let Some(number) = get(key) else {
            continue;
        };
        if record.phone.is_empty() {
            record.phone = number.clone();
        } else if record.extras.phones.len() < MAX_CONTACT_EXTRAS {
            record.extras.phones.push(number.clone());
        }
        record
            .extras
            .kinds
            .insert(format!("tel:{number}"), kind.to_owned());
    }
    record.website = get("url").unwrap_or_default();
    record.tags = get("groups").unwrap_or_default().replace(", ", ",");
    let mut notes = Vec::new();
    if let Some(nick) = get("nick") {
        notes.push(format!("Nickname: {nick}"));
    }
    if let Some(text) = get("notes") {
        notes.push(text);
    }
    record.notes = notes.join("\n");
    let lines: Vec<String> = ["address", "address2"]
        .iter()
        .filter_map(|key| get(key))
        .collect();
    let place: Vec<String> = ["zip", "city", "state", "country"]
        .iter()
        .filter_map(|key| get(key))
        .collect();
    let mut parts = lines;
    if !place.is_empty() {
        parts.push(place.join(" "));
    }
    record.postal_address = parts.join("\n");
    Some((record, usable))
}

/// The contacts of the file, how many entries could not be used (no name or no
/// valid address), and how many were left unread after `limit`.
pub fn parse(text: &str, limit: usize) -> (Vec<ContactRecord>, usize, usize) {
    let (mut records, mut invalid, mut over) = (Vec::new(), 0, 0);
    let mut section: Option<Vec<(String, String)>> = None;
    let mut finish = |fields: Option<Vec<(String, String)>>| {
        let Some(fields) = fields else {
            return;
        };
        match build(&fields) {
            Some((record, true)) => {
                if records.len() >= limit {
                    over += 1;
                } else {
                    records.push(record);
                }
            }
            _ => invalid += 1,
        }
    };
    for line in text.lines().take(500_000) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[') {
            // Like abook, a `[` line without `]` opens nothing.
            if rest.contains(']') {
                let name = rest.split(']').next().unwrap_or_default();
                finish(section.take());
                // `[format]` holds the program and version, not a contact.
                if name != "format" {
                    section = Some(Vec::new());
                }
            }
            continue;
        }
        if let (Some(fields), Some((key, value))) = (section.as_mut(), line.split_once('=')) {
            // At most 64 lines of at most 4,000 characters are kept per entry.
            if fields.len() < 64 {
                fields.push((
                    key.trim().to_ascii_lowercase(),
                    value.chars().take(4_000).collect(),
                ));
            }
        }
    }
    finish(section.take());
    (records, invalid, over)
}

/// Whether the text looks like an abook file.
pub fn looks_like(text: &str) -> bool {
    text.lines()
        .take(40)
        .any(|line| line.trim_end() == "program=abook")
        || text.starts_with("# abook addressbook file")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "# abook addressbook file\n\n[format]\nprogram=abook\nversion=0.6.1\n\n\
        [0]\nname=Ann Lee\nemail=ann@example.org,ann@home.example\nnick=annie\nphone=111\nmobile=222\n\
        city=Oslo\nzip=0150\naddress=Main St 1\ngroups=friends, work\nnotes=met at a=b meeting\nurl=https://ann.example\n\n\
        [1]\nname=No Mail\nphone=5\n\n[2]\nemail=nobody@example.org\n\n[3]\nname=Bob\nemail=bob@example.org\n";

    #[test]
    fn contacts_come_out_with_their_fields_and_the_header_is_not_one() {
        let (records, invalid, over) = parse(SAMPLE, 100);
        assert_eq!((records.len(), invalid, over), (2, 2, 0));
        let ann = &records[0];
        assert_eq!(ann.name, "Ann Lee");
        assert_eq!(ann.email, "ann@example.org");
        assert_eq!(ann.extras.emails, ["ann@home.example"]);
        assert_eq!(
            (ann.phone.as_str(), ann.extras.phones.as_slice()),
            ("111", ["222".to_owned()].as_slice())
        );
        assert_eq!(
            ann.extras.kinds.get("tel:222").map(String::as_str),
            Some("mobile")
        );
        assert_eq!(ann.tags, "friends,work");
        assert_eq!(ann.website, "https://ann.example");
        assert_eq!(ann.postal_address, "Main St 1\n0150 Oslo");
        assert_eq!(ann.notes, "Nickname: annie\nmet at a=b meeting");
        assert_eq!(records[1].name, "Bob");
    }

    #[test]
    fn the_limit_hostile_text_and_a_missing_header_are_handled() {
        let (records, _, over) = parse(SAMPLE, 1);
        assert_eq!((records.len(), over), (1, 1));
        assert_eq!(parse("", 10).0.len(), 0);
        // Lines outside a section, and a `[` line without `]`, open nothing.
        let (records, invalid, _) = parse("name=Lost\nemail=a@b.c\n[broken\nname=x\n", 10);
        assert_eq!((records.len(), invalid), (0, 0));
        assert!(looks_like(SAMPLE) && !looks_like("alias a b@c.d\n"));
    }
}
