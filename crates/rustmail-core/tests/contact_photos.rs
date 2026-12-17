//! A vCard export carries the contacts' pictures, and importing it again
//! brings them back.

use rustmail_core::{
    Core,
    config::Paths,
    contacts_io::ContactFormat,
    models::{ContactExtras, ContactRecord},
};

const PNG: [u8; 70] = [
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0,
    0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 218, 99, 100, 96, 248, 95, 15, 0, 2,
    135, 1, 128, 235, 71, 186, 146, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

#[tokio::test]
async fn a_picture_survives_a_vcard_export_and_import() {
    let temp = tempfile::tempdir().unwrap();
    let core = Core::start(Paths::for_tests(&temp.path().join("one")))
        .await
        .unwrap();
    let ann = ContactRecord {
        id: 0,
        name: "Ann".into(),
        email: "ann@example.org".into(),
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
        extras: ContactExtras::default(),
        has_photo: false,
    };
    let saved = core.save_contact(ann).await.unwrap();
    core.set_contact_photo(saved.id, Some(PNG.to_vec()))
        .await
        .unwrap();
    let vcf = core.export_contacts(ContactFormat::VCard).await.unwrap();
    assert!(vcf.contains("PHOTO"), "{vcf}");

    let other = Core::start(Paths::for_tests(&temp.path().join("two")))
        .await
        .unwrap();
    let summary = other
        .import_contacts(vcf, ContactFormat::VCard)
        .await
        .unwrap();
    assert_eq!(summary.added, 1);
    let page = other
        .list_contact_record_page(String::new(), None, false, false, None, 10)
        .await
        .unwrap();
    let id = page.records[0].id;
    assert_eq!(
        other.contact_photo(id).await.unwrap().as_deref(),
        Some(&PNG[..])
    );
}
