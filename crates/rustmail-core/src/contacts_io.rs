//! Contact import and export: vCard (`.vcf`) and CSV.
//!
//! Import never overwrites an address-book entry that already has the same
//! e-mail address (it is counted as skipped), reads at most [`MAX_IMPORT`]
//! contacts, and counts anything it cannot use instead of failing the whole
//! file. Export writes the saved address book. CSV cells that a spreadsheet
//! would run as a formula (`=`, `+`, `-`, `@` first) get a leading `'`, which
//! import removes again.

use crate::{
    Core,
    carddav::vcard,
    db::repo,
    error::{CoreError, Result},
    events::CoreEvent,
    models::ContactRecord,
};

/// Most contacts one import reads.
pub const MAX_IMPORT: usize = 5_000;
/// Largest file an import reads.
pub const MAX_IMPORT_BYTES: usize = 10 * 1024 * 1024;
/// The most picture data one vCard export carries (later pictures are left out).
const MAX_EXPORT_PHOTO_BYTES: usize = 64 * 1024 * 1024;
/// Longest value kept for one CSV field.
const MAX_FIELD: usize = 4_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContactFormat {
    VCard,
    Csv,
    /// A Claws Mail address book (`addrbook-NNNNNN.xml`); read only.
    ClawsXml,
    /// mutt or NeoMutt aliases (`alias key Name <address>` lines); read only.
    Mutt,
    /// A Pine or Alpine address book (`.addressbook`); read only.
    Pine,
    /// An abook address book (`~/.abook/addressbook`); read only.
    Abook,
}

impl ContactFormat {
    /// From a file name: `.vcf` and `.vcard` are vCard, `.csv` is CSV and `.xml`
    /// is a Claws Mail address book.
    pub fn from_file_name(name: &str) -> Option<Self> {
        // mutt's alias file is usually just called `aliases`.
        if name.eq_ignore_ascii_case("aliases") {
            return Some(Self::Mutt);
        }
        // Pine and Alpine keep theirs in `.addressbook`.
        // (A bare `addressbook` is abook's or Pine's; `guess` looks inside.)
        if name.eq_ignore_ascii_case(".addressbook") {
            return Some(Self::Pine);
        }
        let extension = name.rsplit_once('.')?.1.to_ascii_lowercase();
        match extension.as_str() {
            "vcf" | "vcard" => Some(Self::VCard),
            "csv" => Some(Self::Csv),
            "xml" => Some(Self::ClawsXml),
            "aliases" => Some(Self::Mutt),
            _ => None,
        }
    }

    /// The format of a file from its name, or, for a name that says nothing
    /// (`aliases`, `.muttrc` have no extension), from what it holds.
    pub fn guess(name: &str, text: &str) -> Option<Self> {
        if name.eq_ignore_ascii_case("addressbook") {
            return Some(if crate::abook_addressbook::looks_like(text) {
                Self::Abook
            } else {
                Self::Pine
            });
        }
        Self::from_file_name(name)
            .or_else(|| crate::abook_addressbook::looks_like(text).then_some(Self::Abook))
            .or_else(|| {
                text.lines()
                    .take(2_000)
                    .any(|line| {
                        line.trim_start()
                            .strip_prefix("alias")
                            .is_some_and(|rest| rest.starts_with([' ', '\t']))
                    })
                    .then_some(Self::Mutt)
            })
    }
}

/// The contacts of a file before anything is saved.
#[derive(Debug, Clone)]
pub struct ContactPreview {
    pub records: Vec<ContactRecord>,
    /// For each record: its address is already in the address book.
    pub saved: Vec<bool>,
    /// Entries without a usable address, or that could not be read.
    pub invalid: usize,
    /// Entries left unread after the limit of [`MAX_IMPORT`].
    pub over_limit: usize,
}

