//! Mail of an ActiveSync account against the in-process fake server: folders
//! and roles, paged `Sync`, incremental changes, a key the server forgot, a
//! folder list that changed, cut and whole bodies, servers without MIME,
//! attachments, queued actions (read, flag, move, delete, empty the trash),
//! sending (`SendMail`, `SmartReply`, a lost answer) and drafts.
//! Nothing here contacts a real server.

#[path = "support/eas_server.rs"]
mod eas_server;

use eas_server::EasServer;
use eas_server::mail::{Mail, SendBehavior};
use rustmail_core::Core;
use rustmail_core::accounts::secrets::DevelopmentFileCredentialStore;
use rustmail_core::activesync::{ActiveSyncSettings, AddActiveSyncAccountArgs};
use rustmail_core::config::Paths;
use rustmail_core::models::*;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const INBOX: &str = "5";
const DRAFTS: &str = "6";
const TRASH: &str = "7";
const PROJECTS: &str = "11";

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

/// A server, a profile and an account whose first cycle has run.
async fn account_with(
    temp: &Path,
    prepare: impl FnOnce(&mut eas_server::State),
) -> (EasServer, Core, i64) {
    let mut state = eas_server::State::new();
    prepare(&mut state);
    let server = EasServer::start_with(state).await;
    let core = start(temp).await;
    let account = core.add_activesync_account(args(&server)).await.unwrap();
    core.sync_now(Some(account.id)).await.unwrap();
    (server, core, account.id)
}

/// `(subject, folder role or name, read, starred)` of every stored message.
async fn rows(core: &Core) -> Vec<(String, String, bool, bool)> {
    core.db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT m.subject, COALESCE(f.role, f.imap_name), m.is_read, m.is_starred
                 FROM messages m JOIN folders f ON f.id = m.folder_id
                 ORDER BY m.subject, f.imap_name",
            )?;
            Ok(stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
        .unwrap()
}

async fn count_in(core: &Core, subject: &str) -> usize {
    rows(core)
        .await
        .iter()
        .filter(|row| row.0 == subject)
        .count()
}

