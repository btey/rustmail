//! Importing filter rules from a Thunderbird or Claws Mail file.

use rustmail_core::{Core, config::Paths};
use std::path::Path;

async fn start(temp: &Path) -> Core {
    Core::start(Paths::for_tests(&temp.join("profile")))
        .await
        .unwrap()
}

const CLAWS: &str = "[filtering]\n\
enabled rulename \"Lists\" header \"List-Id\" matchcase \"rust\" move \"#mh/Mailbox/Lists\"\n\
enabled rulename \"Delete\" from matchcase \"x\" delete\n";

const THUNDERBIRD: &str = "version=\"9\"\nname=\"Bills\"\nenabled=\"yes\"\ntype=\"17\"\naction=\"Mark read\"\ncondition=\"AND (subject,contains,bill)\"\n";

#[tokio::test]
async fn a_claws_or_thunderbird_file_adds_its_rules_once() {
    let temp = tempfile::tempdir().unwrap();
    let core = start(temp.path()).await;
    let claws = temp.path().join("matcherrc");
    std::fs::write(&claws, CLAWS).unwrap();
    let (added, left_out, source) = core.import_filter_file(claws.clone()).await.unwrap();
    assert_eq!((added, source), (1, "Claws Mail"));
    assert_eq!(left_out.len(), 1, "{left_out:?}");
    // Again: nothing new.
    let (added, ..) = core.import_filter_file(claws).await.unwrap();
    assert_eq!(added, 0);

    let thunderbird = temp.path().join("msgFilterRules.dat");
    std::fs::write(&thunderbird, THUNDERBIRD).unwrap();
    let (added, _, source) = core.import_filter_file(thunderbird).await.unwrap();
    assert_eq!((added, source), (1, "Thunderbird"));
    let names: Vec<String> = core
        .get_settings()
        .await
        .unwrap()
        .filter_rules
        .into_iter()
        .map(|rule| rule.name)
        .collect();
    assert_eq!(names, ["Lists", "Bills"]);

    // Anything else is refused, and so is a folder.
    let other = temp.path().join("notes.txt");
    std::fs::write(&other, "hello").unwrap();
    assert!(core.import_filter_file(other).await.is_err());
    assert!(
        core.import_filter_file(temp.path().to_path_buf())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn claws_actions_are_added_once_and_a_claws_address_book_becomes_contacts() {
    use rustmail_core::contacts_io::ContactFormat;
    let temp = tempfile::tempdir().unwrap();
    let core = start(temp.path()).await;
    let file = temp.path().join("actionsrc");
    std::fs::write(&file, "Open in Gimp: gimp %f\nFilter: |sed s/a/b/\n").unwrap();
    let (added, left_out) = core.import_claws_actions(file.clone()).await.unwrap();
    assert_eq!((added, left_out.len()), (1, 1));
    let (added, _) = core.import_claws_actions(file).await.unwrap();
    assert_eq!(added, 0);
    let actions = core.get_settings().await.unwrap().message_actions;
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].command, "gimp %f");

    let book = "<address-book name=\"P\"><person uid=\"1\" cn=\"Ann\"><address-list><address email=\"ann@example.org\"/></address-list></person></address-book>";
    assert_eq!(
        ContactFormat::from_file_name("addrbook-000001.xml"),
        Some(ContactFormat::ClawsXml)
    );
    let summary = core
        .import_contacts(book.to_owned(), ContactFormat::ClawsXml)
        .await
        .unwrap();
    assert_eq!(summary.added, 1);
    let again = core
        .import_contacts(book.to_owned(), ContactFormat::ClawsXml)
        .await
        .unwrap();
    assert_eq!((again.added, again.skipped), (0, 1));
    assert!(core.export_contacts(ContactFormat::ClawsXml).await.is_err());
}

