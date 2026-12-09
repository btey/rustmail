//! The `Core` calls that find, check, add and edit an ActiveSync account.
//!
//! Adding an account proves the whole path before anything is saved: the
//! server is found (Autodiscover when no address was typed), the protocol
//! version is negotiated, the device is provisioned and the folder list is
//! read. Only then the account, its device identity and the policy key are
//! stored, so the first sync cycle continues from the same registration
//! instead of registering a second device.

use super::autodiscover::{self, DiscoverParams, Discovered};
use super::client::{ClientParams, EasClient, Reply, ServerInfo};
use super::settings::ActiveSyncSettings;
use super::store;
use super::wbxml::Node;
use crate::accounts::secrets::{self, Slot};
use crate::db::repo;
use crate::error::{CoreError, Result};
use crate::models::{
    Account, AccountSettings, AuthKind, MailConnectionSettings, MailProtocol, Provider,
    SecretString,
};
use crate::{Core, normalize_account_email};
use serde::{Deserialize, Serialize};

/// The proxy fields of the account form (the same fields as the other
/// HTTP-based account types).
pub type ActiveSyncProxy = crate::exchange::ExchangeProxy;

/// What the account form hands over.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AddActiveSyncAccountArgs {
    pub email: String,
    pub display_name: Option<String>,
    /// The login name; empty means the e-mail address.
    pub username: String,
    /// Never serialized. On an edit, empty keeps the saved password.
    #[serde(skip)]
    pub password: SecretString,
    /// The server address may be empty: Autodiscover then looks for it.
    pub activesync: ActiveSyncSettings,
    /// Accept a self-signed or privately issued server certificate.
    pub accept_invalid_certs: bool,
    /// Extra trusted roots (PEM) for a privately issued certificate.
    pub trusted_certificate_pem: String,
    /// Certificate chain (PEM) for a server that wants mutual TLS, and its
    /// key (never serialized; empty on an edit keeps the saved key).
    pub client_certificate_pem: String,
    #[serde(skip)]
    pub client_key_pem: SecretString,
    pub proxy: Option<ActiveSyncProxy>,
}

impl AddActiveSyncAccountArgs {
    /// The fields of the generic account form: the server address travels in
    /// `imap_host` (empty means "find it"), the TLS and proxy options in
    /// `connection`.
    pub(crate) fn from_password_args(args: &crate::models::AddPasswordAccountArgs) -> Self {
        let connection = &args.connection;
        Self {
            email: args.email.clone(),
            display_name: args.display_name.clone(),
            username: args.username.clone(),
            password: SecretString::new(args.password.clone()),
            activesync: ActiveSyncSettings {
                server: args.imap_host.trim().to_owned(),
                ..Default::default()
            },
            accept_invalid_certs: connection.accept_invalid_certs,
            trusted_certificate_pem: connection.trusted_certificate_pem.clone(),
            client_certificate_pem: connection.client_certificate_pem.clone(),
            client_key_pem: SecretString::new(args.client_key_pem.clone().unwrap_or_default()),
            proxy: Some(ActiveSyncProxy {
                kind: connection.proxy,
                host: connection.proxy_host.clone(),
                port: connection.proxy_port,
                username: connection.proxy_username.clone(),
                password: connection.proxy_password.clone(),
            }),
        }
    }
}

/// What a successful check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveSyncCheck {
    /// The service address that answered (normalized).
    pub server: String,
    pub version: String,
    pub server_version: String,
    /// What the server's policy asks, in plain words (empty without one).
    pub policy_statements: Vec<String>,
    pub folder_count: usize,
    /// The name Autodiscover reported for the mailbox, when it was used.
    pub display_name: Option<String>,
}

/// What a probe leaves behind for the account to continue from.
struct Probed {
    check: ActiveSyncCheck,
    policy_key: String,
}

fn login_of(args: &AddActiveSyncAccountArgs, email: &str) -> String {
    let typed = args.username.trim();
    if typed.is_empty() {
        email.to_owned()
    } else {
        typed.to_owned()
    }
}

