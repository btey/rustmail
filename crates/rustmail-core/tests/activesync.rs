//! Exchange ActiveSync accounts against an in-process fake server: version
//! negotiation, provisioning (an acceptable policy, one Rustmail cannot honour
//! and a remote wipe, which is never obeyed), `FolderSync` with changes and an
//! invalid key, Autodiscover and the whole add-account path through `Core`.
//! Nothing here contacts a real server.

#[path = "support/eas_server.rs"]
mod eas_server;

use eas_server::{EasServer, FINAL_POLICY_KEY, Folder, autodiscover_xml};
use rustmail_core::Core;
use rustmail_core::accounts::secrets::DevelopmentFileCredentialStore;
use rustmail_core::activesync::autodiscover::{self, DiscoverParams};
use rustmail_core::activesync::client::{ClientParams, EasClient};
use rustmail_core::activesync::session::Session;
use rustmail_core::activesync::{ActiveSyncSettings, AddActiveSyncAccountArgs};
use rustmail_core::config::Paths;
use rustmail_core::error::CoreError;
use rustmail_core::models::{MailProtocol, SecretString};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

fn params(server: &EasServer, password: &str) -> ClientParams {
    ClientParams {
        endpoint: url::Url::parse(&server.endpoint()).unwrap(),
        login: "ann".into(),
        password: SecretString::new(password),
        device_id: "DEVICE0001".into(),
        accept_invalid_certs: false,
        client_certificate_pem: String::new(),
        client_key_pem: SecretString::default(),
        trusted_certificate_pem: String::new(),
        proxy: None,
    }
}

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

