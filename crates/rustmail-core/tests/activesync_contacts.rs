//! Contacts of an ActiveSync account against the in-process fake server:
//! pulling (windows, changes, deletions, a lost key, a photo and extra
//! values), writing back (edits, new contacts, deletions, a refused change),
//! conflicts, address books per folder, and the address list (`Search`,
//! `ResolveRecipients`). Nothing here contacts a real server.

#[path = "support/eas_server.rs"]
mod eas_server;

use base64::Engine;
use eas_server::eas_server_contacts::{contact, with_field};
use eas_server::{EasServer, Folder};
use rustmail_core::Core;
use rustmail_core::accounts::secrets::DevelopmentFileCredentialStore;
use rustmail_core::activesync::wbxml::Node;
use rustmail_core::activesync::{ActiveSyncSettings, AddActiveSyncAccountArgs};
use rustmail_core::config::Paths;
use rustmail_core::db::repo;
use rustmail_core::events::CoreEvent;
use rustmail_core::models::{ContactRecord, SecretString};
use std::path::Path;
use std::sync::Arc;

const FOLDER: &str = "10";

async fn start(temp: &Path) -> Core {
    Core::start_mail_ui_with_credentials(
        Paths::for_tests(&temp.join("profile")),
        Arc::new(DevelopmentFileCredentialStore::new(
            temp.join("credentials.json"),
        )),
    )
    .await
    .unwrap()
}

fn args(server: &EasServer) -> AddActiveSyncAccountArgs {
    AddActiveSyncAccountArgs {
        email: "ann@example.org".into(),
        display_name: Some("Ann".into()),
        username: "ann".into(),
        password: SecretString::new("secret"),
        activesync: ActiveSyncSettings {
            server: server.base(),
            ..Default::default()
        },
        accept_invalid_certs: false,
        trusted_certificate_pem: String::new(),
        client_certificate_pem: String::new(),
        client_key_pem: SecretString::default(),
        proxy: None,
    }
}

/// A started core with one account, synced once.
async fn account(temp: &Path, server: &EasServer) -> (Core, i64) {
    let core = start(temp).await;
    let account = core.add_activesync_account(args(server)).await.unwrap();
    core.sync_now(Some(account.id)).await.unwrap();
    (core, account.id)
}

async fn all_contacts(core: &Core) -> Vec<ContactRecord> {
    core.db
        .read(|conn| {
            let mut out = Vec::new();
            for record in repo::contacts::list_records(conn, "", 500)? {
                out.extend(repo::contacts::get_record(conn, record.id)?);
            }
            Ok(out)
        })
        .await
        .unwrap()
}

async fn find(core: &Core, email: &str) -> Option<ContactRecord> {
    all_contacts(core)
        .await
        .into_iter()
        .find(|record| record.email == email)
}

async fn dirty(core: &Core, account_id: i64) -> usize {
    core.db
        .read(move |conn| repo::carddav::dirty_objects(conn, account_id))
        .await
        .unwrap()
        .len()
}

fn full_contact() -> Node {
    let picture =
        base64::engine::general_purpose::STANDARD.encode([0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3]);
    contact("Ann", "Lee", "Ann@Example.org")
        .with(Node::text(
            "Contacts",
            "Email2Address",
            "\"Ann\" <ann@home.example>",
        ))
        .with(Node::text("Contacts", "MobilePhoneNumber", "555 0101"))
        .with(Node::text("Contacts", "BusinessPhoneNumber", "555 0102"))
        .with(Node::text("Contacts", "HomePhoneNumber", "555 0103"))
        .with(Node::text("Contacts", "CompanyName", "Acme"))
        .with(Node::text("Contacts", "JobTitle", "Engineer"))
        .with(Node::text("Contacts", "WebPage", "https://acme.example"))
        .with(Node::text(
            "Contacts",
            "Birthday",
            "1990-04-12T00:00:00.000Z",
        ))
        .with(Node::text("Contacts", "HomeAddressStreet", "1 Main St"))
        .with(Node::text("Contacts", "HomeAddressCity", "Town"))
        .with(Node::text("Contacts", "HomeAddressCountry", "Spain"))
        .with(
            Node::el("Contacts", "Categories")
                .with(Node::text("Contacts", "Category", "friends"))
                .with(Node::text("Contacts", "Category", "work")),
        )
        .with(Node::text("Contacts", "Picture", picture))
        .with(
            Node::el("AirSyncBase", "Body")
                .with(Node::text("AirSyncBase", "Type", "1"))
                .with(Node::text("AirSyncBase", "Data", "Likes tea")),
        )
}