fn count_folders(answer: &Node) -> Result<usize> {
    if !answer.is("FolderHierarchy", "FolderSync") {
        return Err(CoreError::Network(
            "The server's answer is not a FolderSync document.".into(),
        ));
    }
    match answer.child_text("FolderHierarchy", "Status") {
        Some("1") => {}
        other => {
            return Err(CoreError::Network(format!(
                "The server could not list the folders (FolderSync status {}).",
                other.unwrap_or("?")
            )));
        }
    }
    Ok(answer
        .child("FolderHierarchy", "Changes")
        .map_or(0, |changes| {
            changes.children_named("FolderHierarchy", "Add").count()
        }))
}

/// Negotiate, provision and read the folders with a device identity that is
/// not stored yet.
async fn probe(params: ClientParams, display_name: Option<String>) -> Result<Probed> {
    let mut client = EasClient::new(params)?;
    let info: ServerInfo = client.negotiate().await?;
    let mut statements = Vec::new();
    if info.supports("Provision") {
        statements = client.provision().await?.statements;
    }
    let request = Node::el("FolderHierarchy", "FolderSync").with(Node::text(
        "FolderHierarchy",
        "SyncKey",
        "0",
    ));
    let answer = match client.command("FolderSync", Some(&request)).await? {
        Reply::Ok(Some(answer)) => answer,
        Reply::Ok(None) => {
            return Err(CoreError::Network(
                "The server sent an empty FolderSync answer.".into(),
            ));
        }
        Reply::NeedsProvision => {
            statements = client.provision().await?.statements;
            match client.command("FolderSync", Some(&request)).await? {
                Reply::Ok(Some(answer)) => answer,
                _ => {
                    return Err(CoreError::Network(
                        "The server keeps asking for provisioning.".into(),
                    ));
                }
            }
        }
    };
    let folder_count = count_folders(&answer)?;
    Ok(Probed {
        check: ActiveSyncCheck {
            server: client.params().endpoint.to_string(),
            version: client.version().to_owned(),
            server_version: info.server_version,
            policy_statements: statements,
            folder_count,
            display_name,
        },
        policy_key: client.policy_key().to_owned(),
    })
}

impl Core {
    /// The ActiveSync address of `email`, found through Autodiscover. The
    /// password is sent only to the e-mail domain's own hosts.
    pub async fn activesync_discover(&self, args: &AddActiveSyncAccountArgs) -> Result<Discovered> {
        let email = normalize_account_email(&args.email)
            .ok_or_else(|| CoreError::Auth("enter a valid email address".into()))?;
        if args.password.is_empty() {
            return Err(CoreError::Auth("enter the password".into()));
        }
        let proxy = args
            .proxy
            .as_ref()
            .map(ActiveSyncProxy::url)
            .transpose()?
            .flatten();
        autodiscover::discover(&DiscoverParams {
            email: &email,
            login: &args.activesync.login_name(&login_of(args, &email)),
            password: &args.password,
            proxy: proxy.as_deref(),
            accept_invalid_certs: args.accept_invalid_certs,
            candidates: None,
        })
        .await
    }

    /// Resolve the server address (Autodiscover when it is blank) and build
    /// the connection parameters of the form.
    async fn activesync_params(
        &self,
        args: &AddActiveSyncAccountArgs,
        email: &str,
        device_id: &str,
        saved: Option<&MailConnectionSettings>,
    ) -> Result<(ClientParams, ActiveSyncSettings, Option<String>)> {
        let mut settings = args.activesync.clone();
        settings.enabled = true;
        let login = login_of(args, email);
        let mut connection = saved.cloned().unwrap_or_default();
        connection.accept_invalid_certs = args.accept_invalid_certs;
        if let Some(proxy) = &args.proxy {
            let mut proxy = proxy.clone();
            if proxy.password.is_empty() && proxy.username.trim() == connection.proxy_username {
                proxy.password = connection.proxy_password.clone();
            }
            proxy.apply(&mut connection);
        }
        let proxy_url = crate::proxy_url::for_connection(&connection)?;
        let mut display_name = None;
        if settings.server.trim().is_empty() {
            let found = autodiscover::discover(&DiscoverParams {
                email,
                login: &settings.login_name(&login),
                password: &args.password,
                proxy: proxy_url.as_deref(),
                accept_invalid_certs: args.accept_invalid_certs,
                candidates: None,
            })
            .await?;
            settings.server = found.server;
            display_name = found.display_name;
        }
        settings.validate()?;
        // The form's certificate; an empty key on an edit keeps the saved one.
        let client_key = if args.client_key_pem.is_empty() {
            connection.client_key_pem.clone()
        } else {
            args.client_key_pem.clone()
        };
        let params = ClientParams {
            endpoint: settings.endpoint()?,
            login: settings.login_name(&login),
            password: args.password.clone(),
            device_id: device_id.to_owned(),
            accept_invalid_certs: args.accept_invalid_certs,
            client_certificate_pem: args.client_certificate_pem.clone(),
            client_key_pem: client_key,
            trusted_certificate_pem: args.trusted_certificate_pem.clone(),
            proxy: proxy_url,
        };
        Ok((params, settings, display_name))
    }

