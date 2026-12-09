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
