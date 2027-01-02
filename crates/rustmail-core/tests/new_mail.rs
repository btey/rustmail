use rustmail_core::{Core, config::Paths};

async fn seeded() -> (tempfile::TempDir, Core) {
    let temp = tempfile::tempdir().unwrap();
    let core = Core::start(Paths::for_tests(temp.path())).await.unwrap();
    core.db
        .write(|conn| {
            conn.execute_batch(
                "INSERT INTO accounts
                   (id,email,provider,auth_kind,username,imap_host,imap_port,smtp_host,smtp_port,created_at)
                 VALUES (1,'me@example.com','imap','password','me','127.0.0.1',1,'127.0.0.1',1,0);
                 INSERT INTO folders (id,account_id,imap_name,role) VALUES (1,1,'INBOX','inbox');
                 INSERT INTO threads (id,account_id,subject_norm,unread_count,last_message_at)
                   VALUES (1,1,'hello',1,10),(2,1,'sale',1,20),(3,1,'urgent sale',1,30),(4,1,'read',0,40);
                 INSERT INTO messages (thread_id,account_id,folder_id,subject,from_name,from_addr,date,is_read,is_automated,importance,is_outgoing,is_draft)
                   VALUES (1,1,1,'Hello there','Ann','ann@example.org',10,0,0,0,0,0),
                          (2,1,1,'50% off','','shop@example.org',20,0,1,0,0,0),
                          (3,1,1,'Urgent: sale ends','Shop','shop@example.org',30,0,1,1,0,0),
                          (4,1,1,'Already read','Bob','bob@example.org',40,1,0,0,0,0);",
            )?;
            Ok(())
        })
        .await
        .unwrap();
    (temp, core)
}

#[tokio::test]
async fn notices_name_the_sender_and_subject_of_unread_incoming_mail() {
    let (_temp, core) = seeded().await;
    let all = core
        .new_mail_notices(vec![1, 2, 3, 4, 99], false)
        .await
        .unwrap();
    let ids: Vec<i64> = all.iter().map(|n| n.thread_id).collect();
    assert_eq!(ids, [1, 2, 3], "read and unknown conversations are skipped");
    assert_eq!(
        (all[0].sender.as_str(), all[0].subject.as_str()),
        ("Ann", "Hello there")
    );
    assert_eq!(all[1].sender, "shop@example.org", "no name: the address");
}

#[tokio::test]
async fn only_people_leaves_out_bulk_mail_unless_it_is_marked_high() {
    let (_temp, core) = seeded().await;
    let people = core.new_mail_notices(vec![1, 2, 3], true).await.unwrap();
    let ids: Vec<i64> = people.iter().map(|n| n.thread_id).collect();
    assert_eq!(ids, [1, 3]);
}

#[tokio::test]
async fn an_ignored_conversation_is_read_and_not_announced() {
    let (_temp, core) = seeded().await;
    let unread = |core: Core| async move {
        core.db
            .read(|conn| {
                Ok(conn.query_row(
                    "SELECT COUNT(*) FROM messages WHERE thread_id = 1 AND is_read = 0",
                    [],
                    |row| row.get::<_, i64>(0),
                )?)
            })
            .await
            .unwrap()
    };
    assert!(!core.conversation_ignored(1).await.unwrap());
    core.set_conversation_ignored(1, true).await.unwrap();
    assert!(core.conversation_ignored(1).await.unwrap());
    assert_eq!(unread(core.clone()).await, 0);

    // A later arrival: never announced, and marked read.
    core.db
        .write(|conn| {
            conn.execute_batch(
                "INSERT INTO messages (id,thread_id,account_id,folder_id,date,is_read,is_outgoing,is_draft)
                 VALUES (50,1,1,1,50,0,0,0);",
            )?;
            Ok(())
        })
        .await
        .unwrap();
    assert!(
        core.new_mail_notices(vec![1], false)
            .await
            .unwrap()
            .is_empty()
    );
    core.read_ignored_arrivals(vec![1, 2]).await.unwrap();
    // The core's own loop may have taken this arrival first (it also hears the
    // mark-read above) and still be marking it.
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while unread(core.clone()).await != 0 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the new arrival is marked read");

    // Marked unread again by hand: left alone.
    core.db
        .write(|conn| {
            conn.execute("UPDATE messages SET is_read = 0 WHERE id = 50", [])?;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(core.read_ignored_arrivals(vec![1]).await.unwrap(), 0);
    assert_eq!(unread(core.clone()).await, 1);

    core.set_conversation_ignored(1, false).await.unwrap();
    assert!(!core.conversation_ignored(1).await.unwrap());
    assert_eq!(
        core.new_mail_notices(vec![1], false).await.unwrap().len(),
        1
    );
}