async fn ids_of(core: &Core, subject: &'static str) -> (i64, i64) {
    core.db
        .read(move |conn| {
            Ok(conn.query_row(
                "SELECT id, thread_id FROM messages WHERE subject = ?1",
                [subject],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .await
        .unwrap()
}

async fn act(core: &Core, kind: ActionKind, thread: i64) {
    core.perform_action(PerformActionArgs {
        kind,
        thread_ids: vec![thread],
        params: None,
    })
    .await
    .unwrap();
}

async fn action_states(core: &Core) -> Vec<(String, String, Option<String>)> {
    core.db
        .read(|conn| {
            let mut stmt =
                conn.prepare("SELECT kind, state, last_error FROM pending_actions ORDER BY id")?;
            Ok(stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
        .unwrap()
}

fn seed_inbox(state: &mut eas_server::State, subjects: &[&str]) {
    for subject in subjects {
        state.mail_add(INBOX, Mail::new(subject));
    }
}

// ------------------------------------------------------------ folders, Sync

#[tokio::test]
async fn mail_folders_get_their_roles_and_calendar_and_contacts_are_left_out() {
    let temp = tempfile::tempdir().unwrap();
    let (_server, core, _id) = account_with(temp.path(), |state| {
        seed_inbox(state, &["One"]);
        state.mail_add(PROJECTS, Mail::new("Nested"));
    })
    .await;
    let folders = core.list_folders(None).await.unwrap();
    let mut names: Vec<(String, Option<String>)> = folders
        .iter()
        .map(|folder| (folder.imap_name.clone(), folder.role.clone()))
        .collect();
    names.sort();
    let has = |name: &str, role: Option<&str>| {
        names.iter().any(|(n, r)| n == name && r.as_deref() == role)
    };
    assert!(has("Inbox", Some("inbox")), "{names:?}");
    assert!(has("Drafts", Some("drafts")), "{names:?}");
    assert!(has("Deleted Items", Some("trash")), "{names:?}");
    assert!(has("Sent Items", Some("sent")), "{names:?}");
    assert!(has("Inbox/Projects", None), "{names:?}");
    assert!(
        !names
            .iter()
            .any(|(n, _)| n.contains("Calendar") || n.contains("Contacts"))
    );
    let rows = rows(&core).await;
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().any(|r| r.0 == "One" && r.1 == "inbox"));
    assert!(
        rows.iter()
            .any(|r| r.0 == "Nested" && r.1 == "Inbox/Projects")
    );
}

#[tokio::test]
async fn a_folder_is_read_page_by_page_and_the_second_read_asks_for_nothing_new() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, id) = account_with(temp.path(), |state| {
        state.mail.page_size = Some(3);
        for n in 0..8 {
            state.mail_add(INBOX, Mail::new(&format!("Mail {n}")));
        }
    })
    .await;
    assert_eq!(rows(&core).await.len(), 8);
    let syncs_after_first = server.state().commands_seen("Sync");
    // 1 key request + 3 pages for the Inbox, plus one request for each other mail folder.
    assert!(syncs_after_first >= 4, "{syncs_after_first}");
    // Nothing changed: no message is added again.
    core.sync_now(Some(id)).await.unwrap();
    assert_eq!(rows(&core).await.len(), 8);
    // The request told the server which bodies and filter to use.
    let options = server.state().mail.last_options.clone().unwrap();
    assert_eq!(options.0, vec!["4", "2", "1"]);
    // Six months is the default history: the protocol has no such filter, so
    // none is sent and older mail is dropped on this side.
    assert_eq!(options.1, None);
}

#[tokio::test]
async fn changes_arrive_incrementally_read_flag_new_and_deleted() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, id) = account_with(temp.path(), |state| {
        seed_inbox(state, &["Keep", "Gone", "Old"]);
    })
    .await;
    let gone = {
        let mut state = server.state();
        let items = state.mail_items(INBOX);
        let gone = items
            .iter()
            .find(|m| m.subject == "Gone")
            .unwrap()
            .id
            .clone();
        let keep = items
            .iter()
            .find(|m| m.subject == "Keep")
            .unwrap()
            .id
            .clone();
        state.mail_delete(INBOX, &gone);
        state.mail_set_read(INBOX, &keep, true);
        state.mail_add(INBOX, Mail::new("Fresh"));
        gone
    };
    let _ = gone;
    core.sync_now(Some(id)).await.unwrap();
    let rows = rows(&core).await;
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert!(rows.iter().any(|r| r.0 == "Keep" && r.2), "marked read");
    assert!(rows.iter().any(|r| r.0 == "Fresh"));
    assert!(!rows.iter().any(|r| r.0 == "Gone"));
}

#[tokio::test]
async fn a_sync_key_the_server_forgot_restarts_the_folder_without_duplicates() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, id) = account_with(temp.path(), |state| {
        seed_inbox(state, &["A", "B", "C"]);
    })
    .await;
    {
        let mut state = server.state();
        // One message disappeared and one arrived while the key was lost.
        let b = state
            .mail_items(INBOX)
            .iter()
            .find(|m| m.subject == "B")
            .unwrap()
            .id
            .clone();
        state.mail_delete(INBOX, &b);
        state.mail_add(INBOX, Mail::new("D"));
        state.mail.invalid_key_once.insert(INBOX.into());
    }
    core.sync_now(Some(id)).await.unwrap();
    let subjects: Vec<String> = rows(&core).await.into_iter().map(|r| r.0).collect();
    assert_eq!(subjects, vec!["A", "C", "D"], "no duplicate, B is gone");
}

#[tokio::test]
async fn a_list_of_folders_that_changed_is_read_again_and_the_sync_goes_on() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, id) = account_with(temp.path(), |state| seed_inbox(state, &["One"])).await;
    {
        let mut state = server.state();
        state.add_folder(eas_server::Folder::new("20", "0", "Receipts", 12));
        state.mail_add("20", Mail::new("Receipt"));
        state.mail_add(INBOX, Mail::new("Two"));
        state.mail.status_once.insert(INBOX.into(), "12".into());
    }
    core.sync_now(Some(id)).await.unwrap();
    let rows = rows(&core).await;
    assert!(rows.iter().any(|r| r.0 == "Two"), "{rows:?}");
    assert!(
        rows.iter().any(|r| r.0 == "Receipt" && r.1 == "Receipts"),
        "{rows:?}"
    );
}

