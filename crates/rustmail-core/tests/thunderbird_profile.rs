//! Importing a whole Thunderbird profile into a Local folders account.

use rustmail_core::{
    Core,
    config::Paths,
    models::{AddPasswordAccountArgs, LocalFormat, MailConnectionSettings, MailProtocol},
    thunderbird_profile::{ProfileImportOptions, ProfileProgress, scan_profile},
};
use std::path::Path;
use std::sync::{Arc, Mutex};

fn message(subject: &str, id: &str, status: Option<&str>, attachment: bool) -> String {
    let mozilla = status
        .map(|s| format!("X-Mozilla-Status: {s}\nX-Mozilla-Status2: 00000000\n"))
        .unwrap_or_default();
    if attachment {
        format!(
            "From - Mon Jan  1 10:00:00 2024\n{mozilla}From: Alice <alice@example.org>\nTo: me@example.org\nSubject: {subject}\nMessage-ID: <{id}@example.org>\nDate: Mon, 01 Jan 2024 10:00:00 +0000\nMIME-Version: 1.0\nContent-Type: multipart/mixed; boundary=\"bnd\"\n\n--bnd\nContent-Type: text/plain\n\nSee the attached file.\n--bnd\nContent-Type: application/octet-stream; name=\"data.bin\"\nContent-Disposition: attachment; filename=\"data.bin\"\nContent-Transfer-Encoding: base64\n\nAAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8gISIjJCUmJygpKissLS4v\n--bnd--\n\n"
        )
    } else {
        format!(
            "From - Mon Jan  1 10:00:00 2024\n{mozilla}From: Alice <alice@example.org>\nTo: me@example.org\nSubject: {subject}\nMessage-ID: <{id}@example.org>\nDate: Mon, 01 Jan 2024 10:00:00 +0000\n\nbody of {subject}\n\n"
        )
    }
}

fn make_profile(root: &Path) {
    let local = root.join("Mail/Local Folders");
    std::fs::create_dir_all(local.join("Inbox.sbd")).unwrap();
    let inbox = [
        message("Read one", "r1", Some("0001"), true),
        message("Unread one", "u1", Some("0000"), false),
        message("Starred read", "s1", Some("0005"), false),
        message("Deleted one", "d1", Some("0009"), false),
    ]
    .concat();
    std::fs::write(local.join("Inbox"), inbox).unwrap();
    std::fs::write(local.join("Inbox.msf"), "// <!-- mdb -->").unwrap();
    std::fs::write(
        local.join("Inbox.sbd/Invoices"),
        message("Invoice March", "inv1", None, false),
    )
    .unwrap();
    std::fs::write(local.join("Trash"), "").unwrap();
    // A folder stored as a Maildir.
    let archives = local.join("Archives");
    std::fs::create_dir_all(archives.join("cur")).unwrap();
    std::fs::create_dir_all(archives.join("new")).unwrap();
    std::fs::write(
        archives.join("cur/1700000001.M1P1.host:2,S"),
        "From: Bob <bob@example.org>\r\nTo: me@example.org\r\nSubject: Old archive\r\nMessage-ID: <arc1@example.org>\r\nDate: Mon, 01 Jan 2024 10:00:00 +0000\r\n\r\nold\r\n",
    )
    .unwrap();
    // A saved search ("smart folder") of the profile.
    std::fs::write(
        root.join("virtualFolders.dat"),
        "version=1\nuri=mailbox://nobody@Smart%20Mailboxes/Big%20and%20old\nscope=*\nterms=AND (size,is greater than,500) (age in days,is greater than,90)\nsearchOnline=false\n",
    )
    .unwrap();
    // A message filter of the account.
    std::fs::write(
        local.join("msgFilterRules.dat"),
        "version=\"9\"\nname=\"Invoices\"\nenabled=\"yes\"\ntype=\"17\"\naction=\"Move to folder\"\nactionValue=\"mailbox://nobody@Local%20Folders/Archives\"\ncondition=\"AND (subject,contains,invoice)\"\n",
    )
    .unwrap();
    // Unread and starred, and one Thunderbird's Maildir marked trashed.
    std::fs::write(
        archives.join("cur/1700000002.M2P1.host:2,F"),
        "From: Bob <bob@example.org>\r\nTo: me@example.org\r\nSubject: Flagged archive\r\nMessage-ID: <arc2@example.org>\r\nDate: Mon, 01 Jan 2024 11:00:00 +0000\r\n\r\nflag\r\n",
    )
    .unwrap();
    std::fs::write(
        archives.join("cur/1700000003.M3P1.host:2,ST"),
        "From: Bob <bob@example.org>\r\nTo: me@example.org\r\nSubject: Trashed archive\r\nMessage-ID: <arc3@example.org>\r\nDate: Mon, 01 Jan 2024 12:00:00 +0000\r\n\r\ngone\r\n",
    )
    .unwrap();
    // An IMAP account's offline copy, with an encoded folder name.
    let imap = root.join("ImapMail/imap.example.com");
    std::fs::create_dir_all(&imap).unwrap();
    std::fs::write(
        imap.join("INBOX"),
        message("From the server", "srv1", Some("0001"), false),
    )
    .unwrap();
    std::fs::write(
        imap.join("Entw&APw-rfe"),
        message("A draft", "dr1", Some("0000"), false),
    )
    .unwrap();
    std::fs::write(imap.join("INBOX.msf"), "index").unwrap();
    std::fs::write(root.join("prefs.js"), "// not mail").unwrap();
    // A link must never be followed out of the profile.
    #[cfg(unix)]
    {
        let outside = root.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(
            outside.join("Secret"),
            message("Outside", "out1", None, false),
        )
        .unwrap();
        std::os::unix::fs::symlink(&outside, local.join("Linked.sbd")).unwrap();
        std::os::unix::fs::symlink(outside.join("Secret"), local.join("LinkedFile")).unwrap();
    }
}