    /// Check an ActiveSync account without saving it. This registers a device
    /// with the server just like adding the account does.
    pub async fn activesync_check(
        &self,
        args: &AddActiveSyncAccountArgs,
    ) -> Result<ActiveSyncCheck> {
        let email = normalize_account_email(&args.email)
            .ok_or_else(|| CoreError::Auth("enter a valid email address".into()))?;
        if args.password.is_empty() {
            return Err(CoreError::Auth("enter the password".into()));
        }
        let (params, _, display_name) = self
            .activesync_params(args, &email, &store::new_device_id(), None)
            .await?;
        Ok(probe(params, display_name).await?.check)
    }

    /// Add (or reconnect) an ActiveSync account. Nothing is saved unless the
    /// server accepted the sign-in, the device and the folder request.
    pub async fn add_activesync_account(&self, args: AddActiveSyncAccountArgs) -> Result<Account> {
        let email = normalize_account_email(&args.email)
            .ok_or_else(|| CoreError::Auth("enter a valid email address".into()))?;
        if args.password.is_empty() {
            return Err(CoreError::Auth("enter the password".into()));
        }
        secrets::check_available_async(self.credentials.clone()).await?;
        self.recover_incomplete_account_credentials().await?;
        let existing = self
            .db
            .read({
                let email = email.clone();
                move |conn| repo::accounts::find_by_email(conn, &email)
            })
            .await?;
        if let Some(existing) = &existing {
            if existing.mail_protocol != MailProtocol::ActiveSync {
                return Err(CoreError::Auth(format!(
                    "{} is already connected through {}; remove it first",
                    existing.email,
                    existing.provider.as_str()
                )));
            }
            return self.update_activesync_account(existing.id, args).await;
        }

        let device_id = store::new_device_id();
        let (params, settings, discovered_name) = self
            .activesync_params(&args, &email, &device_id, None)
            .await?;
        let probed = probe(params, discovered_name).await?;
        let mut settings = settings;
        settings.server.clone_from(&probed.check.server);
        settings.protocol_version.clone_from(&probed.check.version);

        let mut connection = MailConnectionSettings {
            activesync: settings,
            accept_invalid_certs: args.accept_invalid_certs,
            trusted_certificate_pem: args.trusted_certificate_pem.clone(),
            client_certificate_pem: args.client_certificate_pem.clone(),
            ..Default::default()
        };
        if let Some(proxy) = &args.proxy {
            proxy.apply(&mut connection);
        }
        let name = args
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or_else(|| probed.check.display_name.clone());
        let login = login_of(&args, &email);
        let (a_email, a_name, a_login) = (email.clone(), name, login);
        let (a_device, a_key, a_version) = (
            device_id,
            probed.policy_key.clone(),
            probed.check.version.clone(),
        );
        let id = self
            .db
            .write(move |conn| {
                let transaction = conn.transaction()?;
                let id = repo::accounts::insert_with_sync_state(
                    &transaction,
                    &repo::accounts::NewAccount {
                        email: &a_email,
                        display_name: a_name.as_deref(),
                        avatar_url: None,
                        provider: Provider::Imap,
                        auth_kind: AuthKind::Password,
                        mail_protocol: MailProtocol::ActiveSync,
                        username: &a_login,
                        jmap_url: "",
                        jmap_account_id: None,
                        imap_host: "",
                        imap_port: 0,
                        smtp_host: "",
                        smtp_port: 0,
                    },
                    repo::accounts::CREDENTIAL_SETUP_STATE,
                )?;
                repo::accounts::set_settings(
                    &transaction,
                    id,
                    &AccountSettings {
                        connection,
                        ..Default::default()
                    },
                )?;
                store::create_state(&transaction, id, &a_device, &a_key, &a_version)?;
                transaction.commit()?;
                Ok(id)
            })
            .await?;
        let stored = async {
            if let Some(proxy) = &args.proxy {
                self.save_exchange_proxy_password(id, proxy).await?;
            }
            if !args.client_key_pem.is_empty() {
                secrets::store_async(
                    self.credentials.clone(),
                    id,
                    Slot::ClientKey,
                    args.client_key_pem.expose().to_owned(),
                )
                .await?;
            }
            secrets::store_async(
                self.credentials.clone(),
                id,
                Slot::Password,
                args.password.expose().to_owned(),
            )
            .await?;
            self.db
                .write(move |conn| repo::accounts::set_sync_state(conn, id, "idle"))
                .await
        }
        .await;
        if let Err(error) = stored {
            self.rollback_incomplete_account_credentials(id).await;
            return Err(error);
        }
        let config = self
            .db
            .read(move |conn| repo::accounts::get_config(conn, id))
            .await?
            .ok_or_else(|| CoreError::NotFound("account".into()))?;
        self.spawn_actor(config).await;
        // The account's calendars follow with the first calendar cycle.
        if let Err(error) = self.activesync_enable_calendar(id, true).await {
            tracing::warn!(account_id = id, "activesync calendar link: {error}");
        }
        self.db
            .read(move |conn| repo::accounts::get(conn, id))
            .await?
            .ok_or_else(|| CoreError::NotFound("account".into()))
    }