/// The records of a contact file in `format`, how many entries were not usable
/// and how many were left unread after the limit.
fn parse_contacts(text: &str, format: ContactFormat) -> Result<(Vec<ContactRecord>, usize, usize)> {
    if text.len() > MAX_IMPORT_BYTES {
        return Err(CoreError::Other("The file is larger than 10 MB".into()));
    }
    Ok(match format {
        ContactFormat::VCard => from_vcards(text),
        ContactFormat::Csv => from_csv(text)?,
        ContactFormat::ClawsXml => crate::claws_addressbook::parse(text, MAX_IMPORT),
        ContactFormat::Mutt => crate::mutt_aliases::parse(text, MAX_IMPORT),
        ContactFormat::Pine => crate::pine_addressbook::parse(text, MAX_IMPORT),
        ContactFormat::Abook => crate::abook_addressbook::parse(text, MAX_IMPORT),
    })
}

/// What an import did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImportSummary {
    pub added: usize,
    /// Already in the address book (same e-mail address); left as they are.
    pub skipped: usize,
    /// Entries without a usable e-mail address, or that could not be read.
    pub invalid: usize,
    /// Entries left unread after the limit of [`MAX_IMPORT`].
    pub over_limit: usize,
}

// ---------------------------------------------------------------- vCard

/// One vCard 3.0 card for each record, one after the other.
pub fn to_vcards(records: &[ContactRecord]) -> String {
    records
        .iter()
        .map(|record| vcard::serialize(record, &vcard::new_uid()))
        .collect()
}

/// The cards of a file, each as its own text.
fn split_vcards(text: &str) -> Vec<String> {
    let mut cards = Vec::new();
    let mut current: Option<String> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.eq_ignore_ascii_case("BEGIN:VCARD") {
            current = Some(String::new());
        }
        if let Some(card) = current.as_mut() {
            card.push_str(line);
            card.push_str("\r\n");
        }
        if trimmed.eq_ignore_ascii_case("END:VCARD")
            && let Some(card) = current.take()
        {
            cards.push(card);
        }
    }
    cards
}

/// The usable contacts of a vCard file, and how many cards were not usable.
pub fn from_vcards(text: &str) -> (Vec<ContactRecord>, usize, usize) {
    let cards = split_vcards(text);
    let over_limit = cards.len().saturating_sub(MAX_IMPORT);
    let mut invalid = 0;
    let records = cards
        .iter()
        .take(MAX_IMPORT)
        .filter_map(|card| match vcard::parse(card) {
            Ok(record) if valid_email(&record.email) => Some(record),
            _ => {
                invalid += 1;
                None
            }
        })
        .collect();
    (records, invalid, over_limit)
}

fn valid_email(email: &str) -> bool {
    let email = email.trim();
    email.len() <= 320
        && email.matches('@').count() == 1
        && !email.starts_with('@')
        && !email.ends_with('@')
        && !email.chars().any(|c| c.is_whitespace() || c.is_control())
}

// ------------------------------------------------------------------ CSV

const HEADER: [&str; 13] = [
    "Name",
    "Email",
    "Phone",
    "Company",
    "Job title",
    "Website",
    "Birthday",
    "Address",
    "Notes",
    "Tags",
    "Other emails",
    "Other phones",
    "Other addresses",
];