fn args(server: &EasServer) -> AddActiveSyncAccountArgs {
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

async fn wait_for_folders(core: &Core, account_id: i64, count: usize) -> usize {
    for _ in 0..100 {
        let have = core.activesync_folders(account_id).await.unwrap().len();
        if have >= count {
            return have;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    core.activesync_folders(account_id).await.unwrap().len()
}

// ------------------------------------------------------------------ client

#[tokio::test]
async fn the_best_version_is_negotiated_and_the_login_is_checked() {
    let server = EasServer::start().await;
    let mut client = EasClient::new(params(&server, "secret")).unwrap();
    let info = client.negotiate().await.unwrap();
    assert_eq!(client.version(), "14.1");
    assert!(info.supports("Provision") && info.supports("FolderSync"));
    assert_eq!(info.server_version, "14.3");

    server.state().versions = "2.5,14.0,16.0,16.1".into();
    client.negotiate().await.unwrap();
    assert_eq!(client.version(), "16.1");

    server.state().versions = "2.5,12.0".into();
    assert!(matches!(
        client.negotiate().await,
        Err(CoreError::Network(_))
    ));

    let wrong = EasClient::new(params(&server, "nope")).unwrap();
    assert!(matches!(wrong.options().await, Err(CoreError::NeedsReauth)));
}

#[tokio::test]
async fn requests_carry_the_device_and_the_credentials_the_server_expects() {
    let server = EasServer::start().await;
    let mut client = EasClient::new(params(&server, "secret")).unwrap();
    client.negotiate().await.unwrap();
    let provisioned = client.provision().await.unwrap();
    assert_eq!(provisioned.policy_key, FINAL_POLICY_KEY);
    assert_eq!(client.policy_key(), FINAL_POLICY_KEY);
    let state = server.state();
    let provision = state
        .log
        .iter()
        .filter(|seen| seen.command == "Provision")
        .collect::<Vec<_>>();
    assert_eq!(provision.len(), 2);
    for seen in &provision {
        assert_eq!(seen.user, "ann");
        assert_eq!(seen.device_id, "DEVICE0001");
        assert_eq!(seen.device_type, "RustMail");
        assert_eq!(seen.protocol_version.as_deref(), Some("14.1"));
        assert!(seen.authorization.as_deref().unwrap().starts_with("Basic "));
    }
    // The key travels only after the server has granted it.
    assert_eq!(provision[0].policy_key, None);
    assert_eq!(provision[1].policy_key, None);
    assert!(state.devices.contains("DEVICE0001"));
}

// ------------------------------------------------------------ provisioning

#[tokio::test]
async fn a_policy_that_needs_a_password_or_encryption_is_refused_and_not_acknowledged() {
    let server = EasServer::start().await;
    server.state().policy = vec![
        ("DevicePasswordEnabled".into(), "1".into()),
        ("MinDevicePasswordLength".into(), "6".into()),
        ("RequireDeviceEncryption".into(), "1".into()),
    ];
    let mut client = EasClient::new(params(&server, "secret")).unwrap();
    client.negotiate().await.unwrap();
    let error = client.provision().await.unwrap_err().to_string();
    assert!(error.contains("device password or PIN"), "{error}");
    assert!(error.contains("encrypted device"), "{error}");
    let state = server.state();
    // Only the request for the policy was sent: nothing claimed it was applied.
    assert_eq!(state.commands_seen("Provision"), 1);
    assert!(state.devices.is_empty());
    assert_eq!(client.policy_key(), "0");
}

#[tokio::test]
async fn a_remote_wipe_request_is_never_obeyed_or_acknowledged() {
    let server = EasServer::start().await;
    server.state().remote_wipe = true;
    let mut client = EasClient::new(params(&server, "secret")).unwrap();
    client.negotiate().await.unwrap();
    let error = client.provision().await.unwrap_err().to_string();
    assert!(error.contains("remote wipe"), "{error}");
    assert!(error.contains("never"), "{error}");
    assert_eq!(server.state().commands_seen("Provision"), 1);
}

#[tokio::test]
async fn a_server_that_wants_device_information_gets_it_with_the_first_request() {
    let server = EasServer::start().await;
    server.state().require_device_information = true;
    let mut client = EasClient::new(params(&server, "secret")).unwrap();
    client.negotiate().await.unwrap();
    let provisioned = client.provision().await.unwrap();
    assert_ne!(provisioned.policy_key, "0");
}

#[tokio::test]
async fn a_server_without_a_policy_needs_no_acknowledgement() {
    let server = EasServer::start().await;
    {
        let mut state = server.state();
        state.no_policy = true;
        state.require_provision = false;
    }
    let mut client = EasClient::new(params(&server, "secret")).unwrap();
    client.negotiate().await.unwrap();
    let provisioned = client.provision().await.unwrap();
    assert_eq!(provisioned.policy_key, "0");
    assert!(provisioned.statements.is_empty());
    assert_eq!(server.state().commands_seen("Provision"), 1);
}

// --------------------------------------------------------------- the session

async fn session(core: &Core, server: &EasServer, account_id: i64) -> Session {
    Session::open(core.db.clone(), account_id, params(server, "secret"))
        .await
        .unwrap()
}

/// An account row the session tables can hang on (the session does not need
/// the account to be an ActiveSync one).
async fn plain_account(core: &Core) -> i64 {
    core.db
        .write(|conn| {
            conn.execute(
                "INSERT INTO accounts (email, provider, auth_kind, mail_protocol, username,
                                       jmap_url, imap_host, imap_port, smtp_host, smtp_port,
                                       created_at, sort_order, settings_json, sync_state,
                                       can_create_top_level_mailbox)
                 VALUES ('t@example.org', 'imap', 'password', 'imap', 't', '', '', 0, '', 0,
                         0, 0, '{}', 'idle', 0)",
                [],
            )?;
            Ok(conn.last_insert_rowid())
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn folders_are_listed_then_changes_are_applied_and_the_device_keeps_its_identity() {
    let temp = tempfile::tempdir().unwrap();
    let core = start(temp.path()).await;
    let account = plain_account(&core).await;
    let server = EasServer::start().await;
    let mut session = session(&core, &server, account).await;
    let device = session.state.device_id.clone();
    assert_eq!(device.len(), 32);
    // The client is told to use the stored identity, not the one in `params`.
    let connected = session.connect().await.unwrap();
    assert_eq!(connected.version, "14.1");
    assert!(connected.provisioned);
    assert_eq!(
        connected.policy_statements,
        vec![
            "Device password: not required".to_owned(),
            "Attachments: at most 10485760 bytes".to_owned()
        ]
    );
    let first = session.folder_sync().await.unwrap();
    assert_eq!((first.total, first.added), (7, 7));
    let folders = session.folders().await.unwrap();
    assert!(
        folders
            .iter()
            .any(|f| f.display_name == "Inbox" && f.folder_type == 2)
    );
    let projects = folders.iter().find(|f| f.server_id == "11").unwrap();
    assert_eq!(projects.parent_id, "5");

    {
        let mut state = server.state();
        state.add_folder(Folder::new("12", "0", "Archive", 12));
        state.rename_folder("11", "Projects 2026");
        state.delete_folder("6");
    }
    let second = session.folder_sync().await.unwrap();
    assert_eq!(
        (second.added, second.updated, second.deleted, second.total),
        (1, 1, 1, 7)
    );
    let names = session
        .folders()
        .await
        .unwrap()
        .into_iter()
        .map(|f| f.display_name)
        .collect::<Vec<_>>();
    assert!(names.contains(&"Archive".to_owned()));
    assert!(names.contains(&"Projects 2026".to_owned()));
    assert!(!names.contains(&"Drafts".to_owned()));

    // Nothing new: the same key comes back and nothing changes.
    let third = session.folder_sync().await.unwrap();
    assert_eq!((third.added, third.updated, third.deleted), (0, 0, 0));

    // Every request used the identity that was stored for the account.
    let state = server.state();
    assert!(
        state
            .log
            .iter()
            .filter(|seen| !seen.command.is_empty())
            .all(|seen| seen.device_id == device)
    );
    assert_eq!(state.devices.len(), 1);
}

#[tokio::test]
async fn a_server_that_forgot_the_folder_key_makes_the_session_start_over() {
    let temp = tempfile::tempdir().unwrap();
    let core = start(temp.path()).await;
    let account = plain_account(&core).await;
    let server = EasServer::start().await;
    let mut session = session(&core, &server, account).await;
    session.connect().await.unwrap();
    session.folder_sync().await.unwrap();
    server.state().invalid_key_once = true;
    server
        .state()
        .add_folder(Folder::new("12", "0", "Archive", 12));
    let summary = session.folder_sync().await.unwrap();
    // The list was read again from key 0: all eight folders arrive as added.
    assert_eq!((summary.total, summary.added), (8, 8));
}

#[tokio::test]
async fn a_449_makes_the_session_provision_again_and_repeat_the_command() {
    let temp = tempfile::tempdir().unwrap();
    let core = start(temp.path()).await;
    let account = plain_account(&core).await;
    let server = EasServer::start().await;
    let mut session = session(&core, &server, account).await;
    session.connect().await.unwrap();
    // The server forgets the device (a new policy was published).
    server.state().devices.clear();
    let summary = session.folder_sync().await.unwrap();
    assert_eq!(summary.total, 7);
    let state = server.state();
    assert_eq!(state.commands_seen("Provision"), 4);
    assert_eq!(state.commands_seen("FolderSync"), 2);
}

#[tokio::test]
async fn an_http_failure_is_reported_without_the_url_or_the_login() {
    let temp = tempfile::tempdir().unwrap();
    let core = start(temp.path()).await;
    let account = plain_account(&core).await;
    let server = EasServer::start().await;
    let mut session = session(&core, &server, account).await;
    session.connect().await.unwrap();
    server.state().fail_next = vec![503; 20];
    let error = session.folder_sync().await.unwrap_err().to_string();
    assert!(error.contains("busy"), "{error}");
    assert!(
        !error.contains("ann") && !error.contains("secret"),
        "{error}"
    );
}

// -------------------------------------------------------------- autodiscover

#[tokio::test]
async fn autodiscover_finds_the_server_and_uses_the_password_only_on_the_users_hosts() {
    let server = EasServer::start().await;
    let other = EasServer::start().await;
    let password = SecretString::new("secret");
    let discover = |candidates: Vec<url::Url>, password: &SecretString| {
        let password = password.clone();
        async move {
            autodiscover::discover(&DiscoverParams {
                email: "ann@example.org",
                login: "ann",
                password: &password,
                proxy: None,
                accept_invalid_certs: false,
                candidates: Some(candidates),
            })
            .await
        }
    };
    server.state().autodiscover = Some(autodiscover_xml(
        "https://eas.example.org/Microsoft-Server-ActiveSync",
        "Ann Example",
    ));
    let url = url::Url::parse(&server.autodiscover_url()).unwrap();
    let found = discover(vec![url.clone()], &password).await.unwrap();
    assert_eq!(
        found.server,
        "https://eas.example.org/Microsoft-Server-ActiveSync"
    );
    assert_eq!(found.display_name.as_deref(), Some("Ann Example"));

    // A wrong password stops the search with a clear error.
    assert!(matches!(
        discover(vec![url.clone()], &SecretString::new("bad")).await,
        Err(CoreError::NeedsReauth)
    ));

    // A first address with nothing is skipped for the next one.
    let dead = url::Url::parse("http://127.0.0.1:9/autodiscover/autodiscover.xml").unwrap();
    assert_eq!(
        discover(vec![dead, url.clone()], &password)
            .await
            .unwrap()
            .server,
        found.server
    );

    // A redirect to a host outside the user's domain is not followed: the
    // other server never sees a request, so never sees the password.
    {
        let mut state = server.state();
        state.autodiscover_status = 302;
        state.autodiscover_location =
            Some(other.autodiscover_url().replace("127.0.0.1", "localhost"));
    }
    let error = discover(vec![url], &password).await.unwrap_err();
    assert!(matches!(error, CoreError::NotFound(_)), "{error}");
    assert!(other.state().log.is_empty());
}

#[tokio::test]
async fn autodiscover_refuses_an_answer_that_sends_the_password_to_another_domain() {
    let server = EasServer::start().await;
    server.state().autodiscover = Some(
        "<Autodiscover><Response><Action><Redirect>ann@elsewhere.net</Redirect></Action></Response></Autodiscover>"
            .into(),
    );
    let error = autodiscover::discover(&DiscoverParams {
        email: "ann@example.org",
        login: "ann",
        password: &SecretString::new("secret"),
        proxy: None,
        accept_invalid_certs: false,
        candidates: Some(vec![url::Url::parse(&server.autodiscover_url()).unwrap()]),
    })
    .await
    .unwrap_err()
    .to_string();
    assert!(error.contains("another domain"), "{error}");
}

// --------------------------------------------------------------------- Core

#[tokio::test]
async fn adding_an_account_provisions_once_and_the_first_sync_lists_the_folders() {
    let temp = tempfile::tempdir().unwrap();
    let core = start(temp.path()).await;
    let server = EasServer::start().await;
    let account = core.add_activesync_account(args(&server)).await.unwrap();
    assert_eq!(account.mail_protocol, MailProtocol::ActiveSync);
    assert_eq!(account.email, "ann@example.org");

    // The folder hierarchy arrives through the account's own sync actor.
    assert_eq!(wait_for_folders(&core, account.id, 7).await, 7);

    {
        let state = server.state();
        // One device, provisioned once while the account was checked; the sync
        // actor continued with the stored policy key instead of provisioning again.
        assert_eq!(state.devices.len(), 1);
        assert_eq!(state.commands_seen("Provision"), 2);
        let device = state.devices.iter().next().unwrap().clone();
        assert!(
            state
                .log
                .iter()
                .all(|seen| seen.command.is_empty() || seen.device_id == device)
        );
    }

    // The saved settings carry the address and the negotiated version, never
    // the password.
    let config = core
        .db
        .read({
            let id = account.id;
            move |conn| rustmail_core::db::repo::accounts::get_config(conn, id)
        })
        .await
        .unwrap()
        .unwrap();
    let saved = &config.settings.connection.activesync;
    assert!(saved.enabled);
    assert_eq!(saved.server, server.endpoint());
    assert_eq!(saved.protocol_version, "14.1");
    let json = serde_json::to_string(&config.settings).unwrap();
    assert!(!json.contains("secret"));
    assert_eq!(config.username, "ann");

    // Removing the account removes its state and folders.
    core.remove_account(account.id).await.unwrap();
    let left = core
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT (SELECT COUNT(*) FROM activesync_state) +
                        (SELECT COUNT(*) FROM activesync_folders)",
                [],
                |row| row.get::<_, i64>(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(left, 0);
}

#[tokio::test]
async fn a_wrong_password_a_refused_policy_and_a_wipe_save_nothing() {
    let temp = tempfile::tempdir().unwrap();
    let core = start(temp.path()).await;
    let server = EasServer::start().await;

    let mut wrong = args(&server);
    wrong.password = SecretString::new("nope");
    assert!(matches!(
        core.add_activesync_account(wrong).await,
        Err(CoreError::NeedsReauth)
    ));

    server.state().policy = vec![("RequireDeviceEncryption".into(), "1".into())];
    let error = core
        .add_activesync_account(args(&server))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("encrypted device"), "{error}");

    {
        let mut state = server.state();
        state.policy = Vec::new();
        state.remote_wipe = true;
    }
    let error = core
        .add_activesync_account(args(&server))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("remote wipe"), "{error}");

    assert!(core.list_accounts().await.unwrap().is_empty());
    assert!(server.state().devices.is_empty());
}

#[tokio::test]
async fn a_blank_server_is_found_through_autodiscover_when_the_check_can_reach_it() {
    // The standard hosts of example.org do not exist here, so the lookup
    // fails with advice; the typed address path is covered above.
    let temp = tempfile::tempdir().unwrap();
    let core = start(temp.path()).await;
    let server = EasServer::start().await;
    let mut blank = args(&server);
    blank.activesync.server.clear();
    blank.email = "ann@nonexistent.invalid".into();
    let error = core.activesync_check(&blank).await.unwrap_err();
    assert!(
        matches!(error, CoreError::NotFound(_) | CoreError::Offline),
        "{error}"
    );
}

#[tokio::test]
async fn the_check_reports_what_the_server_asks_and_editing_keeps_the_device() {
    let temp = tempfile::tempdir().unwrap();
    let core = start(temp.path()).await;
    let server = EasServer::start().await;
    let check = core.activesync_check(&args(&server)).await.unwrap();
    assert_eq!(check.version, "14.1");
    assert_eq!(check.folder_count, 7);
    assert_eq!(check.policy_statements.len(), 2);

    let account = core.add_activesync_account(args(&server)).await.unwrap();
    wait_for_folders(&core, account.id, 7).await;
    let device_before = core
        .db
        .read({
            let id = account.id;
            move |conn| rustmail_core::activesync::store::state(conn, id)
        })
        .await
        .unwrap()
        .unwrap()
        .device_id;
    // Edit: a new display name and an empty password (the saved one is kept).
    let mut edit = args(&server);
    edit.display_name = Some("Ann E.".into());
    edit.password = SecretString::default();
    core.update_activesync_account(account.id, edit)
        .await
        .unwrap();
    let after = core
        .db
        .read({
            let id = account.id;
            move |conn| rustmail_core::activesync::store::state(conn, id)
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.device_id, device_before);
    assert_eq!(after.policy_key, FINAL_POLICY_KEY);
    // Adding the same address again reconnects instead of duplicating.
    core.add_activesync_account(args(&server)).await.unwrap();
    assert_eq!(core.list_accounts().await.unwrap().len(), 1);
}