async fn start(temp: &Path) -> Core {
    Core::start(Paths::for_tests(&temp.join("profile")))
        .await
        .unwrap()
}

async fn local_account(core: &Core, path: &Path) -> i64 {
    core.add_account_password(AddPasswordAccountArgs {
        email: "kept@example.org".into(),
        display_name: Some("Kept".into()),
        username: String::new(),
        password: String::new(),
        mail_protocol: MailProtocol::Local,
        jmap_url: String::new(),
        imap_host: String::new(),
        imap_port: 0,
        smtp_host: String::new(),
        smtp_port: 0,
        connection: MailConnectionSettings {
            local_path: path.to_string_lossy().into_owned(),
            local_format: LocalFormat::Maildir,
            ..Default::default()
        },
        smtp_password: None,
        client_key_pem: None,
    })
    .await
    .unwrap()
    .id
}

/// `(folder, is_read, is_starred)` of every message with this subject.
async fn found(core: &Core, account: i64, subject: &'static str) -> Vec<(String, bool, bool)> {
    core.db
        .read(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT f.imap_name, m.is_read, m.is_starred FROM messages m
                 JOIN folders f ON f.id = m.folder_id
                 WHERE m.account_id=?1 AND m.subject=?2",
            )?;
            Ok(stmt
                .query_map(rusqlite::params![account, subject], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)? != 0,
                        r.get::<_, i64>(2)? != 0,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
        .unwrap()
}

async fn folder_names(core: &Core, account: i64) -> Vec<String> {
    core.db
        .read(move |conn| {
            let mut stmt = conn
                .prepare("SELECT imap_name FROM folders WHERE account_id=?1 ORDER BY imap_name")?;
            Ok(stmt
                .query_map([account], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
        .unwrap()
}

#[test]
fn the_profile_scan_finds_stores_folders_and_ignores_links_and_index_files() {
    let temp = tempfile::tempdir().unwrap();
    let profile = temp.path().join("abc.default");
    make_profile(&profile);
    let stores = scan_profile(&profile);
    let mut names: Vec<_> = stores.iter().map(|s| s.name.as_str()).collect();
    names.sort();
    assert_eq!(names, ["Local Folders", "imap.example.com"], "{stores:?}");
    let local = stores.iter().find(|s| s.name == "Local Folders").unwrap();
    let paths: Vec<String> = local.folders.iter().map(|f| f.path.join("/")).collect();
    for expected in ["Inbox", "Inbox/Invoices", "Trash", "Archives"] {
        assert!(
            paths.iter().any(|p| p == expected),
            "{expected} in {paths:?}"
        );
    }
    assert!(
        !paths
            .iter()
            .any(|p| p.contains("Linked") || p.contains("msf")),
        "{paths:?}"
    );
    let imap = stores
        .iter()
        .find(|s| s.name == "imap.example.com")
        .unwrap();
    let imap_paths: Vec<String> = imap.folders.iter().map(|f| f.path.join("/")).collect();
    assert!(
        imap_paths.contains(&"Entwürfe".to_string()),
        "{imap_paths:?}"
    );
    // Choosing the Mail folder, or one store, works too.
    assert_eq!(scan_profile(&profile.join("Mail")).len(), 1);
    assert_eq!(scan_profile(&profile.join("Mail/Local Folders")).len(), 1);
    assert!(scan_profile(&temp.path().join("nothing")).is_empty());
}

#[tokio::test]
async fn a_profile_is_imported_with_its_folders_marks_and_attachments() {
    let temp = tempfile::tempdir().unwrap();
    let profile = temp.path().join("abc.default");
    make_profile(&profile);
    let kept = temp.path().join("kept");
    std::fs::create_dir_all(&kept).unwrap();
    let attachments = temp.path().join("attachments");
    let core = start(temp.path()).await;
    let account = local_account(&core, &kept).await;

    let steps: Arc<Mutex<Vec<ProfileProgress>>> = Arc::default();
    let seen = Arc::clone(&steps);
    let report = core
        .import_thunderbird_profile(
            profile.clone(),
            account,
            ProfileImportOptions {
                attachments_dir: Some(attachments.clone()),
                ..Default::default()
            },
            Some(Arc::new(move |step| seen.lock().unwrap().push(step))),
        )
        .await
        .unwrap();
    // 4 + 1 + 1 + 1 + 1 mailbox messages and 1 more in the Maildir, one of
    // them deleted by Thunderbird and one trashed in the Maildir.
    assert_eq!(report.imported, 8, "{report:?}");
    assert_eq!(report.expunged, 2, "{report:?}");
    assert_eq!(report.stores, 2, "{report:?}");
    assert_eq!(report.filters, 1, "{report:?}");
    assert_eq!(report.searches, 1, "{report:?}");
    let searches = core.list_saved_searches().await.unwrap();
    assert_eq!(searches.len(), 1);
    assert_eq!(searches[0].name, "Big and old");
    // The saved text is a query our own search reads the same way.
    let parsed = rustmail_core::search::parse(&searches[0].query);
    assert_eq!(parsed.larger_bytes, Some(500 * 1024));
    assert!(parsed.before_ms.is_some());
    let rules = core.get_settings().await.unwrap().filter_rules;
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].name, "Invoices");
    assert_eq!(rules[0].actions[0].value, "Archives");
    assert_eq!(report.attachments_saved, 1, "{report:?}");
    assert!(report.skipped.is_empty(), "{report:?}");
    assert!(!steps.lock().unwrap().is_empty());

    for _ in 0..2 {
        core.sync_now(Some(account)).await.unwrap();
    }
    let names = folder_names(&core, account).await;
    for expected in [
        "Local Folders/Inbox",
        "Local Folders/Inbox/Invoices",
        "Local Folders/Archives",
        "imap_example_com/INBOX",
        "imap_example_com/Entwürfe",
    ] {
        assert!(
            names.iter().any(|n| n == expected),
            "{expected} in {names:?}"
        );
    }
    // A Maildir folder's marks come from its file names.
    assert_eq!(
        found(&core, account, "Flagged archive").await,
        [("Local Folders/Archives".to_string(), false, true)]
    );
    assert!(found(&core, account, "Trashed archive").await.is_empty());
    // Read and starred marks came from Thunderbird; a deleted message did not.
    assert_eq!(
        found(&core, account, "Read one").await,
        [("Local Folders/Inbox".to_string(), true, false)]
    );
    assert_eq!(
        found(&core, account, "Unread one").await,
        [("Local Folders/Inbox".to_string(), false, false)]
    );
    assert_eq!(
        found(&core, account, "Starred read").await,
        [("Local Folders/Inbox".to_string(), true, true)]
    );
    assert!(found(&core, account, "Deleted one").await.is_empty());
    assert_eq!(found(&core, account, "Invoice March").await.len(), 1);
    assert_eq!(found(&core, account, "Old archive").await.len(), 1);
    assert_eq!(found(&core, account, "A draft").await.len(), 1);
    // Nothing from outside the profile came through the links.
    assert!(found(&core, account, "Outside").await.is_empty());

    // The attachment is a file, in a folder of its own.
    let mut saved = Vec::new();
    fn walk(dir: &Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else {
                out.push(path.to_string_lossy().into_owned());
            }
        }
    }
    walk(&attachments, &mut saved);
    assert_eq!(saved.len(), 1, "{saved:?}");
    assert!(
        saved[0].contains("Local Folders") && saved[0].ends_with("data.bin"),
        "{saved:?}"
    );
    assert_eq!(std::fs::read(&saved[0]).unwrap().len(), 48);

    // Importing again files nothing twice and writes no second attachment.
    let again = core
        .import_thunderbird_profile(
            profile,
            account,
            ProfileImportOptions {
                attachments_dir: Some(attachments.clone()),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(again.imported, 0, "{again:?}");
    let mut after = Vec::new();
    walk(&attachments, &mut after);
    assert_eq!(after.len(), 1);
}

#[tokio::test]
async fn only_a_local_folders_account_takes_a_profile_and_an_empty_folder_is_refused() {
    let temp = tempfile::tempdir().unwrap();
    let kept = temp.path().join("kept");
    std::fs::create_dir_all(&kept).unwrap();
    let core = start(temp.path()).await;
    let account = local_account(&core, &kept).await;
    let empty = temp.path().join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    let error = core
        .import_thunderbird_profile(empty, account, ProfileImportOptions::default(), None)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("no Thunderbird mail folders"), "{error}");
    assert!(
        core.import_thunderbird_profile(
            temp.path().to_path_buf(),
            999_999,
            ProfileImportOptions::default(),
            None
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn a_stopped_import_files_nothing_more_and_a_repeat_finishes_it() {
    let temp = tempfile::tempdir().unwrap();
    let profile = temp.path().join("profile");
    make_profile(&profile);
    let kept = temp.path().join("kept");
    std::fs::create_dir_all(&kept).unwrap();
    let core = start(temp.path()).await;
    let account = local_account(&core, &kept).await;
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let report = core
        .import_thunderbird_profile(
            profile.clone(),
            account,
            ProfileImportOptions {
                cancel: Some(stop),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    assert!(report.cancelled);
    assert_eq!(report.imported, 0);
    let again = core
        .import_thunderbird_profile(profile, account, ProfileImportOptions::default(), None)
        .await
        .unwrap();
    assert!(!again.cancelled);
    assert!(again.imported >= 5, "{}", again.imported);
}

#[tokio::test]
async fn thunderbird_tags_become_labels_and_a_repeat_adds_no_duplicates() {
    let temp = tempfile::tempdir().unwrap();
    let profile = temp.path().join("profile");
    let local = profile.join("Mail/Local Folders");
    std::fs::create_dir_all(&local).unwrap();
    let tagged = "From - Mon Jan  1 10:00:00 2024\nX-Mozilla-Status: 0001\nX-Mozilla-Keys: $label1 family junk\nFrom: A <a@example.org>\nTo: me@example.org\nSubject: Tagged\nMessage-ID: <tag1@example.org>\nDate: Mon, 01 Jan 2024 10:00:00 +0000\n\nbody\n\n";
    let plain = message("Plain", "tag2", Some("0001"), false);
    std::fs::write(local.join("Inbox"), [tagged.to_owned(), plain].concat()).unwrap();
    std::fs::write(
        profile.join("prefs.js"),
        "user_pref(\"mailnews.tags.family.tag\", \"Family\");\nuser_pref(\"mailnews.tags.family.color\", \"#112233\");\n",
    )
    .unwrap();
    let kept = temp.path().join("kept");
    std::fs::create_dir_all(&kept).unwrap();
    let core = start(temp.path()).await;
    let account = local_account(&core, &kept).await;
    let report = core
        .import_thunderbird_profile(
            profile.clone(),
            account,
            ProfileImportOptions::default(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(report.tagged, 1, "{report:?}");
    let names = |core: &Core| {
        let core = core.clone();
        async move {
            core.list_labels()
                .await
                .unwrap()
                .into_iter()
                .filter(|l| !l.is_auto)
                .map(|l| (l.name, l.color))
                .collect::<Vec<_>>()
        }
    };
    let labels = names(&core).await;
    assert!(
        labels.contains(&("Important".into(), "#FF0000".into())),
        "{labels:?}"
    );
    assert!(
        labels.contains(&("Family".into(), "#112233".into())),
        "{labels:?}"
    );
    assert!(!labels.iter().any(|(n, _)| n == "junk"), "{labels:?}");
    let count = core
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM message_labels ml JOIN messages m ON m.id = ml.message_id
                 WHERE m.subject = 'Tagged'",
                [],
                |r| r.get::<_, i64>(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(count, 2);
    let again = core
        .import_thunderbird_profile(profile, account, ProfileImportOptions::default(), None)
        .await
        .unwrap();
    assert_eq!(again.tagged, 0);
    assert_eq!(names(&core).await.len(), labels.len());
}

#[tokio::test]
async fn the_address_book_of_a_profile_becomes_contacts_once() {
    let temp = tempfile::tempdir().unwrap();
    let profile = temp.path().join("profile");
    let local = profile.join("Mail/Local Folders");
    std::fs::create_dir_all(&local).unwrap();
    std::fs::write(
        local.join("Inbox"),
        message("Hello", "ab1", Some("0001"), false),
    )
    .unwrap();
    let book = rusqlite::Connection::open(profile.join("abook.sqlite")).unwrap();
    book.execute_batch(
        "CREATE TABLE properties (card TEXT, name TEXT, value TEXT);
         INSERT INTO properties VALUES ('a','DisplayName','Ada Lovelace');
         INSERT INTO properties VALUES ('a','PrimaryEmail','ada@example.org');
         INSERT INTO properties VALUES ('b','DisplayName','No address');",
    )
    .unwrap();
    drop(book);
    let kept = temp.path().join("kept");
    std::fs::create_dir_all(&kept).unwrap();
    let core = start(temp.path()).await;
    let account = local_account(&core, &kept).await;
    let report = core
        .import_thunderbird_profile(
            profile.clone(),
            account,
            ProfileImportOptions::default(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(report.contacts, 1, "{report:?}");
    let saved = core.list_contact_records(String::new(), 100).await.unwrap();
    assert!(
        saved
            .iter()
            .any(|c| c.email == "ada@example.org" && c.name == "Ada Lovelace")
    );
    let again = core
        .import_thunderbird_profile(profile, account, ProfileImportOptions::default(), None)
        .await
        .unwrap();
    assert_eq!(again.contacts, 0);
}