/// The values of one extra list as one cell: separated by `; `, so a value
/// with a comma still reads back (a value holding `;` or a line break is
/// written with the break and `;` made into spaces, as a list cell cannot
/// hold them).
fn list_cell(values: &[String]) -> String {
    values
        .iter()
        .map(|value| {
            value
                .replace([';', '\r', '\n'], " ")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>()
        .join("; ")
}

/// The values of a list cell (`;` or a line break between them), at most
/// [`MAX_CONTACT_EXTRAS`](crate::models::MAX_CONTACT_EXTRAS).
fn split_list(cell: &str) -> Vec<String> {
    cell.split([';', '\n'])
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .take(crate::models::MAX_CONTACT_EXTRAS)
        .collect()
}

fn csv_cell(value: &str) -> String {
    let mut value = value.replace("\r\n", "\n").replace('\r', "\n");
    if value.starts_with(['=', '+', '-', '@', '\t']) {
        value.insert(0, '\'');
    }
    if value.contains([',', '"', '\n']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value
    }
}

/// A CSV file (header row first) for the records.
pub fn to_csv(records: &[ContactRecord]) -> String {
    let mut out = HEADER.join(",");
    out.push_str("\r\n");
    for record in records {
        let (emails, phones, addresses) = (
            list_cell(&record.extras.emails),
            list_cell(&record.extras.phones),
            list_cell(&record.extras.addresses),
        );
        let cells = [
            &record.name,
            &record.email,
            &record.phone,
            &record.company,
            &record.job_title,
            &record.website,
            &record.birthday,
            &record.postal_address,
            &record.notes,
            &record.tags,
            &emails,
            &phones,
            &addresses,
        ];
        out.push_str(&cells.map(|cell| csv_cell(cell)).join(","));
        out.push_str("\r\n");
    }
    out
}

/// Rows of a CSV file: quoted fields may hold commas, quotes (`""`) and line
/// breaks. A leading byte-order mark is ignored; `;` is accepted instead of
/// `,` when the header line has no comma.
fn csv_rows(text: &str) -> Vec<Vec<String>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let first_line = text.lines().next().unwrap_or_default();
    let delimiter = if !first_line.contains(',') && first_line.contains(';') {
        ';'
    } else {
        ','
    };
    let mut rows = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if quoted {
            match c {
                '"' if chars.peek() == Some(&'"') => {
                    chars.next();
                    field.push('"');
                }
                '"' => quoted = false,
                _ => field.push(c),
            }
            continue;
        }
        match c {
            '"' if field.is_empty() => quoted = true,
            c if c == delimiter => row.push(std::mem::take(&mut field)),
            '\r' => {}
            '\n' => {
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
            }
            _ => field.push(c),
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    rows.retain(|row| row.iter().any(|cell| !cell.trim().is_empty()));
    rows
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Column {
    Name,
    First,
    Last,
    Email,
    Phone,
    Company,
    Job,
    Website,
    Birthday,
    Address,
    Notes,
    Tags,
    /// More addresses, phones and postal addresses (this app writes them in
    /// one cell each; Google and Outlook number them: `E-mail 2 - Value`).
    OtherEmails,
    OtherPhones,
    OtherAddresses,
}

fn column_of(header: &str) -> Option<Column> {
    let key: String = header
        .trim()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect();
    Some(match key.as_str() {
        "name" | "fullname" | "displayname" => Column::Name,
        "firstname" | "givenname" => Column::First,
        "lastname" | "surname" | "familyname" => Column::Last,
        "email" | "emailaddress" | "email1value" | "email1" | "mail" | "primaryemail" => {
            Column::Email
        }
        "phone" | "phonenumber" | "mobile" | "mobilephone" | "telephone" | "phone1value" => {
            Column::Phone
        }
        "company" | "companyname" | "organization" | "organizationname" | "organisation"
        | "org" => Column::Company,
        "jobtitle" | "title" | "position" => Column::Job,
        "website" | "url" | "webpage" => Column::Website,
        "birthday" | "birthdate" | "dateofbirth" => Column::Birthday,
        "address" | "postaladdress" | "homeaddress" | "street" => Column::Address,
        "notes" | "note" | "comments" => Column::Notes,
        "tags" | "categories" | "labels" | "groups" => Column::Tags,
        "otheremails" | "email2value" | "email3value" | "email2" | "email3" | "secondaryemail" => {
            Column::OtherEmails
        }
        "otherphones" | "phone2value" | "phone3value" | "phone2" | "phone3" => Column::OtherPhones,
        "otheraddresses" | "address2value" | "address2" => Column::OtherAddresses,
        _ => return None,
    })
}

fn clean_cell(cell: &str) -> String {
    let cell = cell.trim();
    // Undo the guard `to_csv` adds in front of a spreadsheet formula.
    let cell = match cell.strip_prefix('\'') {
        Some(rest) if rest.starts_with(['=', '+', '-', '@', '\t']) => rest,
        _ => cell,
    };
    crate::mime::without_bidi_controls(cell)
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .take(MAX_FIELD)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// An empty contact, for callers that fill one in.
pub fn blank_record_for_import() -> ContactRecord {
    blank_record()
}

pub(crate) fn blank_record() -> ContactRecord {
    ContactRecord {
        id: 0,
        name: String::new(),
        email: String::new(),
        phone: String::new(),
        company: String::new(),
        job_title: String::new(),
        website: String::new(),
        birthday: String::new(),
        postal_address: String::new(),
        notes: String::new(),
        tags: String::new(),
        is_favorite: false,
        interactions: 0,
        last_interacted: None,
        account_ids: Vec::new(),
        is_managed: true,
        extras: Default::default(),
        has_photo: false,
    }
}

/// The usable contacts of a CSV file, and how many rows were not usable. The
/// first row names the columns (see [`to_csv`]; Google and Outlook exports
/// work too). A file whose header names no e-mail column is refused.
pub fn from_csv(text: &str) -> Result<(Vec<ContactRecord>, usize, usize)> {
    let mut rows = csv_rows(text).into_iter();
    let header = rows
        .next()
        .ok_or_else(|| CoreError::Other("The file is empty".into()))?;
    let columns: Vec<Option<Column>> = header.iter().map(|name| column_of(name)).collect();
    if !columns.contains(&Some(Column::Email)) {
        return Err(CoreError::Other(
            "The first row of the file must name an Email column".into(),
        ));
    }
    let rows: Vec<Vec<String>> = rows.collect();
    let over_limit = rows.len().saturating_sub(MAX_IMPORT);
    let mut invalid = 0;
    let mut records = Vec::new();
    for row in rows.into_iter().take(MAX_IMPORT) {
        let mut record = blank_record();
        let (mut first, mut last) = (String::new(), String::new());
        for (column, cell) in columns.iter().zip(row.iter()) {
            let Some(column) = column else { continue };
            let cell = clean_cell(cell);
            if cell.is_empty() {
                continue;
            }
            let extras = match column {
                Column::OtherEmails => Some((&mut record.extras.emails, true)),
                Column::OtherPhones => Some((&mut record.extras.phones, false)),
                Column::OtherAddresses => Some((&mut record.extras.addresses, false)),
                _ => None,
            };
            if let Some((list, is_email)) = extras {
                for value in split_list(&cell) {
                    if (!is_email || valid_email(&value))
                        && !list.contains(&value)
                        && list.len() < crate::models::MAX_CONTACT_EXTRAS
                    {
                        list.push(value);
                    }
                }
                continue;
            }
            let target = match column {
                Column::OtherEmails | Column::OtherPhones | Column::OtherAddresses => continue,
                Column::Name => &mut record.name,
                Column::First => &mut first,
                Column::Last => &mut last,
                Column::Email => &mut record.email,
                Column::Phone => &mut record.phone,
                Column::Company => &mut record.company,
                Column::Job => &mut record.job_title,
                Column::Website => &mut record.website,
                Column::Birthday => &mut record.birthday,
                Column::Address => &mut record.postal_address,
                Column::Notes => &mut record.notes,
                Column::Tags => &mut record.tags,
            };
            // The first column of a kind wins (Google files repeat them).
            if target.is_empty() {
                *target = cell;
            }
        }
        if record.name.is_empty() {
            record.name = format!("{first} {last}").trim().to_owned();
        }
        if !valid_email(&record.email) {
            invalid += 1;
            continue;
        }
        if record.name.is_empty() {
            record.name = record.email.clone();
        }
        records.push(record);
    }
    Ok((records, invalid, over_limit))
}

// ----------------------------------------------------------------- Core

impl Core {
    /// The saved address book as one file.
    pub async fn export_contacts(&self, format: ContactFormat) -> Result<String> {
        let with_photos = format == ContactFormat::VCard;
        let records = self
            .db
            .read(move |conn| {
                let mut records = repo::contacts::list_records_unbounded(conn)?;
                // A vCard carries the picture; the list holds only whether
                // there is one. The photos together stay under a bound.
                if with_photos {
                    let mut total = 0usize;
                    for record in records.iter_mut().filter(|r| r.has_photo) {
                        if let Some(photo) = repo::contacts::photo(conn, record.id)? {
                            total += photo.len();
                            if total > MAX_EXPORT_PHOTO_BYTES {
                                break;
                            }
                            record.extras.photo = Some(photo);
                        }
                    }
                }
                Ok(records)
            })
            .await?;
        Ok(match format {
            ContactFormat::VCard => to_vcards(&records),
            ContactFormat::Csv => to_csv(&records),
            ContactFormat::ClawsXml
            | ContactFormat::Mutt
            | ContactFormat::Pine
            | ContactFormat::Abook => {
                return Err(CoreError::Other(
                    "Contacts can be exported as .vcf or .csv".into(),
                ));
            }
        })
    }

    /// Add the contacts of a file to the address book. Contacts whose e-mail
    /// address is already saved are left as they are.
    pub async fn import_contacts(
        &self,
        text: String,
        format: ContactFormat,
    ) -> Result<ImportSummary> {
        let (records, invalid, over_limit) = parse_contacts(&text, format)?;
        self.import_records(records, invalid, over_limit).await
    }

    /// Read the contacts of a file without saving any, so that the person can
    /// choose which to bring in. `saved[i]` says whether `records[i]` has an
    /// e-mail address that is already in the address book (it would be left as
    /// it is).
    pub async fn preview_contacts(
        &self,
        text: String,
        format: ContactFormat,
    ) -> Result<ContactPreview> {
        let (records, invalid, over_limit) = parse_contacts(&text, format)?;
        let emails: Vec<String> = records.iter().map(|r| r.email.clone()).collect();
        let saved = self
            .db
            .read(move |conn| {
                emails
                    .iter()
                    .map(|email| repo::contacts::is_saved_email(conn, email))
                    .collect::<Result<Vec<bool>>>()
            })
            .await?;
        Ok(ContactPreview {
            records,
            saved,
            invalid,
            over_limit,
        })
    }

    /// Add the contacts the person chose from a [`ContactPreview`]; `invalid`
    /// and `over_limit` are carried into the summary.
    pub async fn import_selected_contacts(
        &self,
        records: Vec<ContactRecord>,
        invalid: usize,
        over_limit: usize,
    ) -> Result<ImportSummary> {
        self.import_records(records, invalid, over_limit).await
    }

    /// Adds ready records to the address book, leaving alone any whose
    /// e-mail address is already saved or that repeat inside the batch.
    pub(crate) async fn import_records(
        &self,
        records: Vec<ContactRecord>,
        invalid: usize,
        over_limit: usize,
    ) -> Result<ImportSummary> {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let mut summary = self
            .db
            .write(move |conn| {
                let tx = conn.transaction()?;
                let mut summary = ImportSummary::default();
                let mut seen = std::collections::HashSet::new();
                for record in records {
                    let email = record.email.trim().to_lowercase();
                    if !seen.insert(email.clone()) || repo::contacts::is_saved_email(&tx, &email)? {
                        summary.skipped += 1;
                        continue;
                    }
                    repo::contacts::save_record(&tx, &record, now_ms)?;
                    summary.added += 1;
                }
                tx.commit()?;
                Ok(summary)
            })
            .await?;
        summary.invalid = invalid;
        summary.over_limit = over_limit;
        if summary.added > 0 {
            self.bus.emit(CoreEvent::ContactsUpdated { account_id: 0 });
        }
        Ok(summary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(name: &str, email: &str) -> ContactRecord {
        ContactRecord {
            name: name.into(),
            email: email.into(),
            ..blank_record()
        }
    }

    #[test]
    fn a_file_without_an_extension_is_known_by_what_it_holds() {
        assert_eq!(
            ContactFormat::guess("aliases", ""),
            Some(ContactFormat::Mutt)
        );
        assert_eq!(
            ContactFormat::guess("a.vcf", ""),
            Some(ContactFormat::VCard)
        );
        assert_eq!(
            ContactFormat::guess(".muttrc", "set x=y\nalias bob Bob <b@example.org>\n"),
            Some(ContactFormat::Mutt)
        );
        assert_eq!(
            ContactFormat::guess(".addressbook", ""),
            Some(ContactFormat::Pine)
        );
        let abook =
            "# abook addressbook file\n\n[format]\nprogram=abook\n\n[0]\nname=A\nemail=a@b.c\n";
        assert_eq!(
            ContactFormat::guess("addressbook", abook),
            Some(ContactFormat::Abook)
        );
        assert_eq!(
            ContactFormat::guess("addressbook", "nick\tFull Name\ta@b.c\n"),
            Some(ContactFormat::Pine)
        );
        assert_eq!(
            ContactFormat::guess("my-contacts", abook),
            Some(ContactFormat::Abook)
        );
        assert_eq!(ContactFormat::guess("notes", "aliasing is fun\n"), None);
        assert_eq!(ContactFormat::guess("notes", ""), None);
    }

    #[test]
    fn a_file_name_picks_the_format() {
        assert_eq!(
            ContactFormat::from_file_name("a.VCF"),
            Some(ContactFormat::VCard)
        );
        assert_eq!(
            ContactFormat::from_file_name("x.csv"),
            Some(ContactFormat::Csv)
        );
        assert_eq!(ContactFormat::from_file_name("x.txt"), None);
        assert_eq!(ContactFormat::from_file_name("csv"), None);
    }

    #[test]
    fn csv_round_trips_commas_quotes_line_breaks_and_unicode() {
        let mut ada = record("Lovelace, \"Ada\"", "ada@example.com");
        ada.phone = "+44 1".into();
        ada.notes = "line one\nline two, with comma".into();
        ada.company = "Ünïcode Ltd".into();
        let csv = to_csv(&[ada.clone(), record("Bob", "bob@example.com")]);
        let (back, invalid, over) = from_csv(&csv).unwrap();
        assert_eq!((invalid, over), (0, 0));
        assert_eq!(back.len(), 2);
        assert_eq!(back[0].name, ada.name);
        assert_eq!(back[0].phone, ada.phone);
        assert_eq!(back[0].notes, ada.notes);
        assert_eq!(back[0].company, ada.company);
        assert_eq!(back[1].email, "bob@example.com");
    }

    #[test]
    fn extra_addresses_phones_and_places_survive_a_csv_round_trip() {
        let mut ann = record("Ann", "ann@example.com");
        ann.extras.emails = vec!["ann@work.example".into(), "a.b@home.example".into()];
        ann.extras.phones = vec!["+1 555 0100".into(), "+1 555, 0101".into()];
        ann.extras.addresses = vec!["1 Main St; Springfield".into()];
        let csv = to_csv(&[ann.clone()]);
        let (back, invalid, _) = from_csv(&csv).unwrap();
        assert_eq!(invalid, 0);
        assert_eq!(back[0].extras.emails, ann.extras.emails);
        assert_eq!(back[0].extras.phones, ann.extras.phones);
        // A `;` inside a value cannot be kept in a list cell.
        assert_eq!(back[0].extras.addresses, ["1 Main St Springfield"]);
        // Google's numbered columns fill the same lists; bad addresses and
        // repeats are left out.
        let google = "Name,E-mail 1 - Value,E-mail 2 - Value,E-mail 3 - Value,Phone 2 - Value\r\nBo,bo@example.com,not-an-address,bo@example.com,+1 555 0199\r\n";
        let (back, _, _) = from_csv(google).unwrap();
        assert_eq!(back[0].email, "bo@example.com");
        assert_eq!(back[0].extras.emails, ["bo@example.com"]);
        assert_eq!(back[0].extras.phones, ["+1 555 0199"]);
    }

    #[test]
    fn spreadsheet_formulas_are_guarded_on_export_and_unguarded_on_import() {
        let mut evil = record("=HYPERLINK(\"http://x\")", "eve@example.com");
        evil.notes = "+1 555".into();
        let csv = to_csv(&[evil.clone()]);
        assert!(csv.contains("'=HYPERLINK"), "{csv}");
        assert!(csv.contains(",'+1 555"), "{csv}");
        let (back, ..) = from_csv(&csv).unwrap();
        assert_eq!(back[0].name, evil.name);
        assert_eq!(back[0].notes, "+1 555");
        // A plain apostrophe is not touched.
        assert_eq!(clean_cell("'quoted'"), "'quoted'");
    }

    #[test]
    fn other_programs_headers_and_separators_are_understood() {
        let google = "First Name,Last Name,E-mail 1 - Value,Phone 1 - Value,Organization Name\r\nAda,Lovelace,ada@example.com,123,Analytical\r\n";
        let (records, invalid, _) = from_csv(google).unwrap();
        assert_eq!(invalid, 0);
        assert_eq!(records[0].name, "Ada Lovelace");
        assert_eq!(records[0].email, "ada@example.com");
        assert_eq!(records[0].company, "Analytical");
        let outlook = "\u{feff}First Name;Last Name;Email Address;Mobile Phone\r\nAda;Lovelace;ada@example.com;123\r\n";
        let (records, invalid, _) = from_csv(outlook).unwrap();
        assert_eq!(invalid, 0);
        assert_eq!(records[0].name, "Ada Lovelace");
        assert_eq!(records[0].phone, "123");
    }

    #[test]
    fn rows_without_a_usable_address_are_counted_and_a_file_without_an_email_column_is_refused() {
        let csv = "Name,Email\r\nA,a@example.com\r\nB,not-an-address\r\nC,\r\nD,d@@example.com\r\nE,e@example.com\r\n";
        let (records, invalid, _) = from_csv(csv).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(invalid, 3);
        assert!(from_csv("Name,Phone\r\nA,1\r\n").is_err());
        assert!(from_csv("").is_err());
    }

    #[test]
    fn the_limit_stops_a_huge_file() {
        let mut csv = String::from("Email\r\n");
        for i in 0..MAX_IMPORT + 7 {
            csv.push_str(&format!("p{i}@example.com\r\n"));
        }
        let (records, invalid, over) = from_csv(&csv).unwrap();
        assert_eq!((records.len(), invalid, over), (MAX_IMPORT, 0, 7));
    }

    #[test]
    fn bidirectional_and_control_characters_are_removed_from_cells() {
        let csv = "Name,Email\r\nEve\u{202e}x\u{0}y,eve@example.com\r\n";
        let (records, ..) = from_csv(csv).unwrap();
        assert_eq!(records[0].name, "Evexy");
    }

    #[test]
    fn vcards_round_trip_and_bad_cards_are_counted() {
        let mut ada = record("Ada Lovelace", "ada@example.com");
        ada.phone = "+44 1".into();
        ada.company = "Analytical".into();
        let file = to_vcards(&[ada.clone(), record("Bob", "bob@example.com")]);
        assert_eq!(file.matches("BEGIN:VCARD").count(), 2);
        let (back, invalid, over) = from_vcards(&file);
        assert_eq!((back.len(), invalid, over), (2, 0, 0));
        assert_eq!(back[0].name, "Ada Lovelace");
        assert_eq!(back[0].phone, "+44 1");
        assert_eq!(back[0].company, "Analytical");

        let mixed = format!(
            "{file}BEGIN:VCARD\r\nVERSION:3.0\r\nFN:No Address\r\nEND:VCARD\r\nnoise\r\nBEGIN:VCARD\r\nVERSION:3.0\r\nFN:Never closed\r\nEMAIL:x@example.com\r\n"
        );
        let (back, invalid, _) = from_vcards(&mixed);
        assert_eq!(back.len(), 2);
        assert_eq!(
            invalid, 1,
            "the card without an address; the unclosed one is not a card"
        );
    }
}
