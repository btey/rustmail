//! The mail list without conversations (Flectar Mail's "conversation view"
//! switched off): a row per message, and actions that change one message.

use rustmail_core::models::{ActionKind, ActionParams, MailGrouping, View};
use rustmail_core::{Core, config::Paths};

/// Thread 1 holds three messages (two in the inbox, one in Trash), thread 2
/// one message in the inbox. Dates grow with the message id.
async fn mailbox() -> (tempfile::TempDir, Core) {
    let temp = tempfile::tempdir().unwrap();
    let core = Core::start(Paths::for_tests(temp.path())).await.unwrap();
    core.db
        .write(|conn| {
            conn.execute_batch(
                "INSERT INTO accounts(id,email,provider,auth_kind,username,imap_host,imap_port,smtp_host,smtp_port,created_at) VALUES (1,'me@example.org','imap','password','me','127.0.0.1',1,'127.0.0.1',1,0);
                 INSERT INTO folders (id,account_id,imap_name,role) VALUES (1,1,'INBOX','inbox'),(2,1,'Trash','trash'),(3,1,'Archive','archive');
                 INSERT INTO threads (id,account_id,subject_norm,last_message_at,message_count,unread_count) VALUES (1,1,'plan',300,3,2),(2,1,'lunch',400,1,1);",
            )?;
            for (id, thread, folder, date, read, starred) in [
                (1, 1, 1, 100, 0, 0),
                (2, 1, 1, 200, 1, 1),
                (3, 1, 2, 300, 0, 0),
                (4, 2, 1, 400, 0, 0),
            ] {
                conn.execute(
                    "INSERT INTO messages (id,account_id,thread_id,folder_id,uid,subject,from_name,from_addr,to_json,date,is_read,is_starred,body_state)
                     VALUES (?1,1,?2,?3,?1,'S' || ?1,'Eve','eve@example.net','[]',?4,?5,?6,'cached')",
                    rusqlite::params![id, thread, folder, date, read, starred],
                )?;
            }
            Ok(())
        })
        .await
        .unwrap();
    (temp, core)
}

async fn ids(core: &Core, view: View, folder: Option<i64>) -> Vec<i64> {
    core.list_messages(view, None, None, None, folder, (None, 50))
        .await
        .unwrap()
        .messages
        .iter()
        .map(|message| message.id)
        .collect()
}

#[tokio::test]
async fn the_setting_chooses_the_grouping_and_conversations_are_the_default() {
    let (_temp, core) = mailbox().await;
    let settings = core.get_settings().await.unwrap();
    assert!(settings.conversation_view);
    assert_eq!(settings.mail_grouping(), MailGrouping::Conversations);
    let mut off = settings;
    off.conversation_view = false;
    assert_eq!(off.mail_grouping(), MailGrouping::Messages);
}

#[tokio::test]
async fn a_message_list_has_a_row_per_message_where_the_conversation_list_has_one() {
    let (_temp, core) = mailbox().await;
    // Conversations: both threads are in the inbox.
    let threads = core
        .list_threads(View::Inbox, None, None, None, None, (None, 50))
        .await
        .unwrap();
    assert_eq!(threads.threads.len(), 2);
    // Messages: three are in the inbox itself, newest first; the one in Trash
    // is not, though its conversation is.
    assert_eq!(ids(&core, View::Inbox, None).await, [4, 2, 1]);
    assert_eq!(ids(&core, View::Trash, None).await, [3]);
    assert_eq!(ids(&core, View::Starred, None).await, [2]);
    assert_eq!(ids(&core, View::All, None).await, [4, 3, 2, 1]);
    assert_eq!(ids(&core, View::Inbox, Some(2)).await, Vec::<i64>::new());
    assert_eq!(ids(&core, View::All, Some(2)).await, [3]);
    assert_eq!(
        core.count_messages(View::Inbox, None, None, None, None)
            .await
            .unwrap(),
        3
    );
    // A row says which conversation it belongs to.
    let page = core
        .list_messages(View::All, None, None, None, None, (None, 50))
        .await
        .unwrap();
    assert_eq!(page.messages[0].thread_id, 2);
    assert_eq!(page.messages[1].thread_id, 1);
    assert!(page.messages.iter().find(|m| m.id == 2).unwrap().is_starred);
    assert!(!page.messages.iter().find(|m| m.id == 1).unwrap().is_read);
}

#[tokio::test]
async fn message_pages_continue_from_the_cursor_without_repeats() {
    let (_temp, core) = mailbox().await;
    let first = core
        .list_messages(View::All, None, None, None, None, (None, 3))
        .await
        .unwrap();
    assert_eq!(
        first.messages.iter().map(|m| m.id).collect::<Vec<_>>(),
        [4, 3, 2]
    );
    let cursor = first.next_cursor.expect("more to read");
    let second = core
        .list_messages(View::All, None, None, None, None, (Some(cursor), 3))
        .await
        .unwrap();
    assert_eq!(
        second.messages.iter().map(|m| m.id).collect::<Vec<_>>(),
        [1]
    );
    assert!(second.next_cursor.is_none());
}

