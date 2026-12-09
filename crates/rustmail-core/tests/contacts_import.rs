use rustmail_core::{
    Core,
    config::Paths,
    contacts_io::{ContactFormat, ImportSummary},
};

async fn core() -> (tempfile::TempDir, Core) {
    let temp = tempfile::tempdir().unwrap();
    let core = Core::start(Paths::for_tests(temp.path())).await.unwrap();
    (temp, core)
}

#[tokio::test]
async fn contacts_import_skip_what_is_saved_and_export_what_the_book_holds() {
    let (_temp, core) = core().await;
    let csv = "Name,Email,Phone\r\nAda Lovelace,ada@example.com,123\r\nBob,bob@example.com,456\r\nNobody,not-an-address,1\r\nAda again,ADA@example.com,999\r\n";
    let summary = core
        .import_contacts(csv.into(), ContactFormat::Csv)
        .await
        .unwrap();
    assert_eq!(
        summary,
        ImportSummary {
            added: 2,
            skipped: 1,
            invalid: 1,
            over_limit: 0
        }
    );

    // Importing the same file again adds nothing and changes nothing.
    let again = core
        .import_contacts(csv.into(), ContactFormat::Csv)
        .await
        .unwrap();
    assert_eq!((again.added, again.skipped), (0, 3));
    let records = core.list_contact_records(String::new(), 100).await.unwrap();
    assert_eq!(records.len(), 2);
    let ada = records
        .iter()
        .find(|r| r.email == "ada@example.com")
        .unwrap();
    assert_eq!(
        ada.phone, "123",
        "the first row wins and a repeat does not overwrite"
    );

    // A contact edited by hand is not overwritten by a later import.
    let mut edited = ada.clone();
    edited.phone = "edited".into();
    core.save_contact(edited).await.unwrap();
    core.import_contacts(csv.into(), ContactFormat::Csv)
        .await
        .unwrap();
    let records = core.list_contact_records(String::new(), 100).await.unwrap();
    assert_eq!(
        records
            .iter()
            .find(|r| r.email == "ada@example.com")
            .unwrap()
            .phone,
        "edited"
    );

    // Both formats export everything saved, and a vCard export imports back
    // into an empty address book.
    let csv_out = core.export_contacts(ContactFormat::Csv).await.unwrap();
    assert!(csv_out.starts_with("Name,Email,"));
    assert!(csv_out.contains("bob@example.com"));
    let vcf = core.export_contacts(ContactFormat::VCard).await.unwrap();
    assert_eq!(vcf.matches("BEGIN:VCARD").count(), 2);

    let (_other_temp, other) = self::core().await;
    let summary = other
        .import_contacts(vcf, ContactFormat::VCard)
        .await
        .unwrap();
    assert_eq!((summary.added, summary.invalid), (2, 0));
    let names: Vec<String> = other
        .list_contact_records(String::new(), 100)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.name)
        .collect();
    assert!(names.contains(&"Ada Lovelace".to_owned()), "{names:?}");
}

#[tokio::test]
async fn an_oversized_or_headerless_file_is_refused_without_touching_the_book() {
    let (_temp, core) = core().await;
    assert!(
        core.import_contacts("x".repeat(11 * 1024 * 1024), ContactFormat::Csv)
            .await
            .is_err()
    );
    assert!(
        core.import_contacts("Name,Phone\r\nA,1\r\n".into(), ContactFormat::Csv)
            .await
            .is_err()
    );
    assert!(
        core.list_contact_records(String::new(), 10)
            .await
            .unwrap()
            .is_empty()
    );
}
