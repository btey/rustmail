//! Keeping mail in a local account: copies and moves from another account, a
//! new local store on an empty folder, and a backup that restores on another
//! profile.

use rustmail_core::{
    Core,
    config::Paths,
    models::{AddPasswordAccountArgs, LocalFormat, MailConnectionSettings, MailProtocol},
};
use std::path::{Path, PathBuf};

const ATTACHMENT_B64: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8gISIjJCUmJygpKissLS4v";

fn plain(subject: &str, id: &str, body: &str) -> String {
    format!(
        "From: Alice <alice@example.org>\r\nTo: me@example.org\r\nSubject: {subject}\r\nMessage-ID: <{id}@example.org>\r\nDate: Mon, 01 Jan 2024 10:00:00 +0000\r\n\r\n{body}\r\n"
    )
}

fn with_attachment(subject: &str, id: &str) -> String {
    format!(
        "From: Alice <alice@example.org>\r\nTo: me@example.org\r\nSubject: {subject}\r\nMessage-ID: <{id}@example.org>\r\nDate: Mon, 01 Jan 2024 10:00:00 +0000\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"bnd\"\r\n\r\n--bnd\r\nContent-Type: text/plain\r\n\r\nSee the attached file.\r\n--bnd\r\nContent-Type: application/octet-stream; name=\"data.bin\"\r\nContent-Disposition: attachment; filename=\"data.bin\"\r\nContent-Transfer-Encoding: base64\r\n\r\n{ATTACHMENT_B64}\r\n--bnd--\r\n"
    )
}

fn make_maildir(dir: &Path) {
    for sub in ["cur", "new", "tmp"] {
        std::fs::create_dir_all(dir.join(sub)).unwrap();
    }
}