    /// Change the settings of an ActiveSync account. An empty password keeps
    /// the saved one; a different server starts a new registration.
    pub async fn update_activesync_account(
        &self,
        account_id: i64,
        args: AddActiveSyncAccountArgs,
    ) -> Result<Account> {
        let config = self
            .db
            .read(move |conn| repo::accounts::get_config(conn, account_id))
            .await?
            .ok_or_else(|| CoreError::NotFound("account".into()))?;
        if config.mail_protocol != MailProtocol::ActiveSync {
            return Err(CoreError::Other(
                "this account is not an ActiveSync account".into(),
            ));
        }
        let config = secrets::hydrate_account(&self.credentials, &config).await;
        let mut args = args;
        // The form has no domain field (a login may carry `DOMAIN\user`).
        if args.activesync.domain.trim().is_empty() {
            args.activesync
                .domain
                .clone_from(&config.settings.connection.activesync.domain);
        }
        if args.password.is_empty() {
            args.password = SecretString::new(
                secrets::load_async(self.credentials.clone(), account_id, Slot::Password).await?,
            );
        }
        let email = config.email.clone();
        let state = self
            .db
            .write(move |conn| store::ensure_state(conn, account_id))
            .await?;
        let (params, settings, _) = self
            .activesync_params(
                &args,
                &email,
                &state.device_id,
                Some(&config.settings.connection),
            )
            .await?;
        let old_server = config.settings.connection.activesync.server.clone();
        let probed = probe(params, None).await?;
        let mut settings = settings;
        // The "Work offline" switch is not a field of the form: an edit keeps it.
        settings.work_offline = config.settings.connection.activesync.work_offline;
        settings.server.clone_from(&probed.check.server);
        settings.protocol_version.clone_from(&probed.check.version);
        let server_changed = old_server != settings.server;

        if let Some(handle) = self.handles.write().await.remove(&account_id) {
            handle.abort();
        }
        let login = login_of(&args, &email);
        let name = args
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let (a_proxy, a_accept) = (args.proxy.clone(), args.accept_invalid_certs);
        let (a_trusted, a_cert) = (
            args.trusted_certificate_pem.clone(),
            args.client_certificate_pem.clone(),
        );
        let (a_key, a_version) = (probed.policy_key.clone(), probed.check.version.clone());
        self.db
            .write(move |conn| {
                let transaction = conn.transaction()?;
                let mut stored = repo::accounts::get_config(&transaction, account_id)?
                    .ok_or_else(|| CoreError::NotFound("account".into()))?
                    .settings;
                stored.connection.activesync = settings;
                stored.connection.accept_invalid_certs = a_accept;
                stored.connection.trusted_certificate_pem = a_trusted;
                stored.connection.client_certificate_pem = a_cert;
                if let Some(proxy) = &a_proxy {
                    proxy.apply(&mut stored.connection);
                }
                repo::accounts::set_settings(&transaction, account_id, &stored)?;
                transaction.execute(
                    "UPDATE accounts SET username = ?2 WHERE id = ?1",
                    rusqlite::params![account_id, login],
                )?;
                if let Some(name) = name {
                    transaction.execute(
                        "UPDATE accounts SET display_name = ?2 WHERE id = ?1",
                        rusqlite::params![account_id, name],
                    )?;
                }
                if server_changed {
                    // Another server knows nothing of the old registration.
                    store::forget_provisioning(&transaction, account_id)?;
                }
                store::save_policy(&transaction, account_id, &a_key, &a_version)?;
                transaction.commit()?;
                Ok(())
            })
            .await?;
        if let Some(proxy) = &args.proxy {
            self.save_exchange_proxy_password(account_id, proxy).await?;
        }
        if args.client_certificate_pem.trim().is_empty() {
            let _ =
                secrets::delete_async(self.credentials.clone(), account_id, Slot::ClientKey).await;
        } else if !args.client_key_pem.is_empty() {
            secrets::store_async(
                self.credentials.clone(),
                account_id,
                Slot::ClientKey,
                args.client_key_pem.expose().to_owned(),
            )
            .await?;
        }
        secrets::store_async(
            self.credentials.clone(),
            account_id,
            Slot::Password,
            args.password.expose().to_owned(),
        )
        .await?;
        let config = self
            .db
            .read(move |conn| repo::accounts::get_config(conn, account_id))
            .await?
            .ok_or_else(|| CoreError::NotFound("account".into()))?;
        self.spawn_actor(config).await;
        self.db
            .read(move |conn| repo::accounts::get(conn, account_id))
            .await?
            .ok_or_else(|| CoreError::NotFound("account".into()))
    }

