//! Copying and moving mail of an ActiveSync account into a Local account
//! (`Core::copy_threads_to_folder`), against the in-process fake EAS server.
//! Nothing here contacts a real server.

#[path = "support/eas_server.rs"]
mod eas_server;

use eas_server::EasServer;
use eas_server::mail::Mail;
use rustmail_core::Core;
use rustmail_core::accounts::secrets::DevelopmentFileCredentialStore;
use rustmail_core::activesync::{ActiveSyncSettings, AddActiveSyncAccountArgs};
use rustmail_core::config::Paths;
use rustmail_core::models::*;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const INBOX: &str = "5";

fn eas_args(server: &EasServer) -> AddActiveSyncAccountArgs {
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

fn local_args(path: &Path) -> AddPasswordAccountArgs {
    AddPasswordAccountArgs {
        email: "kept@example.org".into(),
        display_name: Some("Kept".into()),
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
            local_format: LocalFormat::Maildir,
            ..Default::default()
        },
        smtp_password: None,
        client_key_pem: None,
    }
}

struct Setup {
    server: EasServer,
    core: Core,
    eas: i64,
    local: i64,
    local_root: PathBuf,
}

async fn setup(temp: &Path, prepare: impl FnOnce(&mut eas_server::State)) -> Setup {
    let mut state = eas_server::State::new();
    prepare(&mut state);
    let server = EasServer::start_with(state).await;
    let core = Core::start_mail_ui_with_credentials(
        Paths::for_tests(&temp.join("profile")),
        Arc::new(DevelopmentFileCredentialStore::new(
            temp.join("credentials.json"),
        )),
    )
    .await
    .unwrap();
    let local_root = temp.join("kept");
    for sub in ["cur", "new", "tmp"] {
        std::fs::create_dir_all(local_root.join(sub)).unwrap();
    }
    let eas = core
        .add_activesync_account(eas_args(&server))
        .await
        .unwrap();
    let local = core
        .add_account_password(local_args(&local_root))
        .await
        .unwrap();
    for id in [eas.id, local.id] {
        core.sync_now(Some(id)).await.unwrap();
        core.sync_now(Some(id)).await.unwrap();
    }
    Setup {
        server,
        core,
        eas: eas.id,
        local: local.id,
        local_root,
    }
}

