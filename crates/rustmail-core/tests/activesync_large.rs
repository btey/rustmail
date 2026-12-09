//! A large mailbox (20 000 messages) on the fake ActiveSync server: one cycle
//! does a bounded amount of work, the next cycles go on where it stopped, and
//! nothing is read twice or lost. Nothing here contacts a real server.

#[path = "support/eas_server.rs"]
mod eas_server;

use eas_server::EasServer;
use eas_server::mail::Mail;
use rustmail_core::Core;
use rustmail_core::accounts::secrets::DevelopmentFileCredentialStore;
use rustmail_core::activesync::{ActiveSyncSettings, AddActiveSyncAccountArgs};
use rustmail_core::config::Paths;
use rustmail_core::models::SecretString;
use std::sync::Arc;

const INBOX: &str = "5";
const MESSAGES: usize = 20_000;
/// The most one folder reads in a cycle: 40 windows of 100. A `sync_now` can
/// wait for the cycle after the one that was running, so a call may span two.
const PER_CYCLE: i64 = 4_000;
const PER_CALL: i64 = 2 * PER_CYCLE;

async fn stored(core: &Core) -> i64 {
    core.db
        .read(|conn| Ok(conn.query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))?))
        .await
        .unwrap()
}

#[tokio::test]
async fn a_mailbox_of_twenty_thousand_is_read_in_bounded_cycles() {
    let mut state = eas_server::State::new();
    for n in 0..MESSAGES {
        state.mail_add(INBOX, Mail::new(&format!("Message {n}")));
    }
    let server = EasServer::start_with(state).await;
    let temp = tempfile::tempdir().unwrap();
    let core = Core::start_mail_ui_with_credentials(
        Paths::for_tests(&temp.path().join("profile")),
        Arc::new(DevelopmentFileCredentialStore::new(
            temp.path().join("credentials.json"),
        )),
    )
    .await
    .unwrap();
    let account = core
        .add_activesync_account(AddActiveSyncAccountArgs {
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
        })
        .await
        .unwrap();

    let mut previous = 0;
    let mut cycles = 0;
    while stored(&core).await < MESSAGES as i64 && cycles < 12 {
        core.sync_now(Some(account.id)).await.unwrap();
        cycles += 1;
        let now = stored(&core).await;
        assert!(now > previous, "cycle {cycles} made no progress");
        assert!(
            now - previous <= PER_CALL,
            "cycle {cycles} read {} messages",
            now - previous
        );
        previous = now;
    }
    assert_eq!(stored(&core).await, MESSAGES as i64);
    assert!(cycles >= 3, "{cycles} calls for {MESSAGES} messages");
    // The work was spread over windows of 100, never one huge answer: the
    // inbox needed at least 200 `Sync` requests.
    assert!(server.state().commands_seen("Sync") >= MESSAGES / 100);

    // No message twice, and one more cycle finds nothing new.
    let distinct: i64 = core
        .db
        .read(|conn| {
            Ok(
                conn.query_row("SELECT COUNT(DISTINCT subject) FROM messages", [], |row| {
                    row.get(0)
                })?,
            )
        })
        .await
        .unwrap();
    assert_eq!(distinct, MESSAGES as i64);
    core.sync_now(Some(account.id)).await.unwrap();
    assert_eq!(stored(&core).await, MESSAGES as i64);
}
