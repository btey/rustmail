//! The mapping between an ActiveSync contact (`Contacts`, `Contacts2` and
//! `AirSyncBase:Body` elements of a `Sync` item) and Rustmail's
//! [`ContactRecord`].
//!
//! Reading takes the first e-mail address as the key, like the Microsoft 365
//! and CardDAV contacts: a contact without one is remembered but not shown.
//! Writing sends only the groups of fields that changed since the copy last
//! stored (`diff_fields`), so what Rustmail does not manage (fax numbers,
//! children, a structured address) is never touched on the server. The
//! element names and their order follow MS-ASCNTC.
//!
//! Limits, kept in one place:
//! - a server's `Change` is read as the whole contact (what Exchange and
//!   Z-Push send); a server that sends only the changed elements would blank
//!   the other fields here;
//! - of the phone numbers only mobile, two business and two home numbers are
//!   read and written; fax, car, pager, radio and assistant numbers stay on
//!   the server untouched;
//! - a postal address is one text line here: it is read as "street, city,
//!   state, postal code, country" and written back into the street element
//!   with the other parts emptied (lossy, like Microsoft 365);
//! - a picture over 48 KiB is not sent (the protocol's own limit for a client).

use super::wbxml::Node;
use crate::models::{ContactExtras, ContactRecord, MAX_CONTACT_PHOTO_BYTES};
use base64::Engine;

/// Largest picture a client may send (MS-ASCNTC).
pub(crate) const MAX_SENT_PHOTO_BYTES: usize = 48 * 1024;
/// Longest picture text read from a server (base64 of the 512 KiB limit).
const MAX_PHOTO_TEXT: usize = MAX_CONTACT_PHOTO_BYTES / 3 * 4 + 1024;
/// Longest text taken from any one element.
const MAX_FIELD: usize = 16 * 1024;
const MAX_NOTES: usize = 256 * 1024;

const ADDRESS_PARTS: [&str; 5] = ["Street", "City", "State", "PostalCode", "Country"];
const ADDRESS_PREFIX: [&str; 3] = ["Business", "Home", "Other"];

/// What a server's contact item says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct EasContact {
    pub first: String,
    pub middle: String,
    pub last: String,
    pub file_as: String,
    /// `Email1Address` to `Email3Address`, empty slots skipped.
    pub emails: Vec<String>,
    pub mobile: String,
    pub business: Vec<String>,
    pub home: Vec<String>,
    /// Business, home and other address as one line (empty when absent).
    pub addresses: [String; 3],
    pub company: String,
    pub job_title: String,
    pub website: String,
    /// `YYYY-MM-DD` or empty.
    pub birthday: String,
    pub notes: String,
    pub categories: Vec<String>,
    pub photo: Option<Vec<u8>>,
}

fn clip(text: &str, max: usize) -> String {
    text.trim().chars().take(max).collect()
}

/// The address of `"Name" <name@host>`, `Name <name@host>` or `name@host`.
pub(crate) fn email_address(value: &str) -> Option<String> {
    let value = value.trim();
    let candidate = match (value.rfind('<'), value.rfind('>')) {
        (Some(open), Some(close)) if open < close => value[open + 1..close].trim(),
        _ => value,
    };
    (candidate.contains('@') && !candidate.contains(char::is_whitespace) && candidate.len() <= 320)
        .then(|| candidate.to_owned())
}

