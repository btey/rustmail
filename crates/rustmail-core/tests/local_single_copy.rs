//! Local accounts keep no second cached copy of a message: every reader goes
//! through the folder format (Maildir flag renames, mbox slices, MH files).

use rustmail_core::{
    Core,
    config::Paths,
    models::{
        ActionKind, AddPasswordAccountArgs, LocalFormat, MailConnectionSettings, MailProtocol,
        PerformActionArgs,
    },
};
use std::path::Path;

fn message(subject: &str, id: &str, body: &str) -> String {
    format!(
        "From: Alice <alice@example.org>\r\nTo: me@example.org\r\nSubject: {subject}\r\nMessage-ID: <{id}@example.org>\r\nDate: Mon, 01 Jan 2024 10:00:00 +0000\r\n\r\n{body}\r\n"
    )
}

fn args(path: &Path, format: LocalFormat) -> AddPasswordAccountArgs {
    AddPasswordAccountArgs {
        email: "me@example.org".into(),
        display_name: Some("Me".into()),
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
            local_format: format,
            ..Default::default()
        },
        smtp_password: None,
        client_key_pem: None,
    }
}

async fn start(temp: &Path) -> (Core, Paths) {
    let paths = Paths::for_tests(&temp.join("profile"));
    (Core::start(paths.clone()).await.unwrap(), paths)
}

async fn settle(core: &Core, account_id: i64) {
    core.sync_now(Some(account_id)).await.unwrap();
    core.sync_now(Some(account_id)).await.unwrap();
}