#[tokio::test]
async fn a_thunderbird_tag_rule_makes_its_label() {
    let temp = tempfile::tempdir().unwrap();
    let core = start(temp.path()).await;
    let file = temp.path().join("msgFilterRules.dat");
    std::fs::write(
        &file,
        "name=\"Work mail\"\nenabled=\"yes\"\naction=\"AddTag\"\nactionValue=\"$label2\"\ncondition=\"AND (from,contains,boss)\"\n",
    )
    .unwrap();
    let (added, ..) = core.import_filter_file(file.clone()).await.unwrap();
    assert_eq!(added, 1);
    let labels = core.list_labels().await.unwrap();
    assert!(labels.iter().any(|l| l.name == "Work"), "{labels:?}");
    // A repeat adds neither a rule nor a second label.
    core.import_filter_file(file).await.unwrap();
    let labels = core.list_labels().await.unwrap();
    assert_eq!(labels.iter().filter(|l| l.name == "Work").count(), 1);
    let rules = core.get_settings().await.unwrap().filter_rules;
    assert_eq!(rules[0].actions[0].kind, "add_label");
}

#[tokio::test]
async fn claws_templates_are_added_once_and_those_that_do_not_fit_are_named() {
    let temp = tempfile::tempdir().unwrap();
    let core = start(temp.path()).await;
    let folder = temp.path().join("templates");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join("1"),
        "Name: Thanks\nSubject: Thank you\n\nMany thanks!\n",
    )
    .unwrap();
    std::fs::write(folder.join("2"), "Name: Reply\n\nOn %date you wrote:\n").unwrap();
    std::fs::write(folder.join("3"), "Name: Boss\nTo: boss@example.org\n\nhi\n").unwrap();
    let (added, left_out) = core.import_claws_templates(folder.clone()).await.unwrap();
    assert_eq!((added, left_out.len()), (1, 2), "{left_out:?}");
    assert!(left_out[0].starts_with("2: "), "{left_out:?}");
    let (added, _) = core.import_claws_templates(folder).await.unwrap();
    assert_eq!(added, 0);
    let snippets = core.list_snippets().await.unwrap();
    assert_eq!(snippets.len(), 1);
    assert_eq!(snippets[0].name, "Thanks");
    assert_eq!(snippets[0].subject.as_deref(), Some("Thank you"));
}

#[tokio::test]
async fn mutt_aliases_become_contacts_once() {
    use rustmail_core::contacts_io::ContactFormat;
    let temp = tempfile::tempdir().unwrap();
    let core = start(temp.path()).await;
    let text =
        "alias alan Alan Jones <alan@example.com> # Al tags:friends\nalias friends alan, briony\n";
    let first = core
        .import_contacts(text.to_owned(), ContactFormat::Mutt)
        .await
        .unwrap();
    assert_eq!((first.added, first.invalid), (1, 1));
    let again = core
        .import_contacts(text.to_owned(), ContactFormat::Mutt)
        .await
        .unwrap();
    assert_eq!((again.added, again.skipped), (0, 1));
    assert!(core.export_contacts(ContactFormat::Mutt).await.is_err());
}

#[tokio::test]
async fn a_contact_preview_saves_nothing_and_only_the_chosen_ones_are_imported() {
    use rustmail_core::contacts_io::ContactFormat;
    let temp = tempfile::tempdir().unwrap();
    let core = start(temp.path()).await;
    let csv = "Name,Email\nAnn,ann@example.org\nBob,bob@example.org\nCy,cy@example.org\nBad,not-an-address\n";
    // One of them is already saved.
    core.import_contacts(
        "Name,Email\nAnn,ann@example.org\n".to_owned(),
        ContactFormat::Csv,
    )
    .await
    .unwrap();
    let preview = core
        .preview_contacts(csv.to_owned(), ContactFormat::Csv)
        .await
        .unwrap();
    assert_eq!(preview.records.len(), 3);
    assert_eq!(preview.saved, [true, false, false]);
    assert_eq!(preview.invalid, 1);
    // The preview itself saved nothing.
    let page = core
        .list_contact_record_page(String::new(), None, false, false, None, 50)
        .await
        .unwrap();
    assert_eq!(page.records.len(), 1);
    // Bring in Bob only.
    let chosen = vec![preview.records[1].clone()];
    let summary = core
        .import_selected_contacts(chosen, preview.invalid, preview.over_limit)
        .await
        .unwrap();
    assert_eq!((summary.added, summary.skipped, summary.invalid), (1, 0, 1));
    let page = core
        .list_contact_record_page(String::new(), None, false, false, None, 50)
        .await
        .unwrap();
    let mut emails: Vec<_> = page.records.iter().map(|r| r.email.as_str()).collect();
    emails.sort_unstable();
    assert_eq!(emails, ["ann@example.org", "bob@example.org"]);
}
