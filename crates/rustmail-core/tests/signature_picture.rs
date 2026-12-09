//! A signature can carry one embedded picture; anything else is refused.

use rustmail_core::Core;
use rustmail_core::accounts::secrets::DevelopmentFileCredentialStore;
use rustmail_core::config::Paths;
use rustmail_core::models::Signature;
use std::sync::Arc;

async fn core_with_account(temp: &std::path::Path) -> Core {
    let core = Core::start_mail_ui_with_credentials(
        Paths::for_tests(&temp.join("profile")),
        Arc::new(DevelopmentFileCredentialStore::new(
            temp.join("credentials.json"),
        )),
    )
    .await
    .unwrap();
    core.db
        .write(|conn| {
            conn.execute(
                "INSERT INTO accounts (id,email,provider,auth_kind,username,imap_host,imap_port,smtp_host,smtp_port,created_at)
                 VALUES (1,'me@example.test','imap','password','me','imap.example.test',993,'smtp.example.test',465,0)",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    core
}

fn signature(picture: &str) -> Signature {
    Signature {
        id: String::new(),
        account_id: 1,
        name: "Work".into(),
        html: "<p>Me</p>".into(),
        source: Default::default(),
        source_value: String::new(),
        picture: picture.into(),
    }
}

#[tokio::test]
async fn a_signature_keeps_its_picture_and_refuses_anything_that_is_not_one() {
    let temp = tempfile::tempdir().unwrap();
    let core = core_with_account(temp.path()).await;
    let png = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3];
    let uri = rustmail_core::signatures::picture_data_uri(&png).unwrap();

    let saved = core.save_signature(signature(&uri)).await.unwrap();
    assert_eq!(saved.picture, uri);
    let settings = core.get_settings().await.unwrap();
    let stored = settings
        .signature_list
        .iter()
        .find(|s| s.id == saved.id)
        .unwrap();
    assert_eq!(stored.picture, uri);

    // Taking the picture off keeps the signature.
    let mut again = saved.clone();
    again.picture.clear();
    assert_eq!(core.save_signature(again).await.unwrap().picture, "");

    // A remote address, a script, or a file that is not a picture is refused.
    for bad in [
        "https://track.example/p.png",
        "data:image/svg+xml;base64,PHN2ZyBvbmxvYWQ9eD4=",
        "data:image/png;base64,bm90IGEgcGljdHVyZQ==",
    ] {
        assert!(core.save_signature(signature(bad)).await.is_err(), "{bad}");
    }
}