// ------------------------------------------------------------------- pulling

#[tokio::test]
async fn contacts_arrive_with_their_values_a_photo_and_an_address_book() {
    let temp = tempfile::tempdir().unwrap();
    let server = EasServer::start().await;
    {
        let mut state = server.state();
        state.contacts.add(FOLDER, "1", full_contact());
        state
            .contacts
            .add(FOLDER, "2", contact("Bob", "Ray", "bob@example.org"));
        // No address: remembered, never shown.
        state.contacts.add(
            FOLDER,
            "3",
            Node::el("AirSync", "ApplicationData").with(Node::text(
                "Contacts",
                "FirstName",
                "Nobody",
            )),
        );
    }
    let (core, account_id) = account(temp.path(), &server).await;

    let books = core.list_addressbooks(Some(account_id)).await.unwrap();
    assert_eq!(books.len(), 1);
    assert_eq!(books[0].url, "eas:10");
    assert_eq!(books[0].display_name.as_deref(), Some("Contacts"));
    assert!(books[0].is_default);

    let ann = find(&core, "ann@example.org").await.expect("Ann is stored");
    assert_eq!(ann.name, "Ann Lee");
    assert_eq!(ann.company, "Acme");
    assert_eq!(ann.job_title, "Engineer");
    assert_eq!(ann.website, "https://acme.example");
    assert_eq!(ann.birthday, "1990-04-12");
    assert_eq!(ann.notes, "Likes tea");
    assert_eq!(ann.tags, "friends, work");
    assert_eq!(ann.extras.emails, vec!["ann@home.example".to_owned()]);
    assert_eq!(ann.postal_address, "1 Main St, Town, Spain");
    assert_eq!(
        ann.extras.address_kind("1 Main St, Town, Spain"),
        Some("home")
    );
    assert_eq!(ann.phone, "555 0101");
    assert_eq!(ann.extras.phone_kind("555 0101"), Some("mobile"));
    assert_eq!(ann.extras.phone_kind("555 0102"), Some("work"));
    assert_eq!(ann.extras.phone_kind("555 0103"), Some("home"));
    assert!(ann.has_photo);
    assert_eq!(
        ann.extras.photo.as_deref(),
        Some(&[0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3][..])
    );
    assert!(find(&core, "bob@example.org").await.is_some());
    assert_eq!(all_contacts(&core).await.len(), 2);

    // Address completion finds synced contacts.
    let found = core
        .list_contacts("ann".into(), Some(account_id), 10)
        .await
        .unwrap();
    assert!(
        found
            .iter()
            .any(|address| address.email == "ann@example.org")
    );
}

#[tokio::test]
async fn a_second_sync_reads_only_changes_and_deletions() {
    let temp = tempfile::tempdir().unwrap();
    let server = EasServer::start().await;
    {
        let mut state = server.state();
        state
            .contacts
            .add(FOLDER, "1", contact("Ann", "Lee", "ann@example.org"));
        state
            .contacts
            .add(FOLDER, "2", contact("Bob", "Ray", "bob@example.org"));
    }
    let (core, account_id) = account(temp.path(), &server).await;
    assert_eq!(all_contacts(&core).await.len(), 2);
    {
        let mut state = server.state();
        let changed = with_field(
            contact("Ann", "Lee", "ann@example.org"),
            "Contacts",
            "CompanyName",
            "Globex",
        );
        state.contacts.change(FOLDER, "1", changed);
        state.contacts.delete(FOLDER, "2");
        state
            .contacts
            .add(FOLDER, "4", contact("Cy", "Doe", "cy@example.org"));
    }
    core.sync_now(Some(account_id)).await.unwrap();
    assert_eq!(
        find(&core, "ann@example.org").await.unwrap().company,
        "Globex"
    );
    assert!(find(&core, "bob@example.org").await.is_none());
    assert!(find(&core, "cy@example.org").await.is_some());
    // The key of the second pull was a real one, not a restart.
    {
        let state = server.state();
        let keys = &state.contacts.books[FOLDER].keys_seen;
        assert_eq!(keys.iter().filter(|key| key.as_str() == "0").count(), 1);
        assert!(keys.iter().any(|key| key.starts_with('s')));
    }
    assert_eq!(dirty(&core, account_id).await, 0);
}

