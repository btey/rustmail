//! How long a local search takes on a mailbox of a few thousand messages with
//! realistic bodies: a few thousand common words and, as in HTML mail, many
//! one-off tokens (ids, links, hashes). Run with
//! `RUSTMAIL_TEST_SEARCH_SPEED=1 cargo test --release -p rustmail-core --test search_speed -- --nocapture`.

use rustmail_core::db::{Db, repo};
use rustmail_core::models::SearchCursor;
use std::time::Instant;

fn next_token(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

fn word(state: &mut u64, len: usize) -> String {
    (0..len)
        .map(|_| (b'a' + (next_token(state) % 26) as u8) as char)
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn typing_a_word_one_letter_at_a_time_stays_fast() {
    if std::env::var("RUSTMAIL_TEST_SEARCH_SPEED").as_deref() != Ok("1") {
        eprintln!("skipping (set RUSTMAIL_TEST_SEARCH_SPEED=1 to run)");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let db = Db::open(&tmp.path().join("speed.db")).unwrap();
    let messages: i64 = std::env::var("RUSTMAIL_TEST_SEARCH_MESSAGES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5_000);
    let per_message = std::env::var_os("RUSTMAIL_TEST_SEARCH_PER_MESSAGE").is_some();
    let words: usize = std::env::var("RUSTMAIL_TEST_SEARCH_WORDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1_200);
    let mut rng = 0x9E3779B97F4A7C15u64;
    let mut common: Vec<String> = (0..4_000)
        .map(|_| {
            let len = 4 + (next_token(&mut rng) % 7) as usize;
            word(&mut rng, len)
        })
        .collect();
    common.push("support".into());
    common.push("asapclient".into());
    let seed = Instant::now();
    db.write(move |conn| {
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO accounts (id, email, provider, auth_kind, username, imap_host, imap_port, smtp_host, smtp_port, created_at)
             VALUES (1,'me@example.com','imap','password','me','h',1,'h',1,0)",
            [],
        )?;
        tx.execute(
            "INSERT INTO accounts (id, email, provider, auth_kind, username, imap_host, imap_port, smtp_host, smtp_port, created_at)
             VALUES (2,'other@example.com','imap','password','o','h',1,'h',1,0)",
            [],
        )?;
        tx.execute("INSERT INTO folders (id, account_id, imap_name, role) VALUES (1,1,'INBOX','inbox')", [])?;
        tx.execute("INSERT INTO folders (id, account_id, imap_name, role) VALUES (2,2,'INBOX','inbox')", [])?;
        for m in 1..=messages {
            let at = 1_700_000_000_000i64 + m * 60_000;
            // Account 1 is the one searched and holds a fifth of the mail.
            let acct = if m % 5 == 0 { 1 } else { 2 };
            tx.execute(
                &format!("INSERT INTO threads (id, account_id, subject_norm, last_message_at, message_count) VALUES ({m},{acct},'subject {m}',{at},1)"),
                [],
            )?;
            let mut body = String::new();
            for _ in 0..words {
                let r = next_token(&mut rng);
                if r.is_multiple_of(5) {
                    // A one-off token: an id, part of a link, a hash.
                    let len = 6 + (next_token(&mut rng) % 6) as usize;
                    body.push_str(&word(&mut rng, len));
                } else {
                    body.push_str(&common[(r >> 8) as usize % common.len()]);
                }
                body.push(' ');
            }
            tx.execute(
                &format!("INSERT INTO messages (id, account_id, thread_id, folder_id, uid, message_id, subject, from_name, from_addr, date, snippet, body_state) VALUES ({m},{acct},{m},{acct},{m},'<{m}@x>','Subject {m}','Sender','s@example.org',{at},'x','cached')"),
                [],
            )?;
            if m % 10 < 7 {
                body.push_str("asapclient support ");
            }
            tx.execute(
                &format!("INSERT INTO message_bodies (message_id, text_body) VALUES ({m},'{body}')"),
                [],
            )?;
            if !per_message {
                repo::search::index_message(&tx, m)?;
            }
        }
        tx.commit()?;
        Ok(())
    })
    .await
    .unwrap();
    // As the sync does it: one transaction per message, and each message
    // indexed again later (its body arrives after its headers).
    if per_message {
        for round in 0..2 {
            for m in 1..=messages {
                db.write(move |conn| {
                    let tx = conn.transaction()?;
                    repo::search::index_message(&tx, m)?;
                    tx.commit()?;
                    Ok(())
                })
                .await
                .unwrap();
            }
            eprintln!("indexing round {round} done");
        }
    }
    eprintln!("seeded {messages} messages in {:?}", seed.elapsed());
    let shape = db
        .read(|conn| {
            let rows: i64 =
                conn.query_row("SELECT count(*) FROM messages_fts_data", [], |r| r.get(0))?;
            let bytes: i64 = conn.query_row(
                "SELECT COALESCE(sum(length(block)),0) FROM messages_fts_data",
                [],
                |r| r.get(0),
            )?;
            Ok((rows, bytes))
        })
        .await
        .unwrap();
    eprintln!("fts data: {} rows, {} bytes", shape.0, shape.1);

    for fts in ["\"asapclient\"*", "\"asap\"*"] {
        let sql = "EXPLAIN QUERY PLAN SELECT m.thread_id, m.date FROM messages m JOIN messages_fts ON messages_fts.rowid = m.id WHERE m.thread_id IS NOT NULL AND messages_fts MATCH ?1 AND m.account_id = 1 ORDER BY m.date DESC, m.thread_id DESC";
        let plan = db
            .read(move |conn| {
                let mut st = conn.prepare(sql)?;
                let rows = st.query_map([fts], |r| r.get::<_, String>(3))?;
                Ok(rows.collect::<Result<Vec<_>, _>>()?)
            })
            .await
            .unwrap();
        eprintln!("plan for {fts}: {plan:?}");
    }
    for phase in ["as synced", "after optimize"] {
        if phase == "after optimize" {
            db.write(|conn| {
                conn.execute_batch("INSERT INTO messages_fts(messages_fts) VALUES('optimize')")?;
                Ok(())
            })
            .await
            .unwrap();
        }
        for typed in ["a", "su", "asap", "asapclient", "support"] {
            let t0 = Instant::now();
            let text = typed.to_owned();
            let page = db
                .read(move |conn| {
                    let mut q = rustmail_core::search::parse(&text);
                    q.account_id = Some(1);
                    repo::search::chronological_page(conn, &q, None::<SearchCursor>, 25)
                })
                .await
                .unwrap();
            eprintln!(
                "[{phase}] account 1, typed {typed:?}: {} threads in {:?}",
                page.threads.len(),
                t0.elapsed()
            );
        }
    }
}

/// The same search against a copy of a real database:
/// `RUSTMAIL_TEST_SEARCH_DB=/path/to/copy.db`. Only reads.
#[test]
fn search_a_copy_of_a_real_database() {
    let Some(path) = std::env::var_os("RUSTMAIL_TEST_SEARCH_DB") else {
        eprintln!("skipping (set RUSTMAIL_TEST_SEARCH_DB to a copy of a database)");
        return;
    };
    let conn =
        rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    for (pragma, value) in [
        ("cache_size", "-2048"),
        ("mmap_size", "2097152"),
        ("temp_store", "FILE"),
    ] {
        conn.pragma_update(None, pragma, value).unwrap();
    }
    let account: i64 = conn
        .query_row(
            "SELECT account_id FROM messages GROUP BY account_id ORDER BY count(*) DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let time = |label: &str, sql: &str, fts: &str| {
        let t0 = Instant::now();
        let n: i64 = conn.query_row(sql, [fts], |r| r.get(0)).unwrap();
        eprintln!("{label} {fts}: {n} in {:?}", t0.elapsed());
    };
    let has_stat: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name='sqlite_stat1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    eprintln!("sqlite_stat1 present: {has_stat}");
    let sql = "EXPLAIN QUERY PLAN SELECT m.thread_id, m.date FROM messages m JOIN messages_fts ON messages_fts.rowid = m.id WHERE m.thread_id IS NOT NULL AND messages_fts MATCH ?1 AND m.account_id = ?2 AND NOT EXISTS (SELECT 1 FROM folders f WHERE f.id = m.folder_id AND f.role IN ('trash','spam')) ORDER BY m.date DESC, m.thread_id DESC";
    let mut st = conn.prepare(sql).unwrap();
    let plan: Vec<String> = st
        .query_map(rusqlite::params!["\"su\"", account], |r| r.get(3))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    eprintln!("plan: {plan:?}");
    for fts in [
        "\"a\"*",
        "\"as\"*",
        "\"su\"*",
        "\"su\"",
        "\"a\"",
        "\"asapclient\"*",
        "\"asap\"*",
        "\"support\"*",
    ] {
        time(
            "fts only",
            "SELECT count(*) FROM messages_fts WHERE messages_fts MATCH ?1",
            fts,
        );
        time(
            "fts rowids",
            "SELECT count(*) FROM (SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?1)",
            fts,
        );
        let mut q = rustmail_core::search::parse("x");
        q.fts = fts.to_owned();
        q.account_id = Some(account);
        let t0 = Instant::now();
        let page = repo::search::chronological_page(&conn, &q, None::<SearchCursor>, 25).unwrap();
        eprintln!(
            "page {fts}: {} threads in {:?}",
            page.threads.len(),
            t0.elapsed()
        );
    }
}
