//! A Claws Mail address book (`addrbook-NNNNNN.xml` in `~/.claws-mail/addrbook`).
//!
//! The element and attribute names are from Claws Mail's own source
//! (`src/addrbook.c`: `address-book`, `person` with `uid`, `cn`, `first-name`,
//! `last-name`, `nick-name`, then `address-list` holding `address` elements
//! with `email`, `alias` and `remarks`), not from a real file. Groups, folders
//! and user attributes are not read. The file is untrusted text.

use crate::contacts_io::blank_record;
use crate::models::{ContactRecord, MAX_CONTACT_EXTRAS};
use quick_xml::{Reader, events::Event};

fn attribute(tag: &quick_xml::events::BytesStart<'_>, name: &str) -> String {
    tag.attributes()
        .flatten()
        .find(|a| a.key.as_ref() == name)
        .and_then(|a| {
            quick_xml::escape::unescape(&a.value)
                .ok()
                .map(|v| v.trim().to_owned())
        })
        .unwrap_or_default()
}

fn valid_email(email: &str) -> bool {
    email.len() <= 320
        && email.matches('@').count() == 1
        && !email.starts_with('@')
        && !email.ends_with('@')
        && !email.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// The people of the book as contacts, how many had no usable address, and
/// how many were left unread after `limit`.
pub fn parse(xml: &str, limit: usize) -> (Vec<ContactRecord>, usize, usize) {
    let mut reader = Reader::from_str(xml);
    let mut records = Vec::new();
    let (mut invalid, mut over) = (0, 0);
    let mut person: Option<ContactRecord> = None;
    let mut depth = 0usize;
    let mut buffer = Vec::new();
    while let Ok(event) = reader.read_event_into(&mut buffer) {
        match &event {
            Event::Start(tag) | Event::Empty(tag) => {
                if matches!(event, Event::Start(_)) {
                    depth += 1;
                    // A book is a few levels deep.
                    if depth > 16 {
                        break;
                    }
                }
                match tag.local_name().as_ref() {
                    "person" => {
                        let mut record = blank_record();
                        let first = attribute(tag, "first-name");
                        let last = attribute(tag, "last-name");
                        record.name = [
                            attribute(tag, "cn"),
                            format!("{first} {last}"),
                            attribute(tag, "nick-name"),
                        ]
                        .into_iter()
                        .map(|n| n.trim().to_owned())
                        .find(|n| !n.is_empty())
                        .unwrap_or_default();
                        if matches!(event, Event::Empty(_)) {
                            invalid += 1;
                        } else {
                            person = Some(record);
                        }
                    }
                    "address" => {
                        if let Some(record) = person.as_mut() {
                            let email = attribute(tag, "email");
                            if !valid_email(&email) {
                                continue;
                            }
                            if record.email.is_empty() {
                                record.email = email;
                                record.notes = attribute(tag, "remarks");
                            } else if !record.extras.emails.contains(&email)
                                && email != record.email
                                && record.extras.emails.len() < MAX_CONTACT_EXTRAS
                            {
                                record.extras.emails.push(email);
                            }
                        }
                    }
                    _ => {}
                }
            }
            Event::End(tag) => {
                depth = depth.saturating_sub(1);
                if tag.local_name().as_ref() == "person"
                    && let Some(mut record) = person.take()
                {
                    if record.email.is_empty() {
                        invalid += 1;
                    } else if records.len() >= limit {
                        over += 1;
                    } else {
                        if record.name.is_empty() {
                            record.name = record.email.clone();
                        }
                        records.push(record);
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buffer.clear();
    }
    (records, invalid, over)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOOK: &str = r#"<?xml version="1.0" encoding="UTF-8" ?>
<address-book name="Personal">
  <person uid="1" first-name="Ann" last-name="Example" nick-name="annie" cn="Ann Example">
    <address-list>
      <address uid="2" alias="work" email="ann@example.org" remarks="Met in 2019"/>
      <address uid="3" alias="home" email="ann@home.example"/>
      <address uid="4" alias="dup" email="ann@home.example"/>
    </address-list>
    <attribute-list><attribute name="phone">123</attribute></attribute-list>
  </person>
  <person uid="5" first-name="Bob" last-name="B" cn="">
    <address-list><address uid="6" email="bob@example.org"/></address-list>
  </person>
  <person uid="7" cn="Nobody"><address-list><address uid="8" email="not an address"/></address-list></person>
  <person uid="9" nick-name="nick"><address-list><address email="nick@example.org"/></address-list></person>
  <group uid="10" name="Team"><member-list><member pid="1" eid="2"/></member-list></group>
</address-book>"#;

    #[test]
    fn people_with_addresses_become_contacts_and_the_rest_is_counted() {
        let (records, invalid, over) = parse(BOOK, 100);
        assert_eq!((records.len(), invalid, over), (3, 1, 0), "{records:?}");
        assert_eq!(records[0].name, "Ann Example");
        assert_eq!(records[0].email, "ann@example.org");
        assert_eq!(records[0].notes, "Met in 2019");
        assert_eq!(records[0].extras.emails, ["ann@home.example"]);
        assert_eq!(records[1].name, "Bob B");
        assert_eq!(records[2].name, "nick");
        // The limit leaves the rest unread.
        let (records, _, over) = parse(BOOK, 1);
        assert_eq!((records.len(), over), (1, 2));
    }

    #[test]
    fn damaged_files_give_nothing_and_never_panic() {
        for text in [
            "",
            "<",
            "<address-book><person>",
            &"<person>".repeat(5000),
            "\0\0",
        ] {
            let (records, ..) = parse(text, 10);
            assert!(records.len() <= 10);
        }
    }
}