async fn local_inbox(s: &Setup) -> i64 {
    let local = s.local;
    s.core
        .db
        .read(move |conn| {
            Ok(conn.query_row(
                "SELECT id FROM folders WHERE account_id = ?1 AND imap_name = 'INBOX'",
                [local],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap()
}

async fn thread_of(s: &Setup, subject: &'static str) -> i64 {
    let eas = s.eas;
    s.core
        .db
        .read(move |conn| {
            Ok(conn.query_row(
                "SELECT thread_id FROM messages WHERE account_id = ?1 AND subject = ?2",
                rusqlite::params![eas, subject],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap()
}

fn delivered(s: &Setup) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(s.local_root.join("cur"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default())
        .collect();
    out.sort();
    out
}

#[tokio::test]
async fn a_whole_message_of_an_activesync_account_is_copied_and_the_source_stays() {
    let temp = tempfile::tempdir().unwrap();
    let s = setup(temp.path(), |state| {
        let mut mail = Mail::new("Report").with_attachment("data.txt", b"attachment bytes");
        mail.text = "See the attached file.".into();
        state.mail_add(INBOX, mail);
    })
    .await;
    let inbox = local_inbox(&s).await;
    let thread = thread_of(&s, "Report").await;
    let report = s
        .core
        .copy_threads_to_folder(vec![thread], inbox, false)
        .await
        .unwrap();
    assert_eq!(report.copied, 1, "{report:?}");
    assert_eq!(report.problem(), None);
    assert!(!report.source_removed);
    let files = delivered(&s);
    assert_eq!(files.len(), 1, "{files:?}");
    assert!(files[0].contains("Subject: Report"), "{}", files[0]);
    // The fake server sends the text part base64-encoded.
    assert!(
        files[0].contains("U2VlIHRoZSBhdHRhY2hlZCBmaWxlLg=="),
        "{}",
        files[0]
    );
    assert!(files[0].contains("data.txt"), "{}", files[0]);
}

#[tokio::test]
async fn forward_as_attachment_gets_the_whole_original_of_an_activesync_message() {
    let temp = tempfile::tempdir().unwrap();
    let s = setup(temp.path(), |state| {
        let mut mail = Mail::new("Report").with_attachment("data.txt", b"attachment bytes");
        mail.text = "See the attached file.".into();
        state.mail_add(INBOX, mail);
    })
    .await;
    let message = {
        let eas = s.eas;
        s.core
            .db
            .read(move |conn| {
                Ok(conn.query_row(
                    "SELECT id FROM messages WHERE account_id = ?1 AND subject = 'Report'",
                    [eas],
                    |r| r.get::<_, i64>(0),
                )?)
            })
            .await
            .unwrap()
    };
    let original = s.core.forwardable_original(message).await.unwrap();
    let text = String::from_utf8_lossy(&original);
    assert!(text.contains("Subject: Report"), "{text}");
    assert!(text.contains("data.txt"), "{text}");
}

#[tokio::test]
async fn a_message_still_cut_when_copied_is_completed_first() {
    let temp = tempfile::tempdir().unwrap();
    let long: String = "0123456789abcdef".repeat(40_000);
    let long_text = long.clone();
    // The first cycle may not fetch the rest; the copy has to.
    let s = setup(temp.path(), move |state| {
        let mut mail = Mail::new("Long");
        mail.text = long_text;
        state.mail_add(INBOX, mail);
        state.mail.fetch_fails = true;
    })
    .await;
    s.server.state().mail.fetch_fails = false;
    let inbox = local_inbox(&s).await;
    let thread = thread_of(&s, "Long").await;
    let report = s
        .core
        .copy_threads_to_folder(vec![thread], inbox, false)
        .await
        .unwrap();
    assert_eq!(report.copied, 1, "{report:?}");
    let files = delivered(&s);
    assert_eq!(files.len(), 1, "{files:?}");
    assert!(
        files[0].len() >= long.len(),
        "copied only {} bytes",
        files[0].len()
    );
    assert!(!files[0].contains("rest stays on the server"));
}

#[tokio::test]
async fn a_move_puts_the_original_into_the_server_trash() {
    let temp = tempfile::tempdir().unwrap();
    let s = setup(temp.path(), |state| {
        state.mail_add(INBOX, Mail::new("Move me"));
    })
    .await;
    let inbox = local_inbox(&s).await;
    let thread = thread_of(&s, "Move me").await;
    let report = s
        .core
        .copy_threads_to_folder(vec![thread], inbox, true)
        .await
        .unwrap();
    assert_eq!(report.copied, 1, "{report:?}");
    assert!(report.source_removed, "{report:?}");
    assert_eq!(delivered(&s).len(), 1);
    for _ in 0..3 {
        s.core.sync_now(Some(s.eas)).await.unwrap();
    }
    let eas = s.eas;
    let role: String = s
        .core
        .db
        .read(move |conn| {
            Ok(conn.query_row(
                "SELECT COALESCE(f.role, f.imap_name) FROM messages m
                 JOIN folders f ON f.id = m.folder_id
                 WHERE m.account_id = ?1 AND m.subject = 'Move me'",
                [eas],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(role, "trash");
}

#[tokio::test]
async fn a_server_without_mime_copies_the_rebuilt_message_and_says_so() {
    let temp = tempfile::tempdir().unwrap();
    let s = setup(temp.path(), |state| {
        state.mail.supports_mime = false;
        let mail = Mail::new("Plain server").with_attachment("notes.txt", b"attachment bytes");
        state.mail_add(INBOX, mail);
    })
    .await;
    let inbox = local_inbox(&s).await;
    let thread = thread_of(&s, "Plain server").await;
    let report = s
        .core
        .copy_threads_to_folder(vec![thread], inbox, false)
        .await
        .unwrap();
    assert_eq!(report.copied, 1, "{report:?}");
    assert_eq!(report.rebuilt, vec!["Plain server".to_owned()]);
    let problem = report.problem().expect("a rebuilt copy is reported");
    assert!(problem.contains("rebuilt message"), "{problem}");
    let files = delivered(&s);
    assert!(files[0].contains("notes.txt"), "{}", files[0]);
}

#[tokio::test]
async fn a_move_of_a_rebuilt_message_keeps_the_original() {
    let temp = tempfile::tempdir().unwrap();
    let s = setup(temp.path(), |state| {
        state.mail.supports_mime = false;
        state.mail_add(INBOX, Mail::new("Plain server"));
    })
    .await;
    let inbox = local_inbox(&s).await;
    let thread = thread_of(&s, "Plain server").await;
    let report = s
        .core
        .copy_threads_to_folder(vec![thread], inbox, true)
        .await
        .unwrap();
    assert_eq!(report.copied, 1, "{report:?}");
    assert!(!report.source_removed, "{report:?}");
    assert!(report.undo.is_none());
    assert!(
        report.problem().unwrap().contains("original stays"),
        "{report:?}"
    );
    assert_eq!(delivered(&s).len(), 1);
}

#[tokio::test]
async fn a_message_with_its_own_mime_is_not_called_rebuilt() {
    let temp = tempfile::tempdir().unwrap();
    let s = setup(temp.path(), |state| {
        state.mail_add(INBOX, Mail::new("Whole"));
    })
    .await;
    let inbox = local_inbox(&s).await;
    let thread = thread_of(&s, "Whole").await;
    let report = s
        .core
        .copy_threads_to_folder(vec![thread], inbox, false)
        .await
        .unwrap();
    assert!(report.rebuilt.is_empty(), "{report:?}");
    assert_eq!(report.problem(), None);
}