impl EasContact {
    /// Read the `ApplicationData` of an `Add` or a `Change`.
    pub(crate) fn from_node(data: &Node) -> Self {
        let text = |namespace: &str, name: &str| {
            data.child_text(namespace, name)
                .map(|value| clip(value, MAX_FIELD))
                .unwrap_or_default()
        };
        let mut contact = Self {
            first: text("Contacts", "FirstName"),
            middle: text("Contacts", "MiddleName"),
            last: text("Contacts", "LastName"),
            file_as: text("Contacts", "FileAs"),
            mobile: text("Contacts", "MobilePhoneNumber"),
            company: text("Contacts", "CompanyName"),
            job_title: text("Contacts", "JobTitle"),
            website: text("Contacts", "WebPage"),
            ..Self::default()
        };
        for slot in ["Email1Address", "Email2Address", "Email3Address"] {
            if let Some(address) = data
                .child_text("Contacts", slot)
                .and_then(email_address)
                .filter(|address| {
                    !contact
                        .emails
                        .iter()
                        .any(|known| known.eq_ignore_ascii_case(address))
                })
            {
                contact.emails.push(address);
            }
        }
        for name in ["BusinessPhoneNumber", "Business2PhoneNumber"] {
            let value = text("Contacts", name);
            if !value.is_empty() {
                contact.business.push(value);
            }
        }
        for name in ["HomePhoneNumber", "Home2PhoneNumber"] {
            let value = text("Contacts", name);
            if !value.is_empty() {
                contact.home.push(value);
            }
        }
        for (index, prefix) in ADDRESS_PREFIX.iter().enumerate() {
            let parts: Vec<String> = ADDRESS_PARTS
                .iter()
                .map(|part| text("Contacts", &format!("{prefix}Address{part}")))
                .filter(|part| !part.is_empty())
                .collect();
            contact.addresses[index] = parts.join(", ");
        }
        let birthday = text("Contacts", "Birthday");
        contact.birthday = birthday
            .split('T')
            .next()
            .filter(|date| date.len() == 10 && date.as_bytes()[4] == b'-')
            .unwrap_or_default()
            .to_owned();
        contact.notes = data
            .child("AirSyncBase", "Body")
            .and_then(|body| body.child_text("AirSyncBase", "Data"))
            .map(|body| body.trim().chars().take(MAX_NOTES).collect())
            .unwrap_or_default();
        if let Some(categories) = data.child("Contacts", "Categories") {
            contact.categories = categories
                .children_named("Contacts", "Category")
                .filter_map(Node::text_value)
                .map(|category| clip(category, 128))
                .filter(|category| !category.is_empty())
                .take(64)
                .collect();
        }
        contact.photo = data
            .child_text("Contacts", "Picture")
            .and_then(decode_photo);
        contact
    }

    /// The display name: first, middle and last name, else `FileAs`, else the
    /// company, else the address.
    fn display_name(&self, email: &str) -> String {
        let full = [&self.first, &self.middle, &self.last]
            .iter()
            .filter(|part| !part.is_empty())
            .map(|part| part.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        [full, self.file_as.clone(), self.company.clone()]
            .into_iter()
            .find(|name| !name.is_empty())
            .unwrap_or_else(|| email.to_owned())
    }

    /// The contact as Rustmail keeps it; `None` without an e-mail address.
    pub(crate) fn into_record(self) -> Option<ContactRecord> {
        let email = self.emails.first()?.to_lowercase();
        let name = self.display_name(&email);
        let mut extras = ContactExtras {
            emails: self.emails.iter().skip(1).cloned().collect(),
            ..ContactExtras::default()
        };
        let mut phones: Vec<String> = Vec::new();
        let mut add_phone = |number: &str, kind: &str, extras: &mut ContactExtras| {
            if !number.is_empty() && !phones.iter().any(|known| known == number) {
                phones.push(number.to_owned());
                extras.set_phone_kind(number, kind);
            }
        };
        add_phone(&self.mobile, "mobile", &mut extras);
        for number in &self.business {
            add_phone(number, "work", &mut extras);
        }
        for number in &self.home {
            add_phone(number, "home", &mut extras);
        }
        let phone = if phones.is_empty() {
            String::new()
        } else {
            phones.remove(0)
        };
        extras.phones = phones;
        let mut addresses: Vec<String> = Vec::new();
        for (index, kind) in ["work", "home", "other"].into_iter().enumerate() {
            let address = &self.addresses[index];
            if !address.is_empty() && !addresses.contains(address) {
                addresses.push(address.clone());
                extras.set_address_kind(address, kind);
            }
        }
        let postal_address = if addresses.is_empty() {
            String::new()
        } else {
            addresses.remove(0)
        };
        extras.addresses = addresses;
        extras.photo = self.photo.clone();
        let has_photo = extras.photo.is_some();
        Some(ContactRecord {
            id: 0,
            name,
            email: email.clone(),
            phone,
            company: self.company,
            job_title: self.job_title,
            website: self.website,
            birthday: self.birthday,
            postal_address,
            notes: self.notes,
            tags: self.categories.join(", "),
            is_favorite: false,
            interactions: 0,
            last_interacted: None,
            account_ids: Vec::new(),
            is_managed: true,
            extras: extras.cleaned(&email),
            has_photo,
        })
    }
}

fn decode_photo(text: &str) -> Option<Vec<u8>> {
    if text.len() > MAX_PHOTO_TEXT {
        return None;
    }
    let compact: String = text.split_whitespace().collect();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(compact)
        .ok()?;
    (!bytes.is_empty() && bytes.len() <= MAX_CONTACT_PHOTO_BYTES).then_some(bytes)
}

// ---------------------------------------------------------------- writing

/// Where each value of a record goes on the server.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Slots {
    emails: [String; 3],
    mobile: String,
    business: [String; 2],
    home: [String; 2],
    /// Business, home, other.
    addresses: [String; 3],
}