#[tokio::test]
async fn a_folder_deleted_on_the_server_takes_its_cached_mail_with_it() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, id) = account_with(temp.path(), |state| {
        state.mail_add(PROJECTS, Mail::new("Nested"));
        seed_inbox(state, &["One"]);
    })
    .await;
    assert_eq!(count_in(&core, "Nested").await, 1);
    server.state().delete_folder(PROJECTS);
    core.sync_now(Some(id)).await.unwrap();
    assert_eq!(count_in(&core, "Nested").await, 0);
    assert_eq!(count_in(&core, "One").await, 1);
}

// ------------------------------------------------------------------- bodies

#[tokio::test]
async fn a_long_message_is_fetched_whole_and_a_short_one_needs_no_fetch() {
    let temp = tempfile::tempdir().unwrap();
    let long: String = "0123456789abcdef".repeat(40_000);
    let long_text = long.clone();
    let (server, core, _id) = account_with(temp.path(), move |state| {
        let mut mail = Mail::new("Long");
        mail.text = long_text;
        state.mail_add(INBOX, mail);
        seed_inbox(state, &["Short"]);
    })
    .await;
    assert_eq!(server.state().commands_seen("ItemOperations"), 1);
    let (message, _) = ids_of(&core, "Long").await;
    let detail = core.get_body(message).await.unwrap();
    assert!(detail.text_body.unwrap().len() >= long.len());
    let state: String = core
        .db
        .read(move |conn| {
            Ok(conn.query_row(
                "SELECT body_state FROM messages WHERE id = ?1",
                [message],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(state, "cached");
}

#[tokio::test]
async fn a_message_that_could_not_be_fetched_whole_keeps_its_cut_text_and_is_completed_when_opened()
{
    let temp = tempfile::tempdir().unwrap();
    let long: String = "0123456789abcdef".repeat(40_000);
    let long_text = long.clone();
    // The first cycle may not fetch: the item's fetch is refused by the server.
    let server = {
        let mut state = eas_server::State::new();
        let mut mail = Mail::new("Long");
        mail.text = long_text;
        state.mail_add(INBOX, mail);
        state.mail.fetch_fails = true;
        EasServer::start_with(state).await
    };
    let core = start(temp.path()).await;
    let account = core.add_activesync_account(args(&server)).await.unwrap();
    core.sync_now(Some(account.id)).await.unwrap();
    let (message, _) = ids_of(&core, "Long").await;
    let before = core.get_body(message).await.unwrap();
    let cut = before.text_body.clone().unwrap_or_default();
    assert!(cut.len() < long.len(), "cut: {}", cut.len());
    assert!(cut.contains("rest stays on the server"));
    // The server can be reached again: opening the message reads the rest.
    server.state().mail.fetch_fails = false;
    core.get_body(message).await.unwrap();
    let mut whole = 0;
    for _ in 0..100 {
        let detail = core.get_body(message).await.unwrap();
        whole = detail.text_body.map_or(0, |text| text.len());
        if whole >= long.len() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(whole >= long.len(), "whole: {whole}");
}

#[tokio::test]
async fn a_server_without_mime_gives_a_message_made_from_its_fields_with_its_attachments() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, _id) = account_with(temp.path(), |state| {
        state.mail.supports_mime = false;
        let mut mail = Mail::new("Plain server").with_attachment("notes.txt", b"attachment bytes");
        mail.html = Some("<p>html body</p>".into());
        state.mail_add(INBOX, mail);
    })
    .await;
    let (message, _) = ids_of(&core, "Plain server").await;
    let detail = core.get_body(message).await.unwrap();
    assert!(
        detail
            .html_body
            .as_deref()
            .unwrap_or("")
            .contains("html body")
    );
    let attachments: Vec<(String, i64)> = core
        .db
        .read(move |conn| {
            let mut stmt =
                conn.prepare("SELECT filename, size FROM attachments WHERE message_id = ?1")?;
            Ok(stmt
                .query_map([message], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
        .unwrap();
    assert_eq!(attachments.len(), 1, "{attachments:?}");
    assert_eq!(attachments[0].0, "notes.txt");
    assert!(
        server.state().commands_seen("ItemOperations") >= 1,
        "the attachment was fetched"
    );
    let message_id: String = core
        .db
        .read(move |conn| {
            Ok(conn.query_row(
                "SELECT message_id FROM messages WHERE id = ?1",
                [message],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert!(message_id.ends_with("@activesync.invalid"), "{message_id}");
}

#[tokio::test]
async fn attachments_of_a_mime_message_are_listed() {
    let temp = tempfile::tempdir().unwrap();
    let (_server, core, _id) = account_with(temp.path(), |state| {
        state.mail_add(
            INBOX,
            Mail::new("With file").with_attachment("report.pdf", b"%PDF-fake"),
        );
    })
    .await;
    let (message, _) = ids_of(&core, "With file").await;
    let names: Vec<String> = core
        .db
        .read(move |conn| {
            let mut stmt =
                conn.prepare("SELECT filename FROM attachments WHERE message_id = ?1")?;
            Ok(stmt
                .query_map([message], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
        .unwrap();
    assert_eq!(names, vec!["report.pdf"]);
}

// ------------------------------------------------------------------ actions

#[tokio::test]
async fn read_flag_and_move_actions_reach_the_server_and_nothing_is_duplicated() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, id) =
        account_with(temp.path(), |state| seed_inbox(state, &["One", "Two"])).await;
    let (_, one) = ids_of(&core, "One").await;
    act(&core, ActionKind::MarkRead, one).await;
    act(&core, ActionKind::Star, one).await;
    act(&core, ActionKind::Trash, one).await;
    core.sync_now(Some(id)).await.unwrap();
    {
        let mut state = server.state();
        assert_eq!(state.mail_count(INBOX), 1);
        let trash = state.mail_items(TRASH);
        assert_eq!(trash.len(), 1);
        assert_eq!(trash[0].subject, "One");
        assert!(
            trash[0].read,
            "read state reached the server before the move"
        );
        assert!(trash[0].flagged, "so did the flag");
        assert_eq!(state.mail.moves.len(), 1);
    }
    // The next read links the moved message again instead of adding a copy.
    core.sync_now(Some(id)).await.unwrap();
    let rows = rows(&core).await;
    assert_eq!(rows.iter().filter(|r| r.0 == "One").count(), 1, "{rows:?}");
    assert_eq!(rows.iter().find(|r| r.0 == "One").unwrap().1, "trash");
    assert!(
        action_states(&core).await.iter().all(|a| a.1 == "done"),
        "{:?}",
        action_states(&core).await
    );
}

#[tokio::test]
async fn a_change_waiting_in_the_queue_is_not_overwritten_by_the_server() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, id) = account_with(temp.path(), |state| seed_inbox(state, &["One"])).await;
    let (_, thread) = ids_of(&core, "One").await;
    // The server reports "unread" while the user's "read" is still queued.
    core.perform_action(PerformActionArgs {
        kind: ActionKind::MarkRead,
        thread_ids: vec![thread],
        params: None,
    })
    .await
    .unwrap();
    core.sync_now(Some(id)).await.unwrap();
    let sent_change = server
        .state()
        .mail
        .client_commands
        .iter()
        .any(|c| c.1 == "Change");
    assert!(sent_change);
    assert!(rows(&core).await.iter().any(|r| r.0 == "One" && r.2));
}

#[tokio::test]
async fn delete_permanently_and_empty_the_trash_remove_the_server_copies() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, id) = account_with(temp.path(), |state| {
        seed_inbox(state, &["Doomed"]);
        state.mail_add(TRASH, Mail::new("Old trash"));
        state.mail_add(TRASH, Mail::new("More trash"));
    })
    .await;
    let (_, doomed) = ids_of(&core, "Doomed").await;
    act(&core, ActionKind::Trash, doomed).await;
    core.sync_now(Some(id)).await.unwrap();
    assert_eq!(server.state().mail_count(TRASH), 3);
    // Permanent deletion of one message: the server is told not to keep it.
    let (_, old) = ids_of(&core, "Old trash").await;
    act(&core, ActionKind::DeletePermanently, old).await;
    core.sync_now(Some(id)).await.unwrap();
    {
        let mut state = server.state();
        assert_eq!(state.mail_count(TRASH), 2);
        assert_eq!(
            state.mail.delete_modes,
            vec![false],
            "not a move to Deleted Items"
        );
    }
    assert_eq!(count_in(&core, "Old trash").await, 0);
    // Emptying the trash uses the folder command.
    core.empty_trash(Some(id)).await.unwrap();
    core.sync_now(Some(id)).await.unwrap();
    assert_eq!(server.state().mail.empty_trash_calls, 1);
    assert_eq!(server.state().mail_count(TRASH), 0);
    assert_eq!(count_in(&core, "Doomed").await, 0);
}

#[tokio::test]
async fn labels_cannot_be_kept_on_the_server_and_fail_at_once_with_the_reason() {
    let temp = tempfile::tempdir().unwrap();
    let (_server, core, id) = account_with(temp.path(), |state| seed_inbox(state, &["One"])).await;
    let (message, _) = ids_of(&core, "One").await;
    core.db
        .write(move |conn| {
            rustmail_core::db::repo::actions::enqueue(
                conn,
                id,
                "add_label",
                Some(message),
                None,
                &serde_json::json!({ "keyword": "x" }),
                None,
            )?;
            Ok(())
        })
        .await
        .unwrap();
    core.sync_now(Some(id)).await.unwrap();
    let states = action_states(&core).await;
    let label = states.iter().find(|a| a.0 == "add_label").unwrap();
    assert_eq!(label.1, "failed");
    assert!(
        label
            .2
            .as_deref()
            .unwrap_or("")
            .contains("Labels are not kept")
    );
}

// ------------------------------------------------------------------ sending

async fn draft(
    core: &Core,
    account_id: i64,
    subject: &str,
    mode: &str,
    parent: Option<i64>,
) -> i64 {
    core.save_draft(SaveDraftArgs {
        draft_id: None,
        account_id,
        from: None,
        to: vec![Address {
            name: None,
            email: "to@example.com".into(),
        }],
        cc: vec![],
        bcc: vec![],
        subject: subject.into(),
        body_text: "hello".into(),
        body_html: None,
        mode: mode.into(),
        in_reply_to_message_id: parent,
        attachments: vec![],
    })
    .await
    .unwrap()
}

async fn send(core: &Core, draft: i64) -> Result<(), rustmail_core::error::CoreError> {
    let queued = core
        .queue_send(QueueSendArgs {
            draft_id: draft,
            send_at: None,
        })
        .await
        .unwrap();
    core.wait_for_send(queued.action_id).await
}

#[tokio::test]
async fn a_message_goes_out_with_sendmail_and_the_servers_copy_is_adopted_not_duplicated() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, id) = account_with(temp.path(), |_| {}).await;
    let message = draft(&core, id, "Outgoing", "new", None).await;
    send(&core, message).await.unwrap();
    {
        let state = server.state();
        assert_eq!(state.mail.sent.len(), 1);
        let sent = &state.mail.sent[0];
        assert_eq!(sent.command, "SendMail");
        assert!(sent.save_in_sent, "the server files the Sent Items copy");
        let raw = String::from_utf8_lossy(&sent.raw);
        assert!(
            raw.contains("Subject: Outgoing") && raw.contains("to@example.com"),
            "{raw}"
        );
    }
    // No append-to-Sent action: the server filed its own copy.
    let appends: i64 = core
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM pending_actions WHERE kind = 'append_sent'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(appends, 0);
    core.sync_now(Some(id)).await.unwrap();
    let rows = rows(&core).await;
    assert_eq!(
        rows.iter().filter(|r| r.0 == "Outgoing").count(),
        1,
        "{rows:?}"
    );
    assert_eq!(rows.iter().find(|r| r.0 == "Outgoing").unwrap().1, "sent");
}

#[tokio::test]
async fn an_answer_uses_smartreply_with_the_original_as_its_source() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, id) =
        account_with(temp.path(), |state| seed_inbox(state, &["Question"])).await;
    let (parent, _) = ids_of(&core, "Question").await;
    let message = draft(&core, id, "Re: Question", "reply", Some(parent)).await;
    send(&core, message).await.unwrap();
    let state = server.state();
    let sent = &state.mail.sent[0];
    assert_eq!(sent.command, "SmartReply");
    let (folder, item) = sent.source.clone().unwrap();
    assert_eq!(folder, INBOX);
    assert!(item.starts_with("5:"), "{item}");
}

#[tokio::test]
async fn a_lost_answer_is_settled_by_sent_items_and_never_sent_twice() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, id) = account_with(temp.path(), |state| {
        state.mail.send_behavior = SendBehavior::LoseAnswerKeepCopy;
    })
    .await;
    let message = draft(&core, id, "Lost answer", "new", None).await;
    send(&core, message).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        server.state().commands_seen("SendMail"),
        1,
        "not sent again"
    );
    assert_eq!(server.state().mail.sent.len(), 1);
    core.sync_now(Some(id)).await.unwrap();
    assert_eq!(count_in(&core, "Lost answer").await, 1);
}

#[tokio::test]
async fn a_lost_answer_without_a_sent_copy_stays_uncertain_and_is_not_repeated() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, id) = account_with(temp.path(), |state| {
        state.mail.send_behavior = SendBehavior::LoseAnswerNoCopy;
    })
    .await;
    let message = draft(&core, id, "Unproven", "new", None).await;
    let error = send(&core, message).await.unwrap_err().to_string();
    assert!(error.contains("not sent again automatically"), "{error}");
    tokio::time::sleep(Duration::from_secs(1)).await;
    core.sync_now(Some(id)).await.unwrap();
    assert_eq!(
        server.state().commands_seen("SendMail"),
        1,
        "never repeated by itself"
    );
}

