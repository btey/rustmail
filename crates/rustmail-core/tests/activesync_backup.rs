//! What happens to an ActiveSync account when its settings travel (export and
//! import) and when everything is deleted: no password, policy key or device
//! identity leaves the computer, an imported account provisions again with a
//! device identity of its own, and the cached state goes away with the
//! account. Nothing here contacts a real server.

#[path = "support/eas_server.rs"]
mod eas_server;

use eas_server::EasServer;
use rustmail_core::Core;
use rustmail_core::accounts::secrets::DevelopmentFileCredentialStore;
use rustmail_core::activesync::{ActiveSyncSettings, AddActiveSyncAccountArgs};
use rustmail_core::config::Paths;
use rustmail_core::models::{AccountConfig, PortableAccountConfig, SecretString};
use std::path::Path;
use std::sync::Arc;

async fn start(temp: &Path) -> Core {
    Core::start_mail_ui_with_credentials(
        Paths::for_tests(&temp.join("profile")),
        Arc::new(DevelopmentFileCredentialStore::new(
            temp.join("credentials.json"),
        )),
    )
    .await
    .unwrap()
}

fn args(server: &EasServer, password: &str) -> AddActiveSyncAccountArgs {
    AddActiveSyncAccountArgs {
        email: "ann@example.org".into(),
        display_name: Some("Ann".into()),
        username: "ann".into(),
        password: SecretString::new(password),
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

fn portable(config: &AccountConfig) -> PortableAccountConfig {
    PortableAccountConfig {
        email: config.email.clone(),
        display_name: config.display_name.clone(),
        provider: config.provider,
        auth_kind: config.auth_kind,
        mail_protocol: config.mail_protocol,
        username: config.username.clone(),
        jmap_url: config.jmap_url.clone(),
        imap_host: config.imap_host.clone(),
        imap_port: config.imap_port,
        smtp_host: config.smtp_host.clone(),
        smtp_port: config.smtp_port,
        settings: config.settings.clone(),
    }
}

async fn device_and_policy(core: &Core, account_id: i64) -> Option<(String, String)> {
    core.db
        .read(move |conn| {
            Ok(conn
                .query_row(
                    "SELECT device_id, policy_key FROM activesync_state WHERE account_id = ?1",
                    [account_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .ok())
        })
        .await
        .unwrap()
}

async fn count(core: &Core, table: &'static str) -> i64 {
    core.db
        .read(move |conn| {
            Ok(
                conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })?,
            )
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn an_exported_account_carries_no_secret_and_provisions_again_with_its_own_device() {
    let server = EasServer::start().await;
    let first = tempfile::tempdir().unwrap();
    let core = start(first.path()).await;
    let account = core
        .add_activesync_account(args(&server, "secret"))
        .await
        .unwrap();
    core.sync_now(Some(account.id)).await.unwrap();
    let (device, policy_key) = device_and_policy(&core, account.id).await.unwrap();
    assert_ne!(policy_key, "0", "the first computer is provisioned");

    // What the account backup writes: the settings of every account.
    let configs = core.list_account_configs().await.unwrap();
    let exported = serde_json::to_string(&vec![portable(&configs[0])]).unwrap();
    for secret in ["secret", device.as_str(), policy_key.as_str()] {
        assert!(!exported.contains(secret), "the backup holds {secret}");
    }
    assert!(
        exported.contains(&server.base()),
        "the server address stays"
    );

    // Another computer imports it: paused, with nothing of the first one.
    let second = tempfile::tempdir().unwrap();
    let other = start(second.path()).await;
    let imported: Vec<PortableAccountConfig> = serde_json::from_str(&exported).unwrap();
    assert_eq!(other.import_account_configs(imported).await.unwrap(), 1);
    let accounts = other.list_accounts().await.unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].sync_state, "needs_reauth");
    assert!(device_and_policy(&other, accounts[0].id).await.is_none());

    // Signing in again (the password is typed once more) provisions this
    // computer as a device of its own.
    other
        .update_activesync_account(accounts[0].id, args(&server, "secret"))
        .await
        .unwrap();
    other.sync_now(Some(accounts[0].id)).await.unwrap();
    let (other_device, other_policy) = device_and_policy(&other, accounts[0].id).await.unwrap();
    assert_ne!(other_device, device);
    assert_ne!(other_policy, "0");
    assert_eq!(server.state().devices.len(), 2);
}

#[tokio::test]
async fn deleting_everything_removes_the_cached_state_of_the_account() {
    let server = EasServer::start().await;
    let temp = tempfile::tempdir().unwrap();
    let core = start(temp.path()).await;
    let account = core
        .add_activesync_account(args(&server, "secret"))
        .await
        .unwrap();
    core.sync_now(Some(account.id)).await.unwrap();
    assert!(count(&core, "activesync_state").await > 0);
    assert!(count(&core, "activesync_folders").await > 0);

    core.delete_all_local_data().await.unwrap();
    for table in [
        "accounts",
        "activesync_state",
        "activesync_folders",
        "activesync_folder_map",
        "activesync_messages",
    ] {
        assert_eq!(count(&core, table).await, 0, "{table}");
    }
}