fn args(email: &str, path: &Path, format: LocalFormat) -> AddPasswordAccountArgs {
    AddPasswordAccountArgs {
        email: email.into(),
        display_name: Some("Test".into()),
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

async fn start(temp: &Path, profile: &str) -> Core {
    Core::start(Paths::for_tests(&temp.join(profile)))
        .await
        .unwrap()
}

async fn settle(core: &Core, account_id: i64) {
    core.sync_now(Some(account_id)).await.unwrap();
    core.sync_now(Some(account_id)).await.unwrap();
}

fn files(dir: &Path) -> Vec<String> {
    let mut names = std::fs::read_dir(dir)
        .map(|read| {
            read.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    names.sort();
    names
}

async fn folder_id(core: &Core, account_id: i64, name: &'static str) -> i64 {
    core.db
        .read(move |conn| {
            Ok(conn.query_row(
                "SELECT id FROM folders WHERE account_id=?1 AND imap_name=?2",
                rusqlite::params![account_id, name],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap()
}

async fn thread_of(core: &Core, account_id: i64, subject: &'static str) -> i64 {
    core.db
        .read(move |conn| {
            Ok(conn.query_row(
                "SELECT thread_id FROM messages WHERE account_id=?1 AND subject=?2",
                rusqlite::params![account_id, subject],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap()
}

/// (folder name, has attachments, read, starred) of every message with this
/// subject in the account.
async fn found(
    core: &Core,
    account_id: i64,
    subject: &'static str,
) -> Vec<(String, bool, bool, bool)> {
    core.db
        .read(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT f.imap_name, m.has_attachments, m.is_read, m.is_starred
                 FROM messages m JOIN folders f ON f.id = m.folder_id
                 WHERE m.account_id=?1 AND m.subject=?2 ORDER BY m.id",
            )?;
            Ok(stmt
                .query_map(rusqlite::params![account_id, subject], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)? != 0,
                        r.get::<_, i64>(2)? != 0,
                        r.get::<_, i64>(3)? != 0,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
        .unwrap()
}

fn staged(temp: &Path, profile: &str) -> Vec<String> {
    files(&temp.join(profile).join("cache/tmp/local-import"))
}

/// A source Maildir holding "Report" (with an attachment, read, starred) and a
/// plain message, plus an empty folder for the target account.
struct Setup {
    core: Core,
    source: i64,
    target: i64,
    target_root: PathBuf,
    raw: String,
}

async fn setup(temp: &Path, format: LocalFormat) -> Setup {
    let source_root = temp.join("source");
    make_maildir(&source_root);
    let raw = with_attachment("Report", "rep");
    std::fs::write(source_root.join("cur/1700000001.M1P1.host:2,FS"), &raw).unwrap();
    std::fs::write(
        source_root.join("cur/1700000002.M2P1.host:2,"),
        plain("Plain", "pl", "just text"),
    )
    .unwrap();
    let target_root = temp.join("kept");
    std::fs::create_dir_all(&target_root).unwrap();
    let core = start(temp, "profile").await;
    let source = core
        .add_account_password(args(
            "source@example.org",
            &source_root,
            LocalFormat::Maildir,
        ))
        .await
        .unwrap();
    let target = core
        .add_account_password(args("kept@example.org", &target_root, format))
        .await
        .unwrap();
    settle(&core, source.id).await;
    settle(&core, target.id).await;
    Setup {
        core,
        source: source.id,
        target: target.id,
        target_root,
        raw,
    }
}

#[tokio::test]
async fn an_empty_folder_becomes_a_new_local_store_in_every_format() {
    for (format, expect) in [
        (LocalFormat::Maildir, "cur"),
        (LocalFormat::Mh, ".mh_sequences"),
        (LocalFormat::Mbox, "INBOX"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("new-store");
        std::fs::create_dir_all(&root).unwrap();
        let core = start(temp.path(), "profile").await;
        let account = core
            .add_account_password(args("store@example.org", &root, format))
            .await
            .unwrap();
        settle(&core, account.id).await;
        assert!(root.join(expect).exists(), "{format:?}: {:?}", files(&root));
        let inbox = folder_id(&core, account.id, "INBOX").await;
        assert!(inbox > 0);
    }
    // A folder with something in it that is no mail store is still refused.
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("notes");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("todo.txt"), "buy milk").unwrap();
    let core = start(temp.path(), "profile").await;
    let error = core
        .add_account_password(args("notes@example.org", &root, LocalFormat::Maildir))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("no Maildir"), "{error}");
}

#[tokio::test]
async fn a_message_is_copied_with_its_attachment_and_the_source_stays() {
    let temp = tempfile::tempdir().unwrap();
    let s = setup(temp.path(), LocalFormat::Maildir).await;
    let inbox = folder_id(&s.core, s.target, "INBOX").await;
    let thread = thread_of(&s.core, s.source, "Report").await;

    let report = s
        .core
        .copy_threads_to_folder(vec![thread], inbox, false)
        .await
        .unwrap();
    assert_eq!(report.copied, 1, "{report:?}");
    assert_eq!(report.problem(), None);
    assert!(!report.source_removed);

    // The whole original is in the target folder, byte for byte, flags kept.
    let delivered = files(&s.target_root.join("cur"));
    assert_eq!(delivered.len(), 1, "{delivered:?}");
    assert!(delivered[0].ends_with(":2,FS"), "{}", delivered[0]);
    assert_eq!(
        std::fs::read_to_string(s.target_root.join("cur").join(&delivered[0])).unwrap(),
        s.raw
    );
    assert!(staged(temp.path(), "profile").is_empty());

    // It shows up in the target account, with its attachment, and the source
    // message is untouched.
    settle(&s.core, s.target).await;
    assert_eq!(
        found(&s.core, s.target, "Report").await,
        vec![("INBOX".to_owned(), true, true, true)]
    );
    assert_eq!(
        found(&s.core, s.source, "Report").await,
        vec![("INBOX".to_owned(), true, true, true)]
    );
}

#[tokio::test]
async fn a_move_trashes_the_source_after_the_copy() {
    let temp = tempfile::tempdir().unwrap();
    let s = setup(temp.path(), LocalFormat::Maildir).await;
    let inbox = folder_id(&s.core, s.target, "INBOX").await;
    let thread = thread_of(&s.core, s.source, "Report").await;

    let report = s
        .core
        .copy_threads_to_folder(vec![thread], inbox, true)
        .await
        .unwrap();
    assert_eq!(report.copied, 1, "{report:?}");
    assert!(report.source_removed);
    settle(&s.core, s.source).await;
    settle(&s.core, s.target).await;
    assert_eq!(found(&s.core, s.target, "Report").await.len(), 1);
    let source = found(&s.core, s.source, "Report").await;
    assert_eq!(source.len(), 1);
    assert_eq!(source[0].0, "Trash", "{source:?}");
    // The other message stays where it was.
    assert_eq!(found(&s.core, s.source, "Plain").await[0].0, "INBOX");
}

#[tokio::test]
async fn a_message_without_a_stored_original_is_downloaded_whole_by_its_account() {
    // IMAP and Gmail keep only the parts that were opened; their account is
    // asked for the whole message. A local account answers the same request
    // from its files, which exercises the same path.
    let temp = tempfile::tempdir().unwrap();
    let s = setup(temp.path(), LocalFormat::Maildir).await;
    let inbox = folder_id(&s.core, s.target, "INBOX").await;
    let thread = thread_of(&s.core, s.source, "Report").await;
    let source = s.source;
    s.core
        .db
        .write(move |conn| {
            conn.execute(
                "UPDATE messages SET raw_path = NULL WHERE account_id=?1 AND subject='Report'",
                [source],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let report = s
        .core
        .copy_threads_to_folder(vec![thread], inbox, false)
        .await
        .unwrap();
    assert_eq!(report.copied, 1, "{report:?}");
    let delivered = files(&s.target_root.join("cur"));
    assert_eq!(
        std::fs::read_to_string(s.target_root.join("cur").join(&delivered[0])).unwrap(),
        s.raw
    );
}

#[tokio::test]
async fn a_message_that_cannot_be_read_in_full_is_skipped_and_the_source_is_kept() {
    let temp = tempfile::tempdir().unwrap();
    let s = setup(temp.path(), LocalFormat::Maildir).await;
    let inbox = folder_id(&s.core, s.target, "INBOX").await;
    let thread = thread_of(&s.core, s.source, "Report").await;
    // The message's own file in the mail folder is gone (there is no second copy).
    std::fs::remove_file(temp.path().join("source/cur/1700000001.M1P1.host:2,FS")).unwrap();

    let report = s
        .core
        .copy_threads_to_folder(vec![thread], inbox, true)
        .await
        .unwrap();
    assert_eq!(report.copied, 0);
    assert_eq!(report.skipped.len(), 1, "{report:?}");
    assert!(report.skipped[0].contains("Report"), "{report:?}");
    assert!(!report.source_removed);
    assert!(report.problem().unwrap().contains("originals were kept"));
    // The message row is still there until the next scan notices the file.
    assert_eq!(found(&s.core, s.source, "Report").await[0].0, "INBOX");
    assert!(files(&s.target_root.join("cur")).is_empty());
}

#[tokio::test]
async fn a_copy_goes_into_mbox_and_mh_targets_too() {
    let temp = tempfile::tempdir().unwrap();
    let s = setup(temp.path(), LocalFormat::Mbox).await;
    let inbox = folder_id(&s.core, s.target, "INBOX").await;
    let thread = thread_of(&s.core, s.source, "Report").await;
    let report = s
        .core
        .copy_threads_to_folder(vec![thread], inbox, false)
        .await
        .unwrap();
    assert_eq!(report.copied, 1, "{report:?}");
    let mbox = std::fs::read_to_string(s.target_root.join("INBOX")).unwrap();
    assert!(mbox.starts_with("From "), "{mbox}");
    assert!(mbox.contains("Subject: Report"));
    assert!(mbox.contains(ATTACHMENT_B64));
    settle(&s.core, s.target).await;
    assert_eq!(found(&s.core, s.target, "Report").await.len(), 1);

    let temp = tempfile::tempdir().unwrap();
    let s = setup(temp.path(), LocalFormat::Mh).await;
    let inbox = folder_id(&s.core, s.target, "INBOX").await;
    let thread = thread_of(&s.core, s.source, "Report").await;
    let report = s
        .core
        .copy_threads_to_folder(vec![thread], inbox, false)
        .await
        .unwrap();
    assert_eq!(report.copied, 1, "{report:?}");
    assert_eq!(
        std::fs::read_to_string(s.target_root.join("1")).unwrap(),
        s.raw
    );
    settle(&s.core, s.target).await;
    assert_eq!(found(&s.core, s.target, "Report").await.len(), 1);
}

#[tokio::test]
async fn copies_into_a_missing_folder_or_within_a_move_are_refused() {
    let temp = tempfile::tempdir().unwrap();
    let s = setup(temp.path(), LocalFormat::Maildir).await;
    let thread = thread_of(&s.core, s.source, "Report").await;
    assert!(
        s.core
            .copy_threads_to_folder(vec![thread], 999_999, false)
            .await
            .is_err()
    );
    // Nothing to do is not an error.
    let inbox = folder_id(&s.core, s.target, "INBOX").await;
    assert_eq!(
        s.core
            .copy_threads_to_folder(Vec::new(), inbox, false)
            .await
            .unwrap(),
        Default::default()
    );
    // A "move" into the account the mail already lives in is left to Move.
    let own = folder_id(&s.core, s.source, "Trash").await;
    let report = s
        .core
        .copy_threads_to_folder(vec![thread], own, true)
        .await
        .unwrap();
    assert_eq!(report.copied, 0);
    assert_eq!(report.skipped.len(), 1);
    assert!(!report.source_removed);
    assert_eq!(found(&s.core, s.source, "Report").await[0].0, "INBOX");
}

#[tokio::test]
async fn a_failed_copy_can_be_retried_from_the_failed_changes() {
    let temp = tempfile::tempdir().unwrap();
    let s = setup(temp.path(), LocalFormat::Maildir).await;
    let inbox = folder_id(&s.core, s.target, "INBOX").await;
    // A queued copy whose staged file is not in the staging folder is refused
    // and named by its subject in the failed list.
    let outside = temp.path().join("outside.eml");
    std::fs::write(&outside, plain("Outside", "out", "not staged")).unwrap();
    let outside_path = outside.to_string_lossy().into_owned();
    let id: i64 = s
        .core
        .db
        .write(move |conn| {
            rustmail_core::db::repo::actions::enqueue(
                conn,
                s.target,
                "import_raw",
                None,
                None,
                &serde_json::json!({
                    "folderId": inbox,
                    "path": outside_path,
                    "subject": "Quarterly report",
                }),
                None,
            )
        })
        .await
        .unwrap();
    // Eight attempts, each waiting out its backoff, would take too long: put
    // the row straight into the failed state the worker would reach.
    s.core
        .db
        .write(move |conn| {
            conn.execute(
                "UPDATE pending_actions SET state='failed', last_error='the staged message is missing' WHERE id=?1",
                [id],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let list = s.core.failed_change_list(None, 10).await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].subject, "Quarterly report");
    assert_eq!(list[0].kind, "import_raw");

    // A real worker run refuses a path outside the staging folder.
    assert!(s.core.retry_failed_change(id).await.unwrap());
    for _ in 0..3 {
        settle(&s.core, s.target).await;
    }
    assert!(files(&s.target_root.join("cur")).is_empty());
    assert!(
        outside.exists(),
        "the file outside the staging folder is left alone"
    );
}

#[tokio::test]
async fn a_backup_restores_on_another_profile_with_labels_snoozes_and_flags() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("Maildir");
    make_maildir(&root);
    std::fs::write(
        root.join("cur/1700000001.M1P1.host:2,S"),
        plain("Read one", "r1", "already read"),
    )
    .unwrap();
    std::fs::write(
        root.join("new/1700000002.M2P1.host"),
        plain("Fresh one", "n1", "brand new"),
    )
    .unwrap();
    make_maildir(&root.join(".Projects.Alpha"));
    let alpha = with_attachment("Alpha plan", "a1");
    std::fs::write(
        root.join(".Projects.Alpha/cur/1700000003.M3P1.host:2,FS"),
        &alpha,
    )
    .unwrap();

    let core = start(temp.path(), "profile").await;
    let account = core
        .add_account_password(args("home@example.org", &root, LocalFormat::Maildir))
        .await
        .unwrap();
    settle(&core, account.id).await;
    let wake = rustmail_core::models::now_ms() + 3_600_000;
    let account_id = account.id;
    core.db
        .write(move |conn| {
            let (message, thread): (i64, i64) = conn.query_row(
                "SELECT id, thread_id FROM messages WHERE subject='Fresh one'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let label = rustmail_core::db::repo::labels::save(
                conn,
                None,
                "Keep",
                "#123456",
                1,
                Some(account_id),
            )?;
            rustmail_core::db::repo::labels::add_to_message(conn, message, label.id)?;
            rustmail_core::db::repo::snoozes::set(conn, thread, account_id, wake, None)?;
            Ok(())
        })
        .await
        .unwrap();

    // The destination must be new or empty and outside the mail folder.
    assert!(
        core.backup_local_account(account.id, root.join("backup"))
            .await
            .is_err()
    );
    let occupied = temp.path().join("occupied");
    std::fs::create_dir_all(&occupied).unwrap();
    std::fs::write(occupied.join("file"), "x").unwrap();
    assert!(
        core.backup_local_account(account.id, occupied)
            .await
            .is_err()
    );

    let backup = temp.path().join("backup");
    let report = core
        .backup_local_account(account.id, backup.clone())
        .await
        .unwrap();
    assert_eq!(report.files, 3, "{report:?}");
    assert_eq!(report.labelled_messages, 1);
    assert_eq!(report.snoozed_threads, 1);
    assert!(backup.join("rustmail-local-backup.json").is_file());
    let description = std::fs::read_to_string(backup.join("rustmail-local-backup.json")).unwrap();
    assert!(description.contains("home@example.org"));
    assert!(!description.contains(&root.to_string_lossy().into_owned()));
    assert_eq!(
        std::fs::read_to_string(backup.join("mail/.Projects.Alpha/cur/1700000003.M3P1.host:2,FS"))
            .unwrap(),
        alpha
    );

    // Another computer: a fresh profile.
    let other = start(temp.path(), "profile2").await;
    let target = temp.path().join("restored");
    assert!(
        other
            .restore_local_account(temp.path().join("occupied"), target.clone())
            .await
            .is_err(),
        "a folder that is no backup is refused"
    );
    let restored = other
        .restore_local_account(backup.clone(), target.clone())
        .await
        .unwrap();
    assert_eq!(restored.email, "home@example.org");
    settle(&other, restored.id).await;

    assert_eq!(files(&target.join("cur")), files(&root.join("cur")));
    assert_eq!(
        found(&other, restored.id, "Read one").await,
        vec![("INBOX".to_owned(), false, true, false)]
    );
    assert_eq!(
        found(&other, restored.id, "Fresh one").await,
        vec![("INBOX".to_owned(), false, false, false)]
    );
    let alpha_rows = found(&other, restored.id, "Alpha plan").await;
    assert_eq!(alpha_rows.len(), 1);
    assert!(alpha_rows[0].1, "the attachment came along");
    assert!(alpha_rows[0].3, "the star came along");

    let (labels, snoozed): (i64, Option<i64>) = other
        .db
        .read(|conn| {
            let labels = conn.query_row(
                "SELECT COUNT(*) FROM messages m JOIN message_labels ml ON ml.message_id=m.id
                 JOIN labels l ON l.id=ml.label_id
                 WHERE m.subject='Fresh one' AND l.name='Keep'",
                [],
                |r| r.get(0),
            )?;
            let snoozed = conn
                .query_row(
                    "SELECT s.wake_at FROM snoozes s JOIN messages m ON m.thread_id=s.thread_id
                     WHERE m.subject='Fresh one'",
                    [],
                    |r| r.get(0),
                )
                .ok();
            Ok((labels, snoozed))
        })
        .await
        .unwrap();
    assert_eq!(labels, 1, "the label came along");
    assert_eq!(snoozed, Some(wake), "the snooze came along");

    // The same address cannot be restored twice, nor into a used folder.
    let again = other
        .restore_local_account(backup.clone(), temp.path().join("restored-2"))
        .await
        .unwrap_err();
    assert!(again.to_string().contains("already exists"), "{again}");
    assert!(!temp.path().join("restored-2").join("cur").exists());
    let third = start(temp.path(), "profile3").await;
    let used = third
        .restore_local_account(backup, target)
        .await
        .unwrap_err();
    assert!(used.to_string().contains("new or empty"), "{used}");
}

#[tokio::test]
async fn a_single_mbox_file_account_backs_up_and_restores() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("all.mbox");
    std::fs::write(
        &file,
        format!(
            "From a@example.org Mon Jan  1 10:00:00 2024\n{}\n",
            plain("In the file", "m1", "text").replace("\r\n", "\n")
        ),
    )
    .unwrap();
    let core = start(temp.path(), "profile").await;
    let account = core
        .add_account_password(args("box@example.org", &file, LocalFormat::Mbox))
        .await
        .unwrap();
    settle(&core, account.id).await;
    let backup = temp.path().join("backup");
    let report = core
        .backup_local_account(account.id, backup.clone())
        .await
        .unwrap();
    assert_eq!(report.files, 1);
    let other = start(temp.path(), "profile2").await;
    let restored = other
        .restore_local_account(backup, temp.path().join("restored"))
        .await
        .unwrap();
    settle(&other, restored.id).await;
    assert_eq!(found(&other, restored.id, "In the file").await.len(), 1);
}

#[tokio::test]
async fn a_message_already_in_the_target_is_not_copied_again_and_the_move_finishes() {
    let temp = tempfile::tempdir().unwrap();
    let s = setup(temp.path(), LocalFormat::Maildir).await;
    let inbox = folder_id(&s.core, s.target, "INBOX").await;
    let thread = thread_of(&s.core, s.source, "Report").await;

    // A copy that was filed, then the app stopped before the Trash step.
    let first = s
        .core
        .copy_threads_to_folder(vec![thread], inbox, false)
        .await
        .unwrap();
    assert_eq!(first.copied, 1, "{first:?}");
    settle(&s.core, s.target).await;
    assert_eq!(found(&s.core, s.target, "Report").await.len(), 1);

    // Trying the move again files nothing twice but still finishes the move.
    let again = s
        .core
        .copy_threads_to_folder(vec![thread], inbox, true)
        .await
        .unwrap();
    assert_eq!((again.copied, again.already_there), (0, 1), "{again:?}");
    assert!(again.source_removed, "{again:?}");
    assert!(again.problem().is_none());
    settle(&s.core, s.source).await;
    settle(&s.core, s.target).await;
    assert_eq!(found(&s.core, s.target, "Report").await.len(), 1);
    assert_eq!(found(&s.core, s.source, "Report").await[0].0, "Trash");
}

#[tokio::test]
async fn the_folders_that_can_receive_a_copy_are_listed_by_account_and_name() {
    let temp = tempfile::tempdir().unwrap();
    let s = setup(temp.path(), LocalFormat::Maildir).await;
    let targets = s.core.local_copy_targets().await.unwrap();
    let inbox = folder_id(&s.core, s.target, "INBOX").await;
    let entry = targets
        .iter()
        .find(|target| target.folder_id == inbox)
        .expect("the kept account's inbox is offered");
    assert_eq!(entry.account_id, s.target);
    assert_eq!(entry.label, "kept@example.org / INBOX");
    // The source account is local too, so it is offered as well.
    assert!(targets.iter().any(|target| target.account_id == s.source));
}

#[tokio::test]
async fn tasks_linked_to_the_accounts_mail_travel_with_the_backup() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("Maildir");
    make_maildir(&root);
    std::fs::write(
        root.join("cur/1700000001.M1P1.host:2,S"),
        plain("Invoice", "inv", "please pay"),
    )
    .unwrap();
    let core = start(temp.path(), "profile").await;
    let account = core
        .add_account_password(args("home@example.org", &root, LocalFormat::Maildir))
        .await
        .unwrap();
    settle(&core, account.id).await;
    let project = core
        .task_project_create_default("Home".into())
        .await
        .unwrap()
        .id;
    let task = core
        .task_create(rustmail_core::tasks::NewTask {
            project_id: project,
            title: "Pay the invoice".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    core.task_link_add(
        task.id,
        rustmail_core::tasks::NewLink {
            kind: rustmail_core::tasks::LinkKind::MailReceived,
            account_email: Some("home@example.org".into()),
            thread_id: None,
            message_id: Some("inv@example.org".into()),
            event_uid: None,
            other_task_uid: None,
        },
    )
    .await
    .unwrap();
    // A task with no link to this account's mail stays behind.
    core.task_create(rustmail_core::tasks::NewTask {
        project_id: project,
        title: "Unrelated chore".into(),
        ..Default::default()
    })
    .await
    .unwrap();

    let backup = temp.path().join("backup");
    let report = core
        .backup_local_account(account.id, backup.clone())
        .await
        .unwrap();
    assert_eq!(report.tasks, 1, "{report:?}");
    assert!(backup.join("rustmail-local-tasks.json").is_file());
    let text = std::fs::read_to_string(backup.join("rustmail-local-tasks.json")).unwrap();
    assert!(text.contains("Pay the invoice") && !text.contains("Unrelated chore"));

    // Another profile gets the account, its mail and the task with its link.
    let other = start(temp.path(), "other-profile").await;
    let restored = other
        .restore_local_account(backup, temp.path().join("restored"))
        .await
        .unwrap();
    settle(&other, restored.id).await;
    let tasks = other
        .task_list(rustmail_core::tasks::TaskFilter {
            include_done: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let pay = tasks
        .iter()
        .find(|task| task.title == "Pay the invoice")
        .expect("the linked task came back");
    assert!(!tasks.iter().any(|task| task.title == "Unrelated chore"));
    let links = other.task_links(pay.id).await.unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].link.message_id.as_deref(), Some("inv@example.org"));
    // The link resolves to the restored message once the account was scanned.
    assert!(matches!(
        links[0].target,
        rustmail_core::tasks::LinkTarget::Mail { .. }
    ));
}

#[tokio::test]
async fn a_move_across_accounts_can_be_undone() {
    let temp = tempfile::tempdir().unwrap();
    let s = setup(temp.path(), LocalFormat::Maildir).await;
    let inbox = folder_id(&s.core, s.target, "INBOX").await;
    let thread = thread_of(&s.core, s.source, "Report").await;

    let report = s
        .core
        .copy_threads_to_folder(vec![thread], inbox, true)
        .await
        .unwrap();
    assert!(report.source_removed, "{report:?}");
    let undo = report.undo.clone().expect("a finished move can be undone");
    assert_eq!(undo.copies.len(), 1);
    settle(&s.core, s.source).await;
    settle(&s.core, s.target).await;
    assert_eq!(found(&s.core, s.source, "Report").await[0].0, "Trash");
    assert_eq!(found(&s.core, s.target, "Report").await[0].0, "INBOX");

    s.core.undo_move(undo).await.unwrap();
    settle(&s.core, s.source).await;
    settle(&s.core, s.target).await;
    // The original is back where it was, the copy is in the target's Trash.
    let source = found(&s.core, s.source, "Report").await;
    assert_eq!(source.len(), 1, "{source:?}");
    assert_eq!(source[0].0, "INBOX", "{source:?}");
    let target = found(&s.core, s.target, "Report").await;
    assert_eq!(target.len(), 1, "{target:?}");
    assert_eq!(target[0].0, "Trash", "{target:?}");
    // A copy is only reported for a move that finished.
    let copy_only = s
        .core
        .copy_threads_to_folder(
            vec![thread_of(&s.core, s.source, "Plain").await],
            inbox,
            false,
        )
        .await
        .unwrap();
    assert!(copy_only.undo.is_none());
}

#[tokio::test]
async fn discarding_a_failed_flag_or_move_undoes_it_here_and_other_changes_are_left() {
    let temp = tempfile::tempdir().unwrap();
    let s = setup(temp.path(), LocalFormat::Maildir).await;
    let (message, thread, inbox, trash) = s
        .core
        .db
        .read({
            let source = s.source;
            move |conn| {
                let (message, thread): (i64, i64) = conn.query_row(
                    "SELECT id, thread_id FROM messages WHERE account_id=?1 AND subject='Plain'",
                    [source],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                let inbox: i64 = conn.query_row(
                    "SELECT id FROM folders WHERE account_id=?1 AND imap_name='INBOX'",
                    [source],
                    |r| r.get(0),
                )?;
                let trash: i64 = conn.query_row(
                    "SELECT id FROM folders WHERE account_id=?1 AND role='trash'",
                    [source],
                    |r| r.get(0),
                )?;
                Ok((message, thread, inbox, trash))
            }
        })
        .await
        .unwrap();
    let source = s.source;
    // A failed "mark as read" (the message shows as read now), a failed move to
    // Trash (it shows in Trash now) and a failed label change.
    let (read_id, move_id, label_id): (i64, i64, i64) = s
        .core
        .db
        .write(move |conn| {
            conn.execute("UPDATE messages SET is_read = 1 WHERE id = ?1", [message])?;
            let read = rustmail_core::db::repo::actions::enqueue(
                conn,
                source,
                "mark_read",
                Some(message),
                Some(thread),
                &serde_json::json!({}),
                None,
            )?;
            conn.execute(
                "UPDATE messages SET folder_id = ?2, uid = NULL WHERE id = ?1",
                rusqlite::params![message, trash],
            )?;
            let moved = rustmail_core::db::repo::actions::enqueue(
                conn,
                source,
                "trash",
                Some(message),
                Some(thread),
                &serde_json::json!({
                    "srcFolderId": inbox,
                    "srcUid": null,
                    "targetFolderId": trash,
                }),
                None,
            )?;
            let label = rustmail_core::db::repo::actions::enqueue(
                conn,
                source,
                "add_label",
                Some(message),
                Some(thread),
                &serde_json::json!({}),
                None,
            )?;
            conn.execute(
                "UPDATE pending_actions SET state='failed', last_error='refused' WHERE id IN (?1, ?2, ?3)",
                rusqlite::params![read, moved, label],
            )?;
            Ok((read, moved, label))
        })
        .await
        .unwrap();

    let state = |core: Core| async move {
        core.db
            .read(move |conn| {
                Ok(conn.query_row(
                    "SELECT is_read, folder_id FROM messages WHERE id = ?1",
                    [message],
                    |r| Ok((r.get::<_, i64>(0)? != 0, r.get::<_, i64>(1)?)),
                )?)
            })
            .await
            .unwrap()
    };
    assert_eq!(state(s.core.clone()).await, (true, trash));

    // A label change cannot be undone here; the answer says so.
    assert_eq!(
        s.core
            .discard_failed_change_reverting(label_id)
            .await
            .unwrap(),
        Some(false)
    );
    assert_eq!(state(s.core.clone()).await, (true, trash));
    // The move goes back to the folder it came from.
    assert_eq!(
        s.core
            .discard_failed_change_reverting(move_id)
            .await
            .unwrap(),
        Some(true)
    );
    assert_eq!(state(s.core.clone()).await, (true, inbox));
    // The read mark is undone too.
    assert_eq!(
        s.core
            .discard_failed_change_reverting(read_id)
            .await
            .unwrap(),
        Some(true)
    );
    assert_eq!(state(s.core.clone()).await, (false, inbox));
    // A change that is no longer failed is not touched again.
    assert_eq!(
        s.core
            .discard_failed_change_reverting(read_id)
            .await
            .unwrap(),
        None
    );
}

/// (name, notes, favourite) of the contacts with this address.
async fn saved_contacts(core: &Core, email: &'static str) -> Vec<(String, String, bool)> {
    core.db
        .read(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT COALESCE(name, ''), notes, is_favorite FROM contacts
                 WHERE email = ?1 COLLATE NOCASE",
            )?;
            Ok(stmt
                .query_map([email], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? != 0))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn the_address_book_and_drafts_travel_with_a_local_backup() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("Maildir");
    make_maildir(&root);
    std::fs::write(
        root.join("cur/1700000001.M1P1.host:2,S"),
        plain("Invoice", "inv", "please pay"),
    )
    .unwrap();
    let core = start(temp.path(), "profile").await;
    let account = core
        .add_account_password(args("home@example.org", &root, LocalFormat::Maildir))
        .await
        .unwrap();
    settle(&core, account.id).await;

    // A saved contact, and a draft with an attachment.
    core.save_contact(rustmail_core::models::ContactRecord {
        id: 0,
        name: "Dana Reyes".into(),
        email: "dana@example.org".into(),
        phone: "555-0100".into(),
        company: "Reyes & Co".into(),
        job_title: String::new(),
        website: String::new(),
        birthday: String::new(),
        postal_address: String::new(),
        notes: "met at the fair".into(),
        tags: String::new(),
        is_favorite: true,
        interactions: 0,
        last_interacted: None,
        account_ids: Vec::new(),
        is_managed: true,
        extras: Default::default(),
        has_photo: false,
    })
    .await
    .unwrap();
    let attachment = temp.path().join("notes.txt");
    std::fs::write(&attachment, b"remember the milk").unwrap();
    core.save_draft(rustmail_core::models::SaveDraftArgs {
        draft_id: None,
        account_id: account.id,
        from: None,
        to: vec![rustmail_core::models::Address {
            name: Some("Dana".into()),
            email: "dana@example.org".into(),
        }],
        cc: Vec::new(),
        bcc: Vec::new(),
        subject: "Unfinished business".into(),
        body_text: "Dear Dana,".into(),
        body_html: None,
        mode: "new".into(),
        in_reply_to_message_id: None,
        attachments: vec![rustmail_core::models::DraftAttachmentIn {
            file_path: attachment.to_string_lossy().into_owned(),
            filename: "notes.txt".into(),
        }],
    })
    .await
    .unwrap();

    let backup = temp.path().join("backup");
    let report = core
        .backup_local_account(account.id, backup.clone())
        .await
        .unwrap();
    assert_eq!((report.contacts, report.drafts), (1, 1), "{report:?}");
    assert!(backup.join("rustmail-local-extras.json").is_file());
    assert!(backup.join("rustmail-local-drafts/0/0").is_file());

    // Another profile gets the contact and the draft with its attachment.
    let other = start(temp.path(), "other-profile").await;
    let restored = other
        .restore_local_account(backup, temp.path().join("restored"))
        .await
        .unwrap();
    settle(&other, restored.id).await;
    let contacts = saved_contacts(&other, "dana@example.org").await;
    assert_eq!(contacts.len(), 1, "{contacts:?}");
    assert_eq!(contacts[0].1, "met at the fair");
    assert!(contacts[0].2);
    let draft_ids: Vec<i64> = other
        .db
        .read(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id FROM messages WHERE account_id=?1 AND is_draft=1 ORDER BY id",
            )?;
            Ok(stmt
                .query_map([restored.id], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
        .unwrap();
    assert_eq!(draft_ids.len(), 1);
    let draft = other.get_draft(draft_ids[0]).await.unwrap();
    assert_eq!(draft.subject, "Unfinished business");
    assert_eq!(draft.body_text, "Dear Dana,");
    assert_eq!(draft.to[0].email, "dana@example.org");
    assert_eq!(draft.attachments.len(), 1);
    assert_eq!(draft.attachments[0].filename, "notes.txt");
    assert_eq!(
        std::fs::read(&draft.attachments[0].file_path).unwrap(),
        b"remember the milk"
    );

    // Restoring again into a profile that has the contact keeps that contact.
    let third = start(temp.path(), "third-profile").await;
    let mut kept = rustmail_core::models::ContactRecord {
        id: 0,
        name: "Dana (mine)".into(),
        email: "dana@example.org".into(),
        phone: String::new(),
        company: String::new(),
        job_title: String::new(),
        website: String::new(),
        birthday: String::new(),
        postal_address: String::new(),
        notes: "already here".into(),
        tags: String::new(),
        is_favorite: false,
        interactions: 0,
        last_interacted: None,
        account_ids: Vec::new(),
        is_managed: true,
        extras: Default::default(),
        has_photo: false,
    };
    kept.name = "Dana (mine)".into();
    third.save_contact(kept).await.unwrap();
    third
        .restore_local_account(temp.path().join("backup"), temp.path().join("restored3"))
        .await
        .unwrap();
    let after = saved_contacts(&third, "dana@example.org").await;
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].1, "already here");
}

#[tokio::test]
async fn events_of_the_local_calendar_travel_with_a_local_backup() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("Maildir");
    make_maildir(&root);
    let core = start(temp.path(), "profile").await;
    let account = core
        .add_account_password(args("home@example.org", &root, LocalFormat::Maildir))
        .await
        .unwrap();
    settle(&core, account.id).await;

    // One plain event, one weekly series with a reminder (both belong to no
    // account), and one event of an account that must stay out.
    let start_ms = 1_800_000_000_000_i64;
    let mut plain_event = rustmail_core::models::CreateEventArgs {
        account_id: 0,
        calendar_id: None,
        summary: "Dentist".into(),
        description: Some("bring the card".into()),
        location: Some("Main street".into()),
        join_url: None,
        starts_at: start_ms,
        ends_at: start_ms + 3_600_000,
        all_day: false,
        attendees: Vec::new(),
    };
    core.create_event(plain_event.clone()).await.unwrap();
    plain_event.summary = "Stand-up".into();
    plain_event.starts_at = start_ms + 86_400_000;
    plain_event.ends_at = start_ms + 86_400_000 + 900_000;
    let series = core.create_event(plain_event).await.unwrap();
    core.set_event_recurrence(series.id, Some("FREQ=WEEKLY;BYDAY=MO".into()))
        .await
        .unwrap();
    core.set_event_reminder(series.id, Some(15)).await.unwrap();

    let backup = temp.path().join("backup");
    let report = core
        .backup_local_account(account.id, backup.clone())
        .await
        .unwrap();
    assert_eq!(report.events, 2, "{report:?}");

    let other = start(temp.path(), "other-profile").await;
    other
        .restore_local_account(backup.clone(), temp.path().join("restored"))
        .await
        .unwrap();
    let window = (start_ms - 86_400_000, start_ms + 40 * 86_400_000);
    let events = other.list_events(window.0, window.1).await.unwrap();
    let dentist: Vec<_> = events
        .iter()
        .filter(|e| e.summary.as_deref() == Some("Dentist"))
        .collect();
    assert_eq!(dentist.len(), 1, "{events:?}");
    assert_eq!(dentist[0].location.as_deref(), Some("Main street"));
    assert_eq!(dentist[0].description.as_deref(), Some("bring the card"));
    assert_eq!(dentist[0].ends_at, Some(start_ms + 3_600_000));
    let standups: Vec<_> = events
        .iter()
        .filter(|e| e.summary.as_deref() == Some("Stand-up"))
        .collect();
    assert!(standups.len() > 1, "the series repeats: {events:?}");
    assert_eq!(standups[0].reminder_minutes, Some(15));
    assert!(standups[0].rrule.is_some());

    // Restoring into a profile that already has the event does not double it.
    let third = start(temp.path(), "third-profile").await;
    third
        .create_event(rustmail_core::models::CreateEventArgs {
            account_id: 0,
            calendar_id: None,
            summary: "Dentist".into(),
            description: None,
            location: None,
            join_url: None,
            starts_at: start_ms,
            ends_at: start_ms + 3_600_000,
            all_day: false,
            attendees: Vec::new(),
        })
        .await
        .unwrap();
    third
        .restore_local_account(backup, temp.path().join("restored3"))
        .await
        .unwrap();
    let events = third.list_events(window.0, window.1).await.unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|e| e.summary.as_deref() == Some("Dentist"))
            .count(),
        1
    );
}

#[tokio::test]
async fn mail_files_are_imported_once_into_a_local_folder() {
    let temp = tempfile::tempdir().unwrap();
    let s = setup(temp.path(), LocalFormat::Maildir).await;
    let inbox = folder_id(&s.core, s.target, "INBOX").await;

    let eml = temp.path().join("one.eml");
    std::fs::write(&eml, plain("From a file", "eml1", "hello")).unwrap();
    let mbox = temp.path().join("box.mbox");
    let mut text = String::new();
    for (subject, id, status) in [("Boxed one", "mb1", "RO"), ("Boxed two", "mb2", "")] {
        text.push_str("From alice@example.org Mon Jan  1 10:00:00 2024\n");
        text.push_str(&format!("Status: {status}\n"));
        text.push_str(&plain(subject, id, "From the box").replace("\r\n", "\n"));
        text.push('\n');
    }
    // The same message again, and a message that is also in the .eml.
    text.push_str("From alice@example.org Mon Jan  1 10:00:00 2024\n");
    text.push_str(&plain("Boxed one", "mb1", "dup").replace("\r\n", "\n"));
    text.push('\n');
    std::fs::write(&mbox, text).unwrap();
    let junk = temp.path().join("notes.txt");
    std::fs::write(&junk, "just some notes, not mail").unwrap();

    let report = s
        .core
        .import_mail_files(inbox, vec![eml.clone(), mbox.clone(), junk])
        .await
        .unwrap();
    assert_eq!(report.imported, 3, "{report:?}");
    assert_eq!(report.already_there, 1, "{report:?}");
    assert_eq!(report.skipped.len(), 1, "{report:?}");
    settle(&s.core, s.target).await;
    assert_eq!(found(&s.core, s.target, "From a file").await.len(), 1);
    assert_eq!(found(&s.core, s.target, "Boxed one").await.len(), 1);
    assert_eq!(found(&s.core, s.target, "Boxed two").await.len(), 1);

    // Importing the same files again files nothing.
    let again = s
        .core
        .import_mail_files(inbox, vec![eml, mbox])
        .await
        .unwrap();
    assert_eq!(again.imported, 0, "{again:?}");
    assert_eq!(again.already_there, 4, "{again:?}");
    settle(&s.core, s.target).await;
    assert_eq!(found(&s.core, s.target, "Boxed one").await.len(), 1);

    // A folder of a non-local account is refused.
    let source_inbox = folder_id(&s.core, s.source, "INBOX").await;
    assert!(
        s.core
            .import_mail_files(source_inbox, vec![temp.path().join("one.eml")])
            .await
            .is_ok(),
        "the source is a local account too"
    );
    assert!(
        s.core
            .import_mail_files(999_999, vec![temp.path().join("one.eml")])
            .await
            .is_err()
    );
    assert_eq!(
        s.core.import_mail_files(inbox, Vec::new()).await.unwrap(),
        Default::default()
    );
}

#[tokio::test]
async fn the_same_message_without_a_message_id_in_two_files_is_filed_once() {
    let temp = tempfile::tempdir().unwrap();
    let s = setup(temp.path(), LocalFormat::Maildir).await;
    let inbox = folder_id(&s.core, s.target, "INBOX").await;
    let raw = "From: Alice <alice@example.org>\r\nTo: me@example.org\r\nSubject: No id here\r\nDate: Mon, 01 Jan 2024 10:00:00 +0000\r\n\r\nbody\r\n";
    let (one, two) = (temp.path().join("a.eml"), temp.path().join("b.eml"));
    std::fs::write(&one, raw).unwrap();
    std::fs::write(&two, raw).unwrap();
    let report = s
        .core
        .import_mail_files(inbox, vec![one, two])
        .await
        .unwrap();
    assert_eq!(
        (report.imported, report.already_there),
        (1, 1),
        "{report:?}"
    );
    // Importing the same file again files nothing: the date, sender and
    // subject recognise it.
    let again = s
        .core
        .import_mail_files(inbox, vec![temp.path().join("a.eml")])
        .await
        .unwrap();
    assert_eq!((again.imported, again.already_there), (0, 1), "{again:?}");
}

#[tokio::test]
async fn marks_come_from_maildir_file_names_and_takeout_labels() {
    let temp = tempfile::tempdir().unwrap();
    let s = setup(temp.path(), LocalFormat::Maildir).await;
    let inbox = folder_id(&s.core, s.target, "INBOX").await;
    let message = |id: &str, extra: &str| {
        format!(
            "From: a@example.org\r\nTo: me@example.org\r\nSubject: {id}\r\nMessage-ID: <{id}@example.org>\r\n{extra}\r\nbody\r\n"
        )
    };
    let files = [
        ("1.M1.host:2,S", message("seen", "")),
        ("2.M1.host:2,", message("unseen", "")),
        ("3.M1.host:2,FS", message("flagged", "")),
        ("4.M1.host:2,ST", message("trashed", "")),
        ("plain.eml", message("plain", "")),
        (
            "takeout.eml",
            message("takeout", "X-Gmail-Labels: Inbox,Starred,\r\n Unread\r\n"),
        ),
    ];
    let mut paths = Vec::new();
    for (name, text) in &files {
        let path = temp.path().join(name);
        std::fs::write(&path, text).unwrap();
        paths.push(path);
    }
    // An mbox with one message the other program marked deleted.
    let mbox = temp.path().join("old.mbox");
    std::fs::write(
        &mbox,
        format!(
            "From a@x Mon Jan  1 00:00:00 2024\n{}\nFrom a@x Mon Jan  1 00:00:00 2024\nX-Status: D\n{}",
            message("mboxkept", "").replace("\r\n", "\n"),
            message("mboxgone", "").replace("\r\n", "\n"),
        ),
    )
    .unwrap();
    paths.push(mbox);
    let report = s.core.import_mail_files(inbox, paths).await.unwrap();
    assert_eq!((report.imported, report.expunged), (6, 2), "{report:?}");
    let marks = s
        .core
        .db
        .read(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT subject, is_read, is_starred FROM messages WHERE folder_id = ?1 ORDER BY subject",
            )?;
            let rows = stmt
                .query_map([inbox], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?, row.get::<_, bool>(2)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
        .unwrap();
    assert_eq!(
        marks,
        vec![
            ("flagged".to_owned(), true, true),
            ("mboxkept".to_owned(), false, false),
            ("plain".to_owned(), true, false),
            ("seen".to_owned(), true, false),
            ("takeout".to_owned(), false, true),
            ("unseen".to_owned(), false, false),
        ]
    );
}

fn plain_message(id: &str, extra: &str) -> String {
    format!(
        "From: a@example.org\nTo: me@example.org\nSubject: {id}\nMessage-ID: <{id}@example.org>\n{extra}\nbody of {id}\n"
    )
}

#[tokio::test]
async fn mail_inside_a_zip_archive_is_imported_with_its_marks() {
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    let temp = tempfile::tempdir().unwrap();
    let s = setup(temp.path(), LocalFormat::Maildir).await;
    let inbox = folder_id(&s.core, s.target, "INBOX").await;
    let zip_path = temp.path().join("takeout.zip");
    {
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&zip_path).unwrap());
        let deflated =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        let stored =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        let mbox = format!(
            "From a@x Mon Jan  1 00:00:00 2024\n{}\nFrom a@x Mon Jan  1 00:00:00 2024\n{}",
            plain_message("zip-one", "X-Gmail-Labels: Inbox,Unread"),
            plain_message("zip-two", "X-Gmail-Labels: Inbox,Starred"),
        );
        zip.start_file("Takeout/Mail/All mail.mbox", deflated)
            .unwrap();
        zip.write_all(mbox.as_bytes()).unwrap();
        zip.start_file("Takeout/Mail/readme.txt", stored).unwrap();
        zip.write_all(b"not mail").unwrap();
        zip.start_file("box/cur/1.M1.host:2,FS", stored).unwrap();
        zip.write_all(plain_message("zip-maildir", "").as_bytes())
            .unwrap();
        zip.start_file("loose/note.eml", deflated).unwrap();
        zip.write_all(plain_message("zip-eml", "").as_bytes())
            .unwrap();
        zip.finish().unwrap();
    }
    let broken = temp.path().join("broken.zip");
    std::fs::write(&broken, b"PK\x03\x04 this is not an archive").unwrap();
    let report = s
        .core
        .import_mail_files(inbox, vec![zip_path.clone(), broken])
        .await
        .unwrap();
    assert_eq!(report.imported, 4, "{report:?}");
    assert_eq!(
        report.skipped.len(),
        1,
        "the broken archive is reported: {report:?}"
    );
    assert!(report.skipped[0].starts_with("broken.zip"), "{report:?}");
    let marks = s
        .core
        .db
        .read(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT subject, is_read, is_starred FROM messages WHERE folder_id = ?1 ORDER BY subject",
            )?;
            let rows = stmt
                .query_map([inbox], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?, row.get::<_, bool>(2)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
        .unwrap();
    assert_eq!(
        marks,
        vec![
            ("zip-eml".to_owned(), true, false),
            ("zip-maildir".to_owned(), true, true),
            ("zip-one".to_owned(), false, false),
            ("zip-two".to_owned(), true, true),
        ]
    );
    // The same archive again changes nothing.
    let again = s
        .core
        .import_mail_files(inbox, vec![zip_path])
        .await
        .unwrap();
    assert_eq!((again.imported, again.already_there), (0, 4), "{again:?}");
}

#[tokio::test]
async fn a_long_mailbox_is_filed_in_steps_and_can_be_stopped() {
    use rustmail_core::mail_import::ImportControl;
    use std::sync::{Arc, Mutex};
    let temp = tempfile::tempdir().unwrap();
    let s = setup(temp.path(), LocalFormat::Maildir).await;
    let inbox = folder_id(&s.core, s.target, "INBOX").await;
    let mut mbox = String::new();
    for index in 0..110 {
        mbox.push_str("From a@x Mon Jan  1 00:00:00 2024\n");
        mbox.push_str(&plain_message(&format!("long-{index}"), ""));
        mbox.push('\n');
    }
    let path = temp.path().join("long.mbox");
    std::fs::write(&path, mbox).unwrap();

    // Stopped from the progress call after the first group.
    let steps: Arc<Mutex<Vec<usize>>> = Arc::default();
    let control = ImportControl::new();
    let stopper = control.clone();
    let seen_steps = Arc::clone(&steps);
    let control = control.with_batch(50).with_progress(move |report| {
        seen_steps.lock().unwrap().push(report.imported);
        stopper.cancel();
    });
    let stopped = s
        .core
        .import_mail_files_controlled(inbox, vec![path.clone()], &control)
        .await
        .unwrap();
    assert!(stopped.cancelled, "{stopped:?}");
    assert_eq!(stopped.imported, 50, "{stopped:?}");
    assert_eq!(*steps.lock().unwrap(), vec![50]);

    // Run again: the 500 are recognised, the rest is filed, in steps of 50.
    let steps: Arc<Mutex<Vec<usize>>> = Arc::default();
    let seen_steps = Arc::clone(&steps);
    let control = ImportControl::new()
        .with_batch(50)
        .with_progress(move |report| {
            seen_steps.lock().unwrap().push(report.imported);
        });
    let rest = s
        .core
        .import_mail_files_controlled(inbox, vec![path], &control)
        .await
        .unwrap();
    assert!(!rest.cancelled);
    assert_eq!((rest.imported, rest.already_there), (60, 50), "{rest:?}");
    // The 50 known messages, then 50 new ones, then the last 10.
    let steps = steps.lock().unwrap().clone();
    assert_eq!(steps, vec![0, 50, 60]);
}

/// A zip written by Python's `zipfile` (another program, not the crate that
/// reads it). Skipped when `python3` is not installed.
#[tokio::test]
async fn a_zip_written_by_python_is_read() {
    let temp = tempfile::tempdir().unwrap();
    let zip_path = temp.path().join("py.zip");
    let script = "import zipfile,sys\nz=zipfile.ZipFile(sys.argv[1],'w',zipfile.ZIP_DEFLATED)\n\
         m=lambda i:'From: a@example.org\\nTo: me@example.org\\nSubject: %s\\nMessage-ID: <%s@example.org>\\n\\nbody %s\\n'%(i,i,'x'*5000)\n\
         z.writestr('Mail/inbox.mbox','From a@x Mon Jan  1 00:00:00 2024\\n'+m('py-one')+'\\nFrom a@x Mon Jan  1 00:00:00 2024\\n'+m('py-two'))\n\
         z.writestr('Mail/cur/9.M1.h:2,S',m('py-three'))\nz.writestr('empty-dir/',b'')\nz.close()\n";
    let made = std::process::Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(&zip_path)
        .status();
    if !made.is_ok_and(|status| status.success()) {
        return;
    }
    let s = setup(temp.path(), LocalFormat::Maildir).await;
    let inbox = folder_id(&s.core, s.target, "INBOX").await;
    let report = s
        .core
        .import_mail_files(inbox, vec![zip_path])
        .await
        .unwrap();
    assert_eq!(
        (report.imported, report.skipped.len()),
        (3, 0),
        "{report:?}"
    );
}

/// Archives written by Python's `tarfile` (plain, gzip, a long name that needs
/// a pax header, and the GNU format with its long-name entry). Skipped when
/// `python3` is not installed.
#[tokio::test]
async fn tar_archives_written_by_python_are_read() {
    let temp = tempfile::tempdir().unwrap();
    let script = "import tarfile,sys,io\n\
         m=lambda i:('From: a@example.org\\nTo: me@example.org\\nSubject: %s\\nMessage-ID: <%s@example.org>\\n\\nbody %s\\n'%(i,i,'x'*3000)).encode()\n\
         def add(t,name,data):\n\
        \x20i=tarfile.TarInfo(name);i.size=len(data);t.addfile(i,io.BytesIO(data))\n\
         def build(path,mode,fmt,tag):\n\
        \x20t=tarfile.open(path,mode,format=fmt)\n\
        \x20add(t,'Takeout/Mail/All.mbox',b'From a@x Mon Jan  1 00:00:00 2024\\n'+m(tag+'-one')+b'\\nFrom a@x Mon Jan  1 00:00:00 2024\\n'+m(tag+'-two'))\n\
        \x20add(t,'box/cur/1.M1.h:2,S',m(tag+'-three'))\n\
        \x20add(t,'d'*60+'/'+'e'*60+'/note.eml',m(tag+'-long'))\n\
        \x20add(t,'readme.txt',b'not mail')\n\
        \x20t.close()\n\
         build(sys.argv[1]+'/plain.tar','w',tarfile.PAX_FORMAT,'plain')\n\
         build(sys.argv[1]+'/pax.tar.gz','w:gz',tarfile.PAX_FORMAT,'pax')\n\
         build(sys.argv[1]+'/gnu.tgz','w:gz',tarfile.GNU_FORMAT,'gnu')\n";
    let made = std::process::Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(temp.path())
        .status();
    if !made.is_ok_and(|status| status.success()) {
        return;
    }
    let s = setup(temp.path(), LocalFormat::Maildir).await;
    let inbox = folder_id(&s.core, s.target, "INBOX").await;
    let report = s
        .core
        .import_mail_files(
            inbox,
            vec![
                temp.path().join("plain.tar"),
                temp.path().join("pax.tar.gz"),
                temp.path().join("gnu.tgz"),
            ],
        )
        .await
        .unwrap();
    assert_eq!(
        (report.imported, report.skipped.len()),
        (12, 0),
        "{report:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn apple_mail_emlx_files_are_imported_with_their_marks() {
    let temp = tempfile::tempdir().unwrap();
    let s = setup(temp.path(), LocalFormat::Maildir).await;
    let inbox = folder_id(&s.core, s.target, "INBOX").await;
    let emlx = |subject: &str, id: &str, flags: u64| {
        let message = plain(subject, id, "from Apple Mail");
        let mut bytes = format!("{}\n{message}", message.len()).into_bytes();
        bytes.extend_from_slice(
            format!("<?xml version=\"1.0\"?>\n<plist version=\"1.0\"><dict><key>flags</key><integer>{flags}</integer></dict></plist>\n").as_bytes(),
        );
        bytes
    };
    let read = temp.path().join("1.emlx");
    let unread = temp.path().join("2.emlx");
    let deleted = temp.path().join("3.emlx");
    let partial = temp.path().join("4.partial.emlx");
    std::fs::write(&read, emlx("Apple read", "ap1", 1 | 16)).unwrap();
    std::fs::write(&unread, emlx("Apple unread", "ap2", 0)).unwrap();
    std::fs::write(&deleted, emlx("Apple deleted", "ap3", 2)).unwrap();
    std::fs::write(&partial, "5\nhello").unwrap();
    let report = s
        .core
        .import_mail_files(inbox, vec![read, unread, deleted, partial])
        .await
        .unwrap();
    assert_eq!(report.imported, 2, "{report:?}");
    assert_eq!(report.expunged, 1, "{report:?}");
    assert_eq!(report.skipped.len(), 1, "{report:?}");
    settle(&s.core, s.target).await;
    let read_rows = found(&s.core, s.target, "Apple read").await;
    assert_eq!(read_rows.len(), 1);
    // Read and flagged (bits 0 and 4); the other has neither.
    assert_eq!((read_rows[0].2, read_rows[0].3), (true, true));
    let unread_rows = found(&s.core, s.target, "Apple unread").await;
    assert_eq!(unread_rows.len(), 1);
    assert_eq!((unread_rows[0].2, unread_rows[0].3), (false, false));
    assert!(found(&s.core, s.target, "Apple deleted").await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_apple_mail_mailbox_folder_is_read_through_its_mbox_file() {
    let temp = tempfile::tempdir().unwrap();
    let s = setup(temp.path(), LocalFormat::Maildir).await;
    let inbox = folder_id(&s.core, s.target, "INBOX").await;
    let package = temp.path().join("Exported.mbox");
    std::fs::create_dir_all(&package).unwrap();
    let mut text = String::new();
    for (subject, id) in [("Package one", "pk1"), ("Package two", "pk2")] {
        text.push_str("From alice@example.org Mon Jan  1 10:00:00 2024\n");
        text.push_str(&plain(subject, id, "inside").replace("\r\n", "\n"));
        text.push('\n');
    }
    std::fs::write(package.join("mbox"), text).unwrap();
    // A folder with the same kind of name but nothing in it is named, not read.
    let empty = temp.path().join("Empty.mbox");
    std::fs::create_dir_all(&empty).unwrap();
    let report = s
        .core
        .import_mail_files(inbox, vec![package, empty])
        .await
        .unwrap();
    assert_eq!(report.imported, 2, "{report:?}");
    assert_eq!(report.skipped.len(), 1, "{report:?}");
    settle(&s.core, s.target).await;
    assert_eq!(found(&s.core, s.target, "Package one").await.len(), 1);
    assert_eq!(found(&s.core, s.target, "Package two").await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_last_trash_can_be_put_back_with_undo() {
    use rustmail_core::models::{ActionKind, PerformActionArgs};
    let temp = tempfile::tempdir().unwrap();
    let s = setup(temp.path(), LocalFormat::Maildir).await;
    let inbox = folder_id(&s.core, s.target, "INBOX").await;
    let file = temp.path().join("undo.eml");
    std::fs::write(&file, plain("Put me back", "undo1", "hello")).unwrap();
    s.core.import_mail_files(inbox, vec![file]).await.unwrap();
    settle(&s.core, s.target).await;
    let thread = thread_of(&s.core, s.target, "Put me back").await;
    assert_eq!(found(&s.core, s.target, "Put me back").await[0].0, "INBOX");

    s.core
        .perform_action(PerformActionArgs {
            kind: ActionKind::Trash,
            thread_ids: vec![thread],
            params: None,
        })
        .await
        .unwrap();
    settle(&s.core, s.target).await;
    let after_trash = found(&s.core, s.target, "Put me back").await;
    assert_ne!(after_trash[0].0, "INBOX", "{after_trash:?}");

    assert!(s.core.undo_last().await.unwrap());
    settle(&s.core, s.target).await;
    let back = found(&s.core, s.target, "Put me back").await;
    assert_eq!(back[0].0, "INBOX", "{back:?}");
    // The trash itself is not offered again; what the core would undo next is
    // the move back it queued (an undo of the undo), which the app never asks
    // for because its bar is closed by the press.
}