#[tokio::test]
async fn windows_are_followed_until_the_server_is_done() {
    let temp = tempfile::tempdir().unwrap();
    let server = EasServer::start().await;
    {
        let mut state = server.state();
        for index in 0..7 {
            state.contacts.add(
                FOLDER,
                &format!("c{index}"),
                contact("P", &format!("N{index}"), &format!("p{index}@example.org")),
            );
        }
        state.contacts.books.get_mut(FOLDER).unwrap().max_window = Some(3);
    }
    let (core, _) = account(temp.path(), &server).await;
    assert_eq!(all_contacts(&core).await.len(), 7);
    let state = server.state();
    assert!(
        state.contacts.books[FOLDER]
            .keys_seen
            .iter()
            .any(|key| key.starts_with('p'))
    );
}

#[tokio::test]
async fn a_lost_sync_key_lists_everything_again_and_drops_what_is_gone() {
    let temp = tempfile::tempdir().unwrap();
    let server = EasServer::start().await;
    {
        let mut state = server.state();
        state
            .contacts
            .add(FOLDER, "1", contact("Ann", "Lee", "ann@example.org"));
        state
            .contacts
            .add(FOLDER, "2", contact("Bob", "Ray", "bob@example.org"));
    }
    let (core, account_id) = account(temp.path(), &server).await;
    {
        let mut state = server.state();
        state.contacts.delete(FOLDER, "2");
        state
            .contacts
            .books
            .get_mut(FOLDER)
            .unwrap()
            .invalid_key_once = true;
    }
    core.sync_now(Some(account_id)).await.unwrap();
    assert!(find(&core, "ann@example.org").await.is_some());
    assert!(
        find(&core, "bob@example.org").await.is_none(),
        "a contact the server no longer lists is removed after a restart"
    );
    let state = server.state();
    assert_eq!(
        state.contacts.books[FOLDER]
            .keys_seen
            .iter()
            .filter(|key| key.as_str() == "0")
            .count(),
        2
    );
}

#[tokio::test]
async fn every_contact_folder_is_an_address_book_and_a_removed_folder_goes() {
    let temp = tempfile::tempdir().unwrap();
    let server = EasServer::start().await;
    {
        let mut state = server.state();
        state.add_folder(Folder::new("12", "0", "Team", 14));
        state
            .contacts
            .add(FOLDER, "1", contact("Ann", "Lee", "ann@example.org"));
        state
            .contacts
            .add("12", "9", contact("Tia", "Fox", "tia@example.org"));
    }
    let (core, account_id) = account(temp.path(), &server).await;
    let books = core.list_addressbooks(Some(account_id)).await.unwrap();
    let urls: Vec<&str> = books.iter().map(|book| book.url.as_str()).collect();
    assert!(
        urls.contains(&"eas:10") && urls.contains(&"eas:12"),
        "{urls:?}"
    );
    assert!(
        books
            .iter()
            .find(|book| book.url == "eas:10")
            .unwrap()
            .is_default
    );
    assert!(find(&core, "tia@example.org").await.is_some());

    server.state().delete_folder("12");
    core.sync_now(Some(account_id)).await.unwrap();
    let books = core.list_addressbooks(Some(account_id)).await.unwrap();
    assert_eq!(books.len(), 1);
    // The contacts of the removed folder stay as local ones.
    assert!(find(&core, "tia@example.org").await.is_some());
}