fn first_free(slots: &mut [String], value: &str) -> bool {
    match slots.iter_mut().find(|slot| slot.is_empty()) {
        Some(slot) => {
            *slot = value.to_owned();
            true
        }
        None => false,
    }
}

/// Place a record's values: each phone number and address by its kind, the
/// rest in the first free place (the order Microsoft 365 uses).
fn slots_of(record: &ContactRecord) -> Slots {
    let mut slots = Slots::default();
    for (slot, email) in slots
        .emails
        .iter_mut()
        .zip(std::iter::once(&record.email).chain(&record.extras.emails))
    {
        slot.clone_from(email);
    }
    let numbers: Vec<&String> = std::iter::once(&record.phone)
        .filter(|phone| !phone.trim().is_empty())
        .chain(&record.extras.phones)
        .collect();
    let mut unplaced: Vec<&String> = Vec::new();
    for number in numbers {
        let placed = match record.extras.phone_kind(number) {
            Some("mobile") if slots.mobile.is_empty() => {
                slots.mobile.clone_from(number);
                true
            }
            Some("work") => first_free(&mut slots.business, number),
            Some("home") => first_free(&mut slots.home, number),
            _ => false,
        };
        if !placed {
            unplaced.push(number);
        }
    }
    for number in unplaced {
        if slots.mobile.is_empty() {
            slots.mobile.clone_from(number);
        } else if !first_free(&mut slots.business, number) {
            first_free(&mut slots.home, number);
        }
    }
    let mut loose: Vec<&String> = Vec::new();
    for address in std::iter::once(&record.postal_address)
        .filter(|address| !address.trim().is_empty())
        .chain(&record.extras.addresses)
    {
        let index = match record.extras.address_kind(address) {
            Some("work") => Some(0),
            Some("home") => Some(1),
            Some("other") => Some(2),
            _ => None,
        };
        match index {
            Some(index) if slots.addresses[index].is_empty() => {
                slots.addresses[index].clone_from(address);
            }
            _ => loose.push(address),
        }
    }
    for address in loose {
        first_free(&mut slots.addresses, address);
    }
    slots
}

/// Which groups of a record differ from the stored copy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Changed {
    pub name: bool,
    pub emails: bool,
    pub phones: bool,
    pub addresses: bool,
    pub company: bool,
    pub job_title: bool,
    pub website: bool,
    pub birthday: bool,
    pub notes: bool,
    pub categories: bool,
    pub photo: bool,
}

impl Changed {
    pub(crate) const ALL: Self = Self {
        name: true,
        emails: true,
        phones: true,
        addresses: true,
        company: true,
        job_title: true,
        website: true,
        birthday: true,
        notes: true,
        categories: true,
        photo: true,
    };

    /// What changed from `base` (the copy stored at the last sync) to `now`;
    /// everything when there is no base.
    pub(crate) fn between(base: Option<&ContactRecord>, now: &ContactRecord) -> Self {
        let Some(base) = base else {
            return Self::ALL;
        };
        let (before, after) = (slots_of(base), slots_of(now));
        Self {
            name: base.name != now.name,
            emails: before.emails != after.emails,
            phones: (before.mobile.as_str(), &before.business, &before.home)
                != (after.mobile.as_str(), &after.business, &after.home),
            addresses: before.addresses != after.addresses,
            company: base.company != now.company,
            job_title: base.job_title != now.job_title,
            website: base.website != now.website,
            birthday: base.birthday != now.birthday,
            notes: base.notes != now.notes,
            categories: base.tags != now.tags,
            photo: base.extras.photo != now.extras.photo,
        }
    }

    pub(crate) fn any(self) -> bool {
        self != Self::default()
    }
}

fn field(name: &str, value: &str) -> Node {
    if value.is_empty() {
        // An empty element clears the field on the server.
        Node::el("Contacts", name)
    } else {
        Node::text("Contacts", name, value)
    }
}

/// First and last name from a display name: everything before the last
/// word is the first name.
fn split_name(name: &str) -> (String, String) {
    let name = name.trim();
    match name.rsplit_once(char::is_whitespace) {
        Some((first, last)) => (first.trim().to_owned(), last.trim().to_owned()),
        None => (String::new(), name.to_owned()),
    }
}

