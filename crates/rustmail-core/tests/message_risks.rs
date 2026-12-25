use rustmail_core::{Core, config::Paths, risk::RiskKind};

#[tokio::test]
async fn message_risks_reads_incoming_mail_and_skips_own_messages() {
    let temp = tempfile::tempdir().unwrap();
    let core = Core::start(Paths::for_tests(temp.path())).await.unwrap();
    core.db.write(|conn| {
        conn.execute_batch(
            "INSERT INTO accounts(id,email,provider,auth_kind,username,imap_host,imap_port,smtp_host,smtp_port,created_at)
                 VALUES (1,'me@example.org','imap','password','me','h',993,'h',587,0);
             INSERT INTO folders(id,account_id,imap_name,role) VALUES (1,1,'INBOX','inbox');
             INSERT INTO threads(id,account_id,subject_norm,unread_count,last_message_at) VALUES (1,1,'s',0,2);
             INSERT INTO messages(id,thread_id,account_id,folder_id,uid,message_id,from_addr,date,is_outgoing)
                 VALUES (1,1,1,1,1,'a','stranger@other.test',1,0),
                        (2,1,1,1,2,'b','ME@example.org',2,0);",
        )?;
        Ok(())
    })
    .await
    .unwrap();

    let thread = core.message_risks(1, true).await.unwrap();
    assert_eq!(thread.len(), 1);
    assert_eq!(thread[0].kind, RiskKind::FirstTimeSender);
    assert!(core.message_risks(2, false).await.unwrap().is_empty());
}