#[tokio::test]
async fn a_picture_over_the_limit_is_left_out() {
    let temp = tempfile::tempdir().unwrap();
    let server = EasServer::start().await;
    let big = base64::engine::general_purpose::STANDARD.encode(vec![9u8; 600 * 1024]);
    server.state().contacts.add(
        FOLDER,
        "1",
        contact("Ann", "Lee", "ann@example.org").with(Node::text("Contacts", "Picture", big)),
    );
    let (core, _) = account(temp.path(), &server).await;
    let ann = find(&core, "ann@example.org").await.unwrap();
    assert!(!ann.has_photo && ann.extras.photo.is_none());
}

// ------------------------------------------------------------------ pushing

#[tokio::test]
async fn edits_new_contacts_and_deletions_are_written_back() {
    let temp = tempfile::tempdir().unwrap();
    let server = EasServer::start().await;
    {
        let mut state = server.state();
        state.contacts.add(FOLDER, "1", full_contact());
        state
            .contacts
            .add(FOLDER, "2", contact("Bob", "Ray", "bob@example.org"));
    }
    let (core, account_id) = account(temp.path(), &server).await;

    // An edit: only the changed group is sent.
    let mut ann = find(&core, "ann@example.org").await.unwrap();
    ann.company = "Globex".into();
    core.save_contact(ann.clone()).await.unwrap();
    assert_eq!(dirty(&core, account_id).await, 1);
    core.sync_now(Some(account_id)).await.unwrap();
    assert_eq!(dirty(&core, account_id).await, 0);
    {
        let state = server.state();
        let received = state.contacts.received(FOLDER);
        let change = received
            .iter()
            .find(|r| r.kind == "Change")
            .expect("a Change was sent");
        assert_eq!(change.id, "1");
        let data = change.data.as_ref().unwrap();
        assert_eq!(data.child_text("Contacts", "CompanyName"), Some("Globex"));
        assert_eq!(data.children.len(), 1, "only the company changed");
        let stored = &state.contacts.items(FOLDER)[0];
        assert_eq!(
            stored.data.child_text("Contacts", "CompanyName"),
            Some("Globex")
        );
        // What was not touched is still there.
        assert_eq!(
            stored.data.child_text("Contacts", "JobTitle"),
            Some("Engineer")
        );
    }

    // A cleared field is an empty element; a new picture is sent as text.
    let mut ann = find(&core, "ann@example.org").await.unwrap();
    ann.job_title.clear();
    core.save_contact(ann).await.unwrap();
    core.sync_now(Some(account_id)).await.unwrap();
    {
        let state = server.state();
        let stored = &state.contacts.items(FOLDER)[0];
        assert!(stored.data.child("Contacts", "JobTitle").is_none());
    }
    let ann_id = find(&core, "ann@example.org").await.unwrap().id;
    core.set_contact_photo(ann_id, Some(vec![1, 2, 3, 4]))
        .await
        .unwrap();
    core.sync_now(Some(account_id)).await.unwrap();
    {
        let state = server.state();
        let stored = &state.contacts.items(FOLDER)[0];
        let sent = stored.data.child_text("Contacts", "Picture").unwrap();
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(sent)
                .unwrap(),
            vec![1, 2, 3, 4]
        );
    }

    // A new contact goes to the default folder and is not created twice.
    let mut fresh = find(&core, "bob@example.org").await.unwrap();
    fresh.id = 0;
    fresh.email = "dee@example.org".into();
    fresh.name = "Dee Ford".into();
    fresh.phone = "555 0199".into();
    fresh.company = "Initech".into();
    fresh.account_ids = vec![account_id];
    core.save_contact(fresh).await.unwrap();
    core.sync_now(Some(account_id)).await.unwrap();
    core.sync_now(Some(account_id)).await.unwrap();
    {
        let state = server.state();
        let items = state.contacts.items(FOLDER);
        assert_eq!(items.len(), 3);
        let added = items.iter().find(|item| item.id.starts_with('c')).unwrap();
        assert_eq!(
            added.data.child_text("Contacts", "Email1Address"),
            Some("dee@example.org")
        );
        assert_eq!(added.data.child_text("Contacts", "LastName"), Some("Ford"));
        assert_eq!(
            added.data.child_text("Contacts", "MobilePhoneNumber"),
            Some("555 0199")
        );
        assert_eq!(
            state
                .contacts
                .received(FOLDER)
                .iter()
                .filter(|r| r.kind == "Add")
                .count(),
            1
        );
    }
    assert_eq!(dirty(&core, account_id).await, 0);

    // A deletion.
    let bob = find(&core, "bob@example.org").await.unwrap();
    core.delete_contact(bob.id).await.unwrap();
    core.sync_now(Some(account_id)).await.unwrap();
    {
        let state = server.state();
        assert!(
            state
                .contacts
                .items(FOLDER)
                .iter()
                .all(|item| item.id != "2")
        );
        assert!(
            state
                .contacts
                .received(FOLDER)
                .iter()
                .any(|r| r.kind == "Delete" && r.id == "2")
        );
    }
    assert_eq!(dirty(&core, account_id).await, 0);
    assert!(find(&core, "bob@example.org").await.is_none());
}