#[tokio::test]
async fn a_refused_send_is_reported_and_nothing_is_kept_on_the_server() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, id) = account_with(temp.path(), |state| {
        state.mail.send_behavior = SendBehavior::Refuse("120".into());
    })
    .await;
    let message = draft(&core, id, "Refused", "new", None).await;
    let error = send(&core, message).await.unwrap_err().to_string();
    assert!(error.contains("send status 120"), "{error}");
    assert!(server.state().mail.sent.is_empty());
}

#[tokio::test]
async fn an_old_protocol_cannot_send_and_says_so() {
    let temp = tempfile::tempdir().unwrap();
    let (_server, core, id) = account_with(temp.path(), |state| {
        state.versions = "12.1".into();
    })
    .await;
    let message = draft(&core, id, "Too old", "new", None).await;
    let error = send(&core, message).await.unwrap_err().to_string();
    assert!(error.contains("14.0 or newer"), "{error}");
}

// ------------------------------------------------------------------- drafts

#[tokio::test]
async fn a_draft_is_stored_on_a_16_server_replaced_when_edited_and_removed_when_deleted() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, id) = account_with(temp.path(), |state| {
        state.versions = "16.1".into();
    })
    .await;
    let message = draft(&core, id, "Draft one", "new", None).await;
    core.sync_now(Some(id)).await.unwrap();
    assert_eq!(server.state().mail_count(DRAFTS), 1);
    // An edit replaces the server copy.
    core.save_draft(SaveDraftArgs {
        draft_id: Some(message),
        account_id: id,
        from: None,
        to: vec![Address {
            name: None,
            email: "to@example.com".into(),
        }],
        cc: vec![],
        bcc: vec![],
        subject: "Draft two".into(),
        body_text: "changed".into(),
        body_html: None,
        mode: "new".into(),
        in_reply_to_message_id: None,
        attachments: vec![],
    })
    .await
    .unwrap();
    core.sync_now(Some(id)).await.unwrap();
    {
        let mut state = server.state();
        let items = state.mail_items(DRAFTS);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].subject, "Draft two");
    }
    assert_eq!(
        count_in(&core, "Draft two").await,
        1,
        "the server copy is not a second draft"
    );
    core.delete_draft(message).await.unwrap();
    core.sync_now(Some(id)).await.unwrap();
    let left = server.state().mail_count(DRAFTS);
    assert_eq!(left, 0, "{:?}", action_states(&core).await);
}

#[tokio::test]
async fn a_draft_stays_on_this_computer_with_a_14_server() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, id) = account_with(temp.path(), |_| {}).await;
    draft(&core, id, "Local only", "new", None).await;
    core.sync_now(Some(id)).await.unwrap();
    assert_eq!(server.state().mail_count(DRAFTS), 0);
    assert_eq!(count_in(&core, "Local only").await, 1);
}

#[tokio::test]
async fn mail_older_than_the_accounts_history_is_not_kept() {
    let temp = tempfile::tempdir().unwrap();
    let (_server, core, _id) = account_with(temp.path(), |state| {
        let mut old = Mail::new("Ancient");
        old.date = "2020-01-02T03:04:05.000Z".into();
        state.mail_add(INBOX, old);
        let mut recent = Mail::new("Recent");
        recent.date = chrono::Utc::now()
            .format("%Y-%m-%dT%H:%M:%S.000Z")
            .to_string();
        state.mail_add(INBOX, recent);
    })
    .await;
    let subjects: Vec<String> = rows(&core).await.into_iter().map(|r| r.0).collect();
    assert_eq!(subjects, vec!["Recent"]);
}
