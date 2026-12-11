//! The address books of a Thunderbird profile (`abook.sqlite`, and the
//! numbered ones `abook-1.sqlite`...): every card becomes a saved contact.
//!
//! Thunderbird keeps a card as rows of `properties(card, name, value)`. The
//! database is copied to a private folder first (Thunderbird may be running
//! and holding it), then opened read-only; the profile is never changed. Not
//! imported: the old Mork files (`abook.mab`), mailing lists, photos, and the
//! "collected addresses" book (`history.sqlite`).

use crate::Core;
use crate::contacts_io::{ImportSummary, blank_record};
use crate::error::{CoreError, Result};
use crate::models::ContactRecord;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const MAX_DB_BYTES: u64 = 64 * 1024 * 1024;
const MAX_CARDS: usize = 20_000;
const MAX_VALUE: usize = 4096;

/// `(card, property, value)` rows to contacts. A card without a usable
/// address is counted as invalid, not imported. Returns the contacts and the
/// number of unusable cards.
pub(crate) fn contacts_from_properties(
    rows: impl IntoIterator<Item = (String, String, String)>,
) -> (Vec<ContactRecord>, usize) {
    let mut cards: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for (card, name, value) in rows {
        let value = value.trim();
        if value.is_empty() || value.len() > MAX_VALUE {
            continue;
        }
        cards
            .entry(card)
            .or_default()
            .entry(name)
            .or_insert_with(|| value.to_owned());
    }
    let mut records = Vec::new();
    let mut invalid = 0;
    for (_, props) in cards.into_iter().take(MAX_CARDS) {
        let get = |key: &str| props.get(key).map(String::as_str).unwrap_or("");
        let email = get("PrimaryEmail");
        if !email.contains('@') || email.contains(char::is_whitespace) {
            invalid += 1;
            continue;
        }
        let mut record = blank_record();
        record.email = email.to_owned();
        let display = get("DisplayName");
        record.name = if !display.is_empty() {
            display.to_owned()
        } else {
            format!("{} {}", get("FirstName"), get("LastName"))
                .trim()
                .to_owned()
        };
        record.company = get("Company").to_owned();
        record.job_title = get("JobTitle").to_owned();
        record.website = if get("WebPage1").is_empty() {
            get("WebPage2").to_owned()
        } else {
            get("WebPage1").to_owned()
        };
        record.notes = get("Notes").to_owned();
        record.tags = get("Category").replace('\u{1A}', ", ");
        record.birthday = birthday(get("BirthYear"), get("BirthMonth"), get("BirthDay"));
        let second = get("SecondEmail");
        if second.contains('@') && !second.eq_ignore_ascii_case(email) {
            record.extras.emails.push(second.to_owned());
        }
        phones(&props, &mut record);
        addresses(&props, &mut record);
        records.push(record);
    }
    (records, invalid)
}

fn birthday(year: &str, month: &str, day: &str) -> String {
    let (Ok(month), Ok(day)) = (month.parse::<u32>(), day.parse::<u32>()) else {
        return String::new();
    };
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return String::new();
    }
    match year.parse::<u32>() {
        Ok(year) if (1000..=9999).contains(&year) => format!("{year:04}-{month:02}-{day:02}"),
        _ => format!("--{month:02}-{day:02}"),
    }
}

fn phones(props: &BTreeMap<String, String>, record: &mut ContactRecord) {
    let mut numbers: Vec<(String, &str)> = Vec::new();
    for (key, kind) in [
        ("CellularNumber", "mobile"),
        ("WorkPhone", "work"),
        ("HomePhone", "home"),
        ("FaxNumber", "other"),
        ("PagerNumber", "other"),
    ] {
        if let Some(number) = props.get(key)
            && !numbers.iter().any(|(known, _)| known == number)
        {
            numbers.push((number.clone(), kind));
        }
    }
    let mut numbers = numbers.into_iter();
    if let Some((number, kind)) = numbers.next() {
        record
            .extras
            .kinds
            .insert(format!("tel:{number}"), kind.into());
        record.phone = number;
    }
    for (number, kind) in numbers.take(crate::models::MAX_CONTACT_EXTRAS) {
        record
            .extras
            .kinds
            .insert(format!("tel:{number}"), kind.into());
        record.extras.phones.push(number);
    }
}