    /// The stored ActiveSync folder hierarchy of an account.
    pub async fn activesync_folders(&self, account_id: i64) -> Result<Vec<store::FolderRow>> {
        self.db
            .read(move |conn| store::folders(conn, account_id))
            .await
    }

    /// Work offline for one ActiveSync account only (the global switch of
    /// the Settings dialog is [`Core::set_work_offline`]). Turning it off
    /// wakes the account, so waiting changes are sent at once.
    pub async fn set_activesync_work_offline(&self, account_id: i64, offline: bool) -> Result<()> {
        let settings = self
            .db
            .write(move |conn| {
                let tx = conn.transaction()?;
                let mut config = repo::accounts::get_config(&tx, account_id)?
                    .ok_or_else(|| CoreError::NotFound("account".into()))?;
                if config.mail_protocol != MailProtocol::ActiveSync {
                    return Err(CoreError::Other(
                        "this account is not an ActiveSync account".into(),
                    ));
                }
                config.settings.connection.activesync.work_offline = offline;
                repo::accounts::set_settings(&tx, account_id, &config.settings)?;
                tx.commit()?;
                Ok(config.settings)
            })
            .await?;
        if let Some(handle) = self.handles.read().await.get(&account_id).cloned() {
            handle.update_settings(settings);
            if !offline {
                handle.send(crate::sync::engine::SyncCmd::SyncNow { complete: None });
            }
        }
        self.bus
            .emit(crate::events::CoreEvent::MailUpdated { thread_ids: vec![] });
        Ok(())
    }
}
