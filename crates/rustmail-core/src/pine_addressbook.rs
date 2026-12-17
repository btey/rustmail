//! A Pine or Alpine address book (`~/.addressbook`) read as contacts.
//!
//! From Alpine's own technical notes ("Behind the Scenes"): one entry per
//! line of TAB-separated fields, `nickname`, `fullname`, `address`, `fcc`,
//! `comments` (the last two optional); a line that begins with spaces
//! continues the one before (a break falls after a TAB or between the
//! addresses of a list); a distribution list has its addresses in
//! parentheses; the full name is usually `Last, First`, and Alpine swaps it
//! to `First Last` when it uses an unquoted comma. A list is not a contact and
//! is counted as unusable.

use crate::contacts_io::blank_record;
use crate::models::ContactRecord;

/// "Last, First" as "First Last" when there is exactly one unquoted comma.
fn natural_order(fullname: &str) -> String {
    let name = fullname.trim();
    if name.starts_with('"') || name.matches(',').count() != 1 {
        return name.trim_matches('"').to_owned();
    }
    let (last, first) = name.split_once(',').unwrap_or((name, ""));
    let (last, first) = (last.trim(), first.trim());
    if last.is_empty() || first.is_empty() {
        return name.replace(',', "").trim().to_owned();
    }
    format!("{first} {last}")
}

/// The contacts of the file, how many entries could not be used, and how many
/// were left unread after `limit`.
pub fn parse(text: &str, limit: usize) -> (Vec<ContactRecord>, usize, usize) {
    // Join the continuation lines.
    let mut lines: Vec<String> = Vec::new();
    for raw in text.lines().take(200_000) {
        if raw.starts_with(' ') {
            if let Some(last) = lines.last_mut() {
                last.push_str(raw.trim_start());
            }
        } else if !raw.trim().is_empty() {
            lines.push(raw.to_owned());
        }
    }
    let (mut records, mut invalid, mut over) = (Vec::new(), 0, 0);
    for line in lines {
        let fields: Vec<&str> = line.split('\t').collect();
        let address = fields.get(2).map_or("", |a| a.trim());
        if address.is_empty() || address.starts_with('(') {
            invalid += 1;
            continue;
        }
        let Some((phrase, email)) = crate::mutt_aliases::name_and_address(address) else {
            invalid += 1;
            continue;
        };
        if records.len() >= limit {
            over += 1;
            continue;
        }
        let nickname = fields.first().map_or("", |n| n.trim());
        let fullname = fields.get(1).map_or("", |n| n.trim());
        let mut record = blank_record();
        record.name = [natural_order(fullname), phrase, nickname.to_owned()]
            .into_iter()
            .find(|name| !name.trim().is_empty())
            .unwrap_or_default();
        record.email = email;
        record.notes = fields.get(4).map_or("", |c| c.trim()).to_owned();
        records.push(record);
    }
    (records, invalid, over)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn people_are_contacts_and_lists_are_counted() {
        let file = "ann\tExample, Ann\tann@example.org\t\tMet in 2019\n\
bob\t\tBob B <bob@example.org>\n\
carl\tCarl C\tcarl@example.org\tfolder\t\n\
team\tThe team\t(ann@example.org, bob@example.org)\n\
wrapped\tLong, Name\t\n   long@example.org\t\tnote\n\
nobody\tNo Address\t\n\
\n";
        let (records, invalid, over) = parse(file, 100);
        let names: Vec<&str> = records.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            ["Ann Example", "Bob B", "Carl C", "Name Long"],
            "{records:?}"
        );
        assert_eq!((invalid, over), (2, 0));
        assert_eq!(records[0].notes, "Met in 2019");
        assert_eq!(records[3].email, "long@example.org");
        assert_eq!(records[3].notes, "note");
        let (limited, _, over) = parse(file, 1);
        assert_eq!((limited.len(), over), (1, 3));
    }

    #[test]
    fn names_keep_their_order_when_the_comma_is_not_a_swap() {
        assert_eq!(natural_order("Smith, Joe"), "Joe Smith");
        assert_eq!(natural_order("\"Smith, Joe\""), "Smith, Joe");
        assert_eq!(natural_order("A, B, C"), "A, B, C");
        assert_eq!(natural_order("Plain Name"), "Plain Name");
        assert_eq!(natural_order("Last,"), "Last");
    }

    #[test]
    fn damaged_files_give_nothing_and_never_panic() {
        for text in ["", "\t\t", "   \n  x", "a\tb\t(", "a\tb\t<", "\0\t\0\t\0"] {
            let _ = parse(text, 10);
        }
    }
}