fn addresses(props: &BTreeMap<String, String>, record: &mut ContactRecord) {
    let mut found: Vec<(String, &str)> = Vec::new();
    for (prefix, kind) in [("Work", "work"), ("Home", "home")] {
        let part = |suffix: &str| {
            props
                .get(&format!("{prefix}{suffix}"))
                .map(String::as_str)
                .unwrap_or("")
        };
        let town = [part("ZipCode"), part("City")]
            .iter()
            .filter(|p| !p.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join(" ");
        let lines: Vec<&str> = [
            part("Address"),
            part("Address2"),
            &town,
            part("State"),
            part("Country"),
        ]
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect();
        if !lines.is_empty() {
            found.push((lines.join(", "), kind));
        }
    }
    let mut found = found.into_iter();
    if let Some((address, kind)) = found.next() {
        record
            .extras
            .kinds
            .insert(format!("adr:{address}"), kind.into());
        record.postal_address = address;
    }
    for (address, kind) in found {
        record
            .extras
            .kinds
            .insert(format!("adr:{address}"), kind.into());
        record.extras.addresses.push(address);
    }
}

/// The address-book databases in the root of a profile folder.
fn books(profile: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(profile) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let book =
                name == "abook.sqlite" || (name.starts_with("abook-") && name.ends_with(".sqlite"));
            let meta = std::fs::symlink_metadata(entry.path()).ok()?;
            (book && meta.is_file() && !meta.file_type().is_symlink() && meta.len() <= MAX_DB_BYTES)
                .then(|| entry.path())
        })
        .collect();
    found.sort();
    found
}

/// Reads one copy of an address-book database.
fn read_book(path: &Path) -> Result<Vec<(String, String, String)>> {
    let work = tempfile::tempdir()?;
    let copy = work.path().join("abook.sqlite");
    std::fs::copy(path, &copy)?;
    for suffix in ["-wal", "-shm"] {
        let side = PathBuf::from(format!("{}{suffix}", path.display()));
        if std::fs::symlink_metadata(&side).is_ok_and(|m| m.is_file() && m.len() <= MAX_DB_BYTES) {
            let _ = std::fs::copy(&side, work.path().join(format!("abook.sqlite{suffix}")));
        }
    }
    let conn = rusqlite::Connection::open_with_flags(
        &copy,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| CoreError::Other(format!("{}: {e}", path.display())))?;
    let mut statement = conn
        .prepare("SELECT card, name, value FROM properties WHERE value IS NOT NULL")
        .map_err(|e| CoreError::Other(format!("{}: not an address book ({e})", path.display())))?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2).unwrap_or_default(),
            ))
        })
        .map_err(|e| CoreError::Other(e.to_string()))?
        .flatten()
        .take(MAX_CARDS * 40)
        .collect();
    Ok(rows)
}

