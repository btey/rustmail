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

#[tokio::test]
async fn privacy_alias_and_send_questions_come_from_stored_mail() {
    use rustmail_core::{privacy::PrivacyReport, send_guard::GuardWarning};

    let temp = tempfile::tempdir().unwrap();
    let core = Core::start(Paths::for_tests(temp.path())).await.unwrap();
    core.db.write(|conn| {
        conn.execute_batch(
            r#"INSERT INTO accounts(id,email,provider,auth_kind,username,imap_host,imap_port,smtp_host,smtp_port,created_at)
                 VALUES (1,'me@acme.example','imap','password','me','h',993,'h',587,0);
             INSERT INTO folders(id,account_id,imap_name,role) VALUES (1,1,'INBOX','inbox');
             INSERT INTO threads(id,account_id,subject_norm,unread_count,last_message_at) VALUES (1,1,'s',0,2);
             INSERT INTO messages(id,thread_id,account_id,folder_id,uid,message_id,from_addr,to_json,date,is_outgoing)
                 VALUES (1,1,1,1,1,'a','news@shop.test','[{"name":null,"email":"me+shop@acme.example"}]',1,0),
                        (2,1,1,1,2,'b','win@spam.test','[{"name":null,"email":"me+shop@acme.example"}]',2,0),
                        (3,1,1,1,3,'c','boss@acme.example','[{"name":null,"email":"me@acme.example"}]',3,0);
             INSERT INTO message_bodies(message_id,html_body)
                 VALUES (2,'<img src="https://t.test/o" width="1" height="1"><a href="https://t.test/?utm_source=x">go</a>');
             INSERT INTO contacts(email,name,send_count) VALUES ('ann@partner.test','Ann',4);"#,
        )?;
        Ok(())
    })
    .await
    .unwrap();

    let signals = core.message_risks(2, false).await.unwrap();
    assert!(
        signals
            .iter()
            .any(|s| s.kind == RiskKind::AliasLeak && s.other == "shop.test"),
        "{signals:?}"
    );
    assert_eq!(
        core.message_privacy(2, false).await.unwrap(),
        PrivacyReport {
            remote_images: 1,
            hidden_images: 1,
            tracked_links: 1,
        }
    );
    let warnings = core
        .send_warnings(
            1,
            vec!["boss@acme.example".into(), "ann@elsewhere.test".into()],
            Vec::new(),
            Some(3),
            None,
        )
        .await
        .unwrap();
    assert!(
        warnings.contains(&GuardWarning::LeavesDomain {
            domain: "acme.example".into(),
            address: "ann@elsewhere.test".into()
        }),
        "{warnings:?}"
    );
}
