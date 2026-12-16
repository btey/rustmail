//! One conversation of 10,000 messages must open without a long wait: the
//! outline (what the list needs first) and the full read both come back in
//! order and within a bound that a table scan per message would break.

use rustmail_core::db::{Db, repo};
use std::time::{Duration, Instant};

const MESSAGES: i64 = 10_000;

#[tokio::test(flavor = "multi_thread")]
async fn a_ten_thousand_message_thread_opens_quickly_and_in_order() {
    let tmp = tempfile::tempdir().unwrap();
    let db = Db::open(&tmp.path().join("long.db")).unwrap();
    db.write(|conn| {
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO accounts (id, email, display_name, provider, auth_kind, username,
                                   imap_host, imap_port, smtp_host, smtp_port, created_at)
             VALUES (1, 'long@example.com', NULL, 'imap', 'password', 'long',
                     'localhost', 993, 'localhost', 587, 0)",
            [],
        )?;
        tx.execute(
            "INSERT INTO folders (id, account_id, imap_name, role) VALUES (1, 1, 'INBOX', 'inbox')",
            [],
        )?;
        tx.execute(
            "INSERT INTO threads (id, account_id, subject_norm, last_message_at) VALUES (1, 1, 'long thread', 0)",
            [],
        )?;
        {
            let mut message = tx.prepare(
                "INSERT INTO messages (id, account_id, thread_id, folder_id, uid, message_id,
                     subject, from_name, from_addr, date, is_read, snippet, body_state)
                 VALUES (?1, 1, 1, 1, ?1, ?2, 'Re: long thread', ?3, ?4, ?5, ?6, 'a reply', 'cached')",
            )?;
            let mut body =
                tx.prepare("INSERT INTO message_bodies (message_id, text_body) VALUES (?1, ?2)")?;
            for id in 1..=MESSAGES {
                message.execute(rusqlite::params![
                    id,
                    format!("<long{id}@example.com>"),
                    format!("Sender {}", id % 40),
                    format!("sender{}@example.com", id % 40),
                    // Stored out of order, so the list has to sort them.
                    1_760_000_000_000 + ((id * 7_919) % MESSAGES) * 60_000,
                    id % 2,
                ])?;
                body.execute(rusqlite::params![id, format!("Reply number {id}.\n> earlier text")])?;
            }
        }
        tx.execute(
            "UPDATE threads SET message_count = ?1, last_message_at = (SELECT MAX(date) FROM messages)",
            [MESSAGES],
        )?;
        tx.commit()?;
        Ok(())
    })
    .await
    .unwrap();

    let started = Instant::now();
    let outline = db
        .read(|conn| repo::messages::list_outline_for_thread(conn, 1))
        .await
        .unwrap();
    let outline_time = started.elapsed();
    assert_eq!(outline.len(), MESSAGES as usize);
    assert!(
        outline.windows(2).all(|pair| pair[0].date <= pair[1].date),
        "the outline is oldest first"
    );
    assert!(
        outline_time < Duration::from_secs(3),
        "outline took {outline_time:?}"
    );

    let started = Instant::now();
    let full = db
        .read(|conn| repo::messages::list_for_thread(conn, 1))
        .await
        .unwrap();
    let full_time = started.elapsed();
    assert_eq!(full.len(), MESSAGES as usize);
    assert!(
        full_time < Duration::from_secs(10),
        "full read took {full_time:?}"
    );
    let summary = db
        .read(|conn| repo::threads::get_summary(conn, 1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(summary.message_count as i64, MESSAGES);
}