/// (message id, thread id, raw_path) of the message with this subject.
async fn find(core: &Core, subject: &str) -> (i64, i64, Option<String>) {
    let subject = subject.to_owned();
    core.db
        .read(move |conn| {
            Ok(conn.query_row(
                "SELECT id, thread_id, raw_path FROM messages WHERE subject=?1",
                [subject],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?)
        })
        .await
        .unwrap()
}

fn cache_files(paths: &Paths, account_id: i64) -> Vec<String> {
    std::fs::read_dir(paths.mail_dir(account_id))
        .map(|read| {
            read.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

async fn mark_read(core: &Core, thread_id: i64) {
    core.perform_action(PerformActionArgs {
        kind: ActionKind::MarkRead,
        thread_ids: vec![thread_id],
        params: None,
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn maildir_is_read_in_place_and_follows_a_flag_rename() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("Maildir");
    for sub in ["cur", "new", "tmp"] {
        std::fs::create_dir_all(root.join(sub)).unwrap();
    }
    let raw = message("Fresh one", "n1", "brand new");
    std::fs::write(root.join("new/1700000002.M2P1.host"), &raw).unwrap();
    let (core, paths) = start(temp.path()).await;
    let account = core
        .add_account_password(args(&root, LocalFormat::Maildir))
        .await
        .unwrap();
    settle(&core, account.id).await;
    let (id, thread, raw_path) = find(&core, "Fresh one").await;
    assert_eq!(raw_path, None, "no second copy is recorded");
    assert!(cache_files(&paths, account.id).is_empty());
    assert_eq!(core.original_message(id).await.unwrap(), raw.as_bytes());

    // Marking it read renames the file from new/ to cur/..:2,S.
    mark_read(&core, thread).await;
    settle(&core, account.id).await;
    assert!(!root.join("new/1700000002.M2P1.host").exists());
    assert_eq!(core.original_message(id).await.unwrap(), raw.as_bytes());
}

#[tokio::test]
async fn mbox_messages_are_read_as_slices_of_the_file() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("inbox.mbox");
    let text = |s: &str, i: &str, b: &str| message(s, i, b).replace("\r\n", "\n");
    let first = text("First", "m1", "hello\n>From quoted\nend");
    let second = text("Second", "m2", "bye");
    std::fs::write(
        &file,
        format!(
            "From a@example.org Mon Jan  1 10:00:00 2024\n{}\n\nFrom b@example.org Mon Jan  1 11:00:00 2024\n{}\n",
            first.trim_end(),
            second.trim_end()
        ),
    )
    .unwrap();
    let (core, paths) = start(temp.path()).await;
    let account = core
        .add_account_password(args(&file, LocalFormat::Mbox))
        .await
        .unwrap();
    settle(&core, account.id).await;
    assert!(cache_files(&paths, account.id).is_empty());
    let (a, thread_a, path_a) = find(&core, "First").await;
    let (b, _, path_b) = find(&core, "Second").await;
    assert_eq!((path_a, path_b), (None, None));
    let one = String::from_utf8(core.original_message(a).await.unwrap()).unwrap();
    let two = String::from_utf8(core.original_message(b).await.unwrap()).unwrap();
    assert!(
        one.contains("Subject: First") && !one.contains("Subject: Second"),
        "{one}"
    );
    assert!(one.contains("From quoted"), "{one}");
    assert!(
        two.contains("Subject: Second") && !two.contains("Subject: First"),
        "{two}"
    );
    // A flag change rewrites the whole file; both slices are still found.
    mark_read(&core, thread_a).await;
    settle(&core, account.id).await;
    let one = String::from_utf8(core.original_message(a).await.unwrap()).unwrap();
    let two = String::from_utf8(core.original_message(b).await.unwrap()).unwrap();
    assert!(one.contains("Subject: First"), "{one}");
    assert!(two.contains("Subject: Second"), "{two}");
}

#[tokio::test]
async fn mh_messages_are_read_in_place() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("Mail");
    std::fs::create_dir_all(root.join("inbox")).unwrap();
    let raw = message("Read one", "r1", "already read");
    std::fs::write(root.join("inbox/1"), &raw).unwrap();
    let (core, paths) = start(temp.path()).await;
    let account = core
        .add_account_password(args(&root, LocalFormat::Mh))
        .await
        .unwrap();
    settle(&core, account.id).await;
    let (id, _, raw_path) = find(&core, "Read one").await;
    assert_eq!(raw_path, None);
    assert!(cache_files(&paths, account.id).is_empty());
    assert_eq!(core.original_message(id).await.unwrap(), raw.as_bytes());
}

#[tokio::test]
async fn deleting_the_profile_cache_leaves_local_mail_readable() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("Maildir");
    for sub in ["cur", "new", "tmp"] {
        std::fs::create_dir_all(root.join(sub)).unwrap();
    }
    let raw = message("Kept", "k1", "still here");
    std::fs::write(root.join("cur/1700000001.M1P1.host:2,S"), &raw).unwrap();
    let (core, paths) = start(temp.path()).await;
    let account = core
        .add_account_password(args(&root, LocalFormat::Maildir))
        .await
        .unwrap();
    settle(&core, account.id).await;
    let _ = std::fs::remove_dir_all(paths.mail_dir(account.id));
    let (id, _, _) = find(&core, "Kept").await;
    assert_eq!(core.original_message(id).await.unwrap(), raw.as_bytes());
}

#[tokio::test]
async fn an_old_second_copy_is_removed_once_the_mail_reads_from_its_folder() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("Maildir");
    for sub in ["cur", "new", "tmp"] {
        std::fs::create_dir_all(root.join(sub)).unwrap();
    }
    let raw = message("Legacy", "l1", "old copy");
    let source = root.join("cur/1700000001.M1P1.host:2,S");
    std::fs::write(&source, &raw).unwrap();
    let (core, paths) = start(temp.path()).await;
    let account = core
        .add_account_password(args(&root, LocalFormat::Maildir))
        .await
        .unwrap();
    settle(&core, account.id).await;
    let (id, _, _) = find(&core, "Legacy").await;
    // What an earlier version left behind, plus an unrelated file next to it.
    let dir = paths.mail_dir(account.id);
    std::fs::create_dir_all(&dir).unwrap();
    let copy = dir.join(format!("{id}.local.eml"));
    std::fs::write(&copy, &raw).unwrap();
    let other = dir.join("keep-me.txt");
    std::fs::write(&other, "x").unwrap();
    let copy_text = copy.to_string_lossy().into_owned();
    core.db
        .write(move |conn| {
            conn.execute(
                "UPDATE messages SET raw_path=?2 WHERE id=?1",
                rusqlite::params![id, copy_text],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    settle(&core, account.id).await;
    assert!(!copy.exists(), "the old copy goes");
    assert!(other.exists(), "nothing else in the cache is touched");
    assert!(source.exists(), "the user's mail file stays");
    assert_eq!(find(&core, "Legacy").await.2, None);
    assert_eq!(core.original_message(id).await.unwrap(), raw.as_bytes());
}