#[tokio::test]
async fn a_change_the_server_refuses_stays_for_the_next_cycle() {
    let temp = tempfile::tempdir().unwrap();
    let server = EasServer::start().await;
    server
        .state()
        .contacts
        .add(FOLDER, "1", contact("Ann", "Lee", "ann@example.org"));
    let (core, account_id) = account(temp.path(), &server).await;
    let mut ann = find(&core, "ann@example.org").await.unwrap();
    ann.company = "Globex".into();
    core.save_contact(ann).await.unwrap();
    server
        .state()
        .contacts
        .books
        .get_mut(FOLDER)
        .unwrap()
        .refuse_change = Some("7".into());
    core.sync_now(Some(account_id)).await.unwrap();
    assert_eq!(dirty(&core, account_id).await, 1, "kept for another try");
    core.sync_now(Some(account_id)).await.unwrap();
    assert_eq!(dirty(&core, account_id).await, 0);
    assert_eq!(
        server.state().contacts.items(FOLDER)[0]
            .data
            .child_text("Contacts", "CompanyName"),
        Some("Globex")
    );
}

// ---------------------------------------------------------------- conflicts

#[tokio::test]
async fn a_contact_changed_here_and_on_the_server_keeps_the_server_version_and_a_copy() {
    let temp = tempfile::tempdir().unwrap();
    let server = EasServer::start().await;
    server.state().contacts.add(
        FOLDER,
        "1",
        with_field(
            contact("Ann", "Lee", "ann@example.org"),
            "Contacts",
            "CompanyName",
            "Acme",
        ),
    );
    let (core, account_id) = account(temp.path(), &server).await;
    let mut events = core.bus.subscribe();

    let mut ann = find(&core, "ann@example.org").await.unwrap();
    ann.company = "Local Inc".into();
    core.save_contact(ann).await.unwrap();
    let changed_there = with_field(
        contact("Ann", "Lee", "ann@example.org"),
        "Contacts",
        "CompanyName",
        "Server Inc",
    );
    server.state().contacts.change(FOLDER, "1", changed_there);
    core.sync_now(Some(account_id)).await.unwrap();

    let ann = find(&core, "ann@example.org").await.unwrap();
    assert_eq!(ann.company, "Server Inc", "the server's version wins");
    assert_eq!(dirty(&core, account_id).await, 0);
    let state = server.state();
    let items = state.contacts.items(FOLDER);
    assert_eq!(items.len(), 2, "the edit was saved as a second contact");
    let copy = items.iter().find(|item| item.id != "1").unwrap();
    assert_eq!(
        copy.data.child_text("Contacts", "FileAs"),
        Some("Ann Lee (your edit)")
    );
    assert_eq!(
        copy.data.child_text("Contacts", "CompanyName"),
        Some("Local Inc")
    );
    assert!(copy.data.child("Contacts", "Email1Address").is_none());
    let notes = copy
        .data
        .child("AirSyncBase", "Body")
        .and_then(|body| body.child_text("AirSyncBase", "Data"))
        .unwrap_or("");
    assert!(notes.contains("ann@example.org"), "{notes}");
    drop(state);
    let mut noticed = false;
    while let Ok(event) = events.try_recv() {
        if let CoreEvent::Notice { message, .. } = event {
            noticed |= message.contains("(your edit)");
        }
    }
    assert!(noticed, "the user is told");
}