impl Core {
    /// Adds the contacts of the address books in a Thunderbird profile folder.
    /// A contact whose address is already saved is left as it is. A profile
    /// with no address book gives an empty summary.
    pub async fn import_thunderbird_contacts(&self, profile: PathBuf) -> Result<ImportSummary> {
        let (records, invalid) = tokio::task::spawn_blocking(move || {
            let mut rows = Vec::new();
            for book in books(&profile) {
                // A book that cannot be read is skipped; the rest still import.
                if let Ok(mut part) = read_book(&book) {
                    // Cards of different books may share an id; keep them apart.
                    let tag = book.display().to_string();
                    for row in &mut part {
                        row.0 = format!("{tag}\u{0}{}", row.0);
                    }
                    rows.append(&mut part);
                }
            }
            contacts_from_properties(rows)
        })
        .await
        .map_err(|error| CoreError::Other(error.to_string()))?;
        self.import_records(records, invalid, 0).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(card: &str, pairs: &[(&str, &str)]) -> Vec<(String, String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (card.to_owned(), (*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn a_card_becomes_a_contact_with_its_phones_addresses_and_birthday() {
        let mut all = rows(
            "c1",
            &[
                ("DisplayName", "Ada Lovelace"),
                ("PrimaryEmail", "ada@example.org"),
                ("SecondEmail", "ada@home.example"),
                ("CellularNumber", "+44 1"),
                ("WorkPhone", "+44 2"),
                ("HomePhone", "+44 2"),
                ("Company", "Analytical"),
                ("WorkAddress", "1 Engine St"),
                ("WorkZipCode", "N1"),
                ("WorkCity", "London"),
                ("HomeCity", "Ockham"),
                ("BirthYear", "1815"),
                ("BirthMonth", "12"),
                ("BirthDay", "10"),
                ("Notes", "first programmer"),
            ],
        );
        all.extend(rows(
            "c2",
            &[
                ("FirstName", "Bob"),
                ("LastName", "B"),
                ("PrimaryEmail", "bob@example.org"),
                ("BirthMonth", "2"),
                ("BirthDay", "30"),
            ],
        ));
        all.extend(rows("c3", &[("DisplayName", "No Mail")]));
        all.extend(rows("c4", &[("PrimaryEmail", "has space@example.org")]));
        let (records, invalid) = contacts_from_properties(all);
        assert_eq!(invalid, 2);
        assert_eq!(records.len(), 2);
        let ada = &records[0];
        assert_eq!(ada.name, "Ada Lovelace");
        assert_eq!(ada.email, "ada@example.org");
        assert_eq!(ada.extras.emails, ["ada@home.example"]);
        assert_eq!(ada.phone, "+44 1");
        assert_eq!(ada.extras.phones, ["+44 2"]);
        assert_eq!(ada.extras.kinds["tel:+44 1"], "mobile");
        assert_eq!(ada.postal_address, "1 Engine St, N1 London");
        assert_eq!(ada.extras.addresses, ["Ockham"]);
        assert_eq!(ada.birthday, "1815-12-10");
        assert_eq!(ada.company, "Analytical");
        let bob = &records[1];
        assert_eq!(bob.name, "Bob B");
        assert_eq!(bob.birthday, "--02-30");
    }

    #[test]
    fn birthdays_need_a_real_month_and_day() {
        assert_eq!(birthday("1990", "5", "7"), "1990-05-07");
        assert_eq!(birthday("", "5", "7"), "--05-07");
        assert_eq!(birthday("1990", "13", "7"), "");
        assert_eq!(birthday("1990", "x", "7"), "");
        assert_eq!(birthday("90", "5", "7"), "--05-07");
    }

    #[test]
    fn a_real_sqlite_address_book_is_read_from_a_copy() {
        let profile = tempfile::tempdir().unwrap();
        let path = profile.path().join("abook.sqlite");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE properties (card TEXT, name TEXT, value TEXT);
             INSERT INTO properties VALUES ('a','DisplayName','Ada');
             INSERT INTO properties VALUES ('a','PrimaryEmail','ada@example.org');
             INSERT INTO properties VALUES ('b','PrimaryEmail','bob@example.org');",
        )
        .unwrap();
        drop(conn);
        std::fs::write(profile.path().join("history.sqlite"), b"not read").unwrap();
        assert_eq!(books(profile.path()), std::slice::from_ref(&path));
        let (records, invalid) = contacts_from_properties(read_book(&path).unwrap());
        assert_eq!((records.len(), invalid), (2, 0));
        assert!(books(&profile.path().join("missing")).is_empty());
        std::fs::write(profile.path().join("abook-1.sqlite"), b"garbage").unwrap();
        assert!(read_book(&profile.path().join("abook-1.sqlite")).is_err());
    }
}