/// The `ApplicationData` for `record`, with the groups in `changed` only.
/// The element order follows the schema (names, phones, addresses, other
/// fields) because some servers insist on it.
pub(crate) fn application_data(record: &ContactRecord, changed: Changed) -> Node {
    let slots = slots_of(record);
    let mut data = Node::el("AirSync", "ApplicationData");
    if changed.name {
        let (first, last) = split_name(&record.name);
        data.push(field("FileAs", &record.name));
        data.push(field("FirstName", &first));
        data.push(field("LastName", &last));
        data.push(field("MiddleName", ""));
    }
    if changed.phones {
        data.push(field("BusinessPhoneNumber", &slots.business[0]));
        data.push(field("Business2PhoneNumber", &slots.business[1]));
        data.push(field("HomePhoneNumber", &slots.home[0]));
        data.push(field("Home2PhoneNumber", &slots.home[1]));
        data.push(field("MobilePhoneNumber", &slots.mobile));
    }
    if changed.addresses {
        for (index, prefix) in ADDRESS_PREFIX.iter().enumerate() {
            for (part_index, part) in ADDRESS_PARTS.iter().enumerate() {
                let value = if part_index == 0 {
                    slots.addresses[index].as_str()
                } else {
                    ""
                };
                data.push(field(&format!("{prefix}Address{part}"), value));
            }
        }
    }
    if changed.company {
        data.push(field("CompanyName", &record.company));
    }
    if changed.emails {
        for (name, value) in ["Email1Address", "Email2Address", "Email3Address"]
            .into_iter()
            .zip(&slots.emails)
        {
            data.push(field(name, value));
        }
    }
    if changed.job_title {
        data.push(field("JobTitle", &record.job_title));
    }
    if changed.website {
        data.push(field("WebPage", &record.website));
    }
    if changed.birthday {
        let birthday = if record.birthday.len() == 10 {
            format!("{}T00:00:00.000Z", record.birthday)
        } else {
            String::new()
        };
        data.push(field("Birthday", &birthday));
    }
    if changed.categories {
        let mut categories = Node::el("Contacts", "Categories");
        for category in record
            .tags
            .split(',')
            .map(str::trim)
            .filter(|category| !category.is_empty())
            .take(64)
        {
            categories.push(Node::text("Contacts", "Category", category));
        }
        data.push(categories);
    }
    if changed.photo {
        match record.extras.photo.as_deref() {
            Some(bytes) if bytes.len() <= MAX_SENT_PHOTO_BYTES => data.push(Node::text(
                "Contacts",
                "Picture",
                base64::engine::general_purpose::STANDARD.encode(bytes),
            )),
            // Too big to send: the server keeps its own picture.
            Some(_) => {}
            None => data.push(field("Picture", "")),
        }
    }
    if changed.notes {
        data.push(
            Node::el("AirSyncBase", "Body")
                .with(Node::text("AirSyncBase", "Type", "1"))
                .with(Node::text("AirSyncBase", "Data", record.notes.clone())),
        );
    }
    data
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> ContactRecord {
        let mut extras = ContactExtras {
            emails: vec!["ann@home.example".into()],
            phones: vec!["555 0102".into(), "555 0103".into()],
            ..ContactExtras::default()
        };
        extras.set_phone_kind("555 0101", "mobile");
        extras.set_phone_kind("555 0102", "work");
        extras.set_phone_kind("555 0103", "home");
        extras.set_address_kind("1 Main St, Town", "home");
        ContactRecord {
            id: 0,
            name: "Ann Lee".into(),
            email: "ann@example.org".into(),
            phone: "555 0101".into(),
            company: "Acme".into(),
            job_title: "Engineer".into(),
            website: "https://acme.example".into(),
            birthday: "1990-04-12".into(),
            postal_address: "1 Main St, Town".into(),
            notes: "Likes tea".into(),
            tags: "friends, work".into(),
            is_favorite: false,
            interactions: 0,
            last_interacted: None,
            account_ids: Vec::new(),
            is_managed: true,
            extras,
            has_photo: false,
        }
    }

    /// The `ApplicationData` a server would send for `record`.
    fn as_server_sends(record: &ContactRecord) -> Node {
        application_data(record, Changed::ALL)
    }

    #[test]
    fn a_record_survives_a_write_and_read() {
        let record = sample();
        let back = EasContact::from_node(&as_server_sends(&record))
            .into_record()
            .unwrap();
        assert_eq!(back.email, "ann@example.org");
        assert_eq!(back.name, "Ann Lee");
        assert_eq!(back.company, "Acme");
        assert_eq!(back.birthday, "1990-04-12");
        assert_eq!(back.notes, "Likes tea");
        assert_eq!(back.tags, "friends, work");
        assert_eq!(back.extras.emails, vec!["ann@home.example".to_owned()]);
        assert_eq!(back.postal_address, "1 Main St, Town");
        assert_eq!(back.extras.address_kind("1 Main St, Town"), Some("home"));
        let mut numbers = vec![back.phone.clone()];
        numbers.extend(back.extras.phones.clone());
        numbers.sort();
        assert_eq!(numbers, ["555 0101", "555 0102", "555 0103"]);
        assert_eq!(back.extras.phone_kind("555 0101"), Some("mobile"));
        assert_eq!(back.extras.phone_kind("555 0102"), Some("work"));
        assert_eq!(back.extras.phone_kind("555 0103"), Some("home"));
    }

    #[test]
    fn e_mail_values_may_carry_a_display_name_and_a_contact_needs_one() {
        assert_eq!(
            email_address("\"Lee, Ann\" <Ann@Example.org>").as_deref(),
            Some("Ann@Example.org")
        );
        assert_eq!(email_address("not an address"), None);
        let data = Node::el("AirSync", "ApplicationData")
            .with(Node::text("Contacts", "FirstName", "Ann"))
            .with(Node::text("Contacts", "Email1Address", "nobody"));
        assert!(EasContact::from_node(&data).into_record().is_none());
    }

    #[test]
    fn only_the_changed_groups_are_written() {
        let base = sample();
        let mut now = base.clone();
        now.company = "Globex".into();
        let changed = Changed::between(Some(&base), &now);
        assert!(changed.company && !changed.name && !changed.phones && !changed.emails);
        let data = application_data(&now, changed);
        assert_eq!(data.children.len(), 1);
        assert_eq!(data.child_text("Contacts", "CompanyName"), Some("Globex"));
        assert!(!Changed::between(Some(&base), &base).any());
        assert_eq!(Changed::between(None, &now), Changed::ALL);
    }

    #[test]
    fn clearing_a_field_sends_an_empty_element() {
        let base = sample();
        let mut now = base.clone();
        now.job_title.clear();
        let data = application_data(&now, Changed::between(Some(&base), &now));
        let element = data.child("Contacts", "JobTitle").unwrap();
        assert!(element.text_value().is_none() && element.children.is_empty());
    }

    #[test]
    fn pictures_are_read_bounded_and_only_small_ones_are_sent() {
        let bytes = vec![7u8; 1000];
        let text = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let data = Node::el("AirSync", "ApplicationData")
            .with(Node::text("Contacts", "Email1Address", "a@b.example"))
            .with(Node::text("Contacts", "Picture", format!("{}\r\n", text)));
        let record = EasContact::from_node(&data).into_record().unwrap();
        assert_eq!(record.extras.photo.as_deref(), Some(bytes.as_slice()));
        assert!(record.has_photo);
        assert!(decode_photo("!!not base64!!").is_none());
        let huge = "A".repeat(MAX_PHOTO_TEXT + 1);
        assert!(decode_photo(&huge).is_none());
        let mut big = sample();
        big.extras.photo = Some(vec![1u8; MAX_SENT_PHOTO_BYTES + 1]);
        let data = application_data(
            &big,
            Changed {
                photo: true,
                ..Changed::default()
            },
        );
        assert!(data.children.is_empty());
    }

    #[test]
    fn a_name_is_split_at_its_last_word() {
        assert_eq!(
            split_name("Ann Marie Lee"),
            ("Ann Marie".into(), "Lee".into())
        );
        assert_eq!(split_name("Lee"), (String::new(), "Lee".into()));
    }

    #[test]
    fn without_a_name_the_company_or_the_address_names_the_contact() {
        let data = Node::el("AirSync", "ApplicationData")
            .with(Node::text("Contacts", "CompanyName", "Acme"))
            .with(Node::text("Contacts", "Email1Address", "info@acme.example"));
        assert_eq!(
            EasContact::from_node(&data).into_record().unwrap().name,
            "Acme"
        );
        let data = Node::el("AirSync", "ApplicationData").with(Node::text(
            "Contacts",
            "Email1Address",
            "x@y.example",
        ));
        assert_eq!(
            EasContact::from_node(&data).into_record().unwrap().name,
            "x@y.example"
        );
    }
}