#[tokio::test]
async fn a_contact_edited_here_but_deleted_on_the_server_is_created_again() {
    let temp = tempfile::tempdir().unwrap();
    let server = EasServer::start().await;
    server
        .state()
        .contacts
        .add(FOLDER, "1", contact("Ann", "Lee", "ann@example.org"));
    let (core, account_id) = account(temp.path(), &server).await;
    let mut ann = find(&core, "ann@example.org").await.unwrap();
    ann.company = "Local Inc".into();
    core.save_contact(ann).await.unwrap();
    server.state().contacts.delete(FOLDER, "1");
    core.sync_now(Some(account_id)).await.unwrap();
    core.sync_now(Some(account_id)).await.unwrap();
    assert!(find(&core, "ann@example.org").await.is_some());
    {
        let state = server.state();
        let items = state.contacts.items(FOLDER);
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].data.child_text("Contacts", "CompanyName"),
            Some("Local Inc")
        );
    }
    assert_eq!(dirty(&core, account_id).await, 0);
}

// ----------------------------------------------------------------- directory

#[tokio::test]
async fn the_address_list_is_searched_and_names_are_resolved() {
    let temp = tempfile::tempdir().unwrap();
    let server = EasServer::start().await;
    {
        let mut state = server.state();
        state.contacts.gal = vec![
            ("Ann Lee".into(), "ann.lee@corp.example".into()),
            ("Anna Leeds".into(), "anna@corp.example".into()),
            ("Bob Ray".into(), "bob@corp.example".into()),
        ];
    }
    let (core, account_id) = account(temp.path(), &server).await;
    assert!(core.has_directory_search(account_id).await);

    let hits = core.directory_search(account_id, "lee", 10).await.unwrap();
    assert_eq!(
        hits,
        vec![
            ("Ann Lee".to_owned(), "ann.lee@corp.example".to_owned()),
            ("Anna Leeds".to_owned(), "anna@corp.example".to_owned()),
        ]
    );
    // Kept in memory for the composer's suggestions.
    let suggestions = core.directory_suggestions(Some(account_id), "leeds", 10);
    assert_eq!(suggestions.len(), 1);
    // The range is respected.
    assert_eq!(
        core.directory_search(account_id, "corp", 2)
            .await
            .unwrap()
            .len(),
        2
    );
    assert!(
        core.directory_search(account_id, "   ", 5)
            .await
            .unwrap()
            .is_empty()
    );

    // Names resolved: one person, several people, nobody.
    let resolved = core
        .activesync_resolve_recipients(account_id, vec!["bob".into(), "lee".into(), "zed".into()])
        .await
        .unwrap();
    assert_eq!(resolved.len(), 3);
    assert_eq!(
        (resolved[0].status.as_str(), resolved[0].matches.len()),
        ("1", 1)
    );
    assert_eq!(
        (resolved[1].status.as_str(), resolved[1].matches.len()),
        ("2", 2)
    );
    assert_eq!(
        (resolved[2].status.as_str(), resolved[2].matches.len()),
        ("4", 0)
    );

    // A server that refuses the address list search is asked through
    // `ResolveRecipients`.
    server.state().contacts.search_status = Some("8".into());
    let before = server.state().contacts.resolve_calls;
    let hits = core.directory_search(account_id, "bob", 5).await.unwrap();
    assert_eq!(
        hits,
        vec![("Bob Ray".to_owned(), "bob@corp.example".to_owned())]
    );
    assert!(server.state().contacts.resolve_calls > before);
}