async fn queued_payloads(core: &Core) -> Vec<(String, serde_json::Value)> {
    core.db
        .read(|conn| {
            let mut stmt = conn.prepare("SELECT kind, payload FROM pending_actions ORDER BY id")?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        serde_json::from_str(&row.get::<_, String>(1)?).unwrap(),
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn an_action_on_one_message_leaves_the_rest_of_its_conversation_alone() {
    let (_temp, core) = mailbox().await;
    // Reading message 1 does not read message 3 of the same conversation.
    core.perform_message_action(ActionKind::MarkRead, vec![1], None)
        .await
        .unwrap();
    let state = core
        .db
        .read(|conn| {
            Ok(conn
                .prepare("SELECT id, is_read FROM messages WHERE thread_id = 1 ORDER BY id")?
                .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
        .unwrap();
    assert_eq!(state, [(1, 1), (2, 1), (3, 0)]);

    // Archiving message 2 moves it alone; message 1 stays in the inbox.
    core.perform_message_action(ActionKind::Archive, vec![2], None)
        .await
        .unwrap();
    assert_eq!(ids(&core, View::Inbox, None).await, [4, 1]);
    assert_eq!(ids(&core, View::Done, None).await, [2]);

    // What was queued says it is for the message, so a provider that acts on
    // whole conversations (Gmail) does not.
    let queued = queued_payloads(&core).await;
    assert!(!queued.is_empty());
    assert!(
        queued
            .iter()
            .all(|(_, payload)| payload["messageOnly"] == true),
        "{queued:?}"
    );

    // The same action on the conversation is not marked.
    core.perform_action(rustmail_core::models::PerformActionArgs {
        kind: ActionKind::Star,
        thread_ids: vec![2],
        params: None,
    })
    .await
    .unwrap();
    let queued = queued_payloads(&core).await;
    let star = queued.iter().find(|(kind, _)| kind == "star").unwrap();
    assert!(star.1.get("messageOnly").is_none(), "{star:?}");
}

#[tokio::test]
async fn messages_of_several_conversations_are_acted_on_together() {
    let (_temp, core) = mailbox().await;
    let moved = core
        .perform_message_action(
            ActionKind::Move,
            vec![1, 4],
            Some(ActionParams {
                wake_at: None,
                target_folder_id: Some(3),
                label_id: None,
            }),
        )
        .await
        .unwrap();
    assert_eq!(moved.action_ids.len(), 2);
    assert_eq!(ids(&core, View::Inbox, None).await, [2]);
    // A message that is gone is skipped, not an error.
    core.perform_message_action(ActionKind::MarkRead, vec![999], None)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_search_can_list_each_matching_message_and_page_through_them() {
    let (_temp, core) = mailbox().await;
    // Conversations: the matching messages are in two threads.
    let threads = core
        .search_chronological_page("from:eve".into(), None, None, 50)
        .await
        .unwrap();
    assert_eq!(threads.threads.len(), 2);

    // Mail in Trash is left out of a search, as in the conversation list.
    let first = core
        .search_chronological_messages("from:eve".into(), None, None, 2)
        .await
        .unwrap();
    assert_eq!(
        first.messages.iter().map(|m| m.id).collect::<Vec<_>>(),
        [4, 2]
    );
    let cursor = first.next_cursor.expect("one more");
    let second = core
        .search_chronological_messages("from:eve".into(), None, Some(cursor), 2)
        .await
        .unwrap();
    assert_eq!(
        second.messages.iter().map(|m| m.id).collect::<Vec<_>>(),
        [1]
    );
    assert!(second.next_cursor.is_none());
    // Nothing matches, nothing is listed.
    let none = core
        .search_chronological_messages("from:nobody".into(), None, None, 3)
        .await
        .unwrap();
    assert!(none.messages.is_empty());
}

#[tokio::test]
async fn the_sidebar_badges_count_unread_messages_or_unread_conversations() {
    let (_temp, core) = mailbox().await;
    // Message 2 is unread too: the inbox then holds three unread messages in
    // two conversations.
    core.db
        .write(|conn| {
            conn.execute("UPDATE messages SET is_read = 0 WHERE id = 2", [])?;
            Ok(())
        })
        .await
        .unwrap();
    let by_conversation = core.mailbox_badge_counts().await.unwrap();
    let by_message = core
        .mailbox_badge_counts_for(MailGrouping::Messages)
        .await
        .unwrap();
    assert_eq!(by_conversation[0].inbox, 2);
    assert_eq!(by_message[0].inbox, 3, "message 3 is in Trash: not counted");
    assert_eq!(by_message[0].starred, 1);
}
