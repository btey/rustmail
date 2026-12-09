//! Exchange Online (Microsoft 365) accounts over Microsoft Graph, with no
//! IMAP/SMTP/EWS and no local proxy. See `ROADMAP.md`, Phase 12.
//!
//! - `settings`: per-account configuration and its validation.
//! - `auth`: OAuth 2.0 authorization code + PKCE, device code, token refresh.
//! - `client`: the Graph mail REST client (folders, delta, MIME, actions, send).

pub mod auth;
mod auto_replies;
mod message_rules;
pub(crate) use message_rules::Compiled as MessageRules;

/// The inbox rules for `rules`; see `message_rules`.
pub(crate) fn message_rules_compile(rules: &[crate::models::FilterRule]) -> MessageRules {
    message_rules::compile(rules)
}
pub mod client;
pub mod settings;
#[cfg(test)]
pub(crate) mod testing;
pub mod zones;

pub use settings::{ExchangeCloud, ExchangeEndpoint, ExchangeSettings, ExchangeSignIn};

/// What the setup form hands over once the user has signed in.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddExchangeAccountArgs {
    pub email: String,
    pub display_name: Option<String>,
    pub exchange: ExchangeSettings,
    /// The proxy of the account, used for the sign-in checks and saved with
    /// it; `None` leaves the account's saved proxy as it is (none for a new
    /// account).
    #[serde(default)]
    pub proxy: Option<ExchangeProxy>,
}

/// The proxy fields of the Exchange account form. The password is never
/// serialized; it goes to the credential store.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ExchangeProxy {
    pub kind: crate::models::ProxyKind,
    pub host: String,
    pub port: u16,
    pub username: String,
    #[serde(skip)]
    pub password: crate::models::SecretString,
}

impl ExchangeProxy {
    /// The proxy fields of a stored account (the password stays empty).
    pub fn from_connection(connection: &crate::models::MailConnectionSettings) -> Self {
        Self {
            kind: connection.proxy,
            host: connection.proxy_host.clone(),
            port: connection.proxy_port,
            username: connection.proxy_username.clone(),
            password: Default::default(),
        }
    }

    /// Write these fields into the account's connection settings. Without a
    /// proxy there is no login either.
    pub(crate) fn apply(&self, connection: &mut crate::models::MailConnectionSettings) {
        connection.proxy = self.kind;
        let system = self.kind == crate::models::ProxyKind::System;
        connection.proxy_host = if system {
            String::new()
        } else {
            self.host.trim().to_owned()
        };
        connection.proxy_port = if system { 0 } else { self.port };
        let with_proxy = !matches!(
            self.kind,
            crate::models::ProxyKind::None | crate::models::ProxyKind::System
        );
        connection.proxy_username = if with_proxy {
            self.username.trim().to_owned()
        } else {
            String::new()
        };
        connection.proxy_password = if with_proxy && !connection.proxy_username.is_empty() {
            self.password.clone()
        } else {
            Default::default()
        };
    }

    /// The URL for the HTTP clients; `None` without a proxy.
    pub fn url(&self) -> Result<Option<String>> {
        let mut connection = crate::models::MailConnectionSettings::default();
        self.apply(&mut connection);
        crate::proxy_url::for_connection(&connection)
    }
}

pub(crate) mod calendar;
pub(crate) mod contacts;
pub(crate) mod draft;
pub mod recurrence;
pub(crate) mod sync;
pub(crate) mod todo;
pub use sync::{WatchedFolder, set_watch_poll_millis_for_tests, set_watched_folders, stub_kind};

use crate::accounts::secrets::CredentialStoreHandle;
use crate::error::{CoreError, Result};
use crate::models::AccountConfig;
use crate::sync::engine::SyncCtx;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

type TokenRegistry = Mutex<HashMap<i64, (ExchangeSettings, Arc<auth::ExchangeTokens>)>>;

/// One token cache per account, shared by the sync actor and the sender, so a
/// rotated refresh token is never overwritten by a second holder of the old one.
pub(crate) fn tokens_for(
    account_id: i64,
    settings: &ExchangeSettings,
    credentials: &CredentialStoreHandle,
) -> Arc<auth::ExchangeTokens> {
    static REGISTRY: OnceLock<TokenRegistry> = OnceLock::new();
    let mut registry = REGISTRY
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((known, tokens)) = registry.get(&account_id)
        && known == settings
    {
        return tokens.clone();
    }
    let tokens = auth::ExchangeTokens::new(account_id, settings.clone(), credentials.clone());
    registry.insert(account_id, (settings.clone(), tokens.clone()));
    tokens
}

/// The account's Exchange settings with its proxy setting applied: an HTTP
/// (CONNECT) proxy, or a SOCKS5 proxy that resolves the host names itself
/// (`socks5h`). A proxy login, when set, travels in the URL's user info.
pub(crate) fn settings_for(config: &AccountConfig) -> Result<ExchangeSettings> {
    let mut settings = config.settings.connection.exchange.clone();
    if let Some(url) = crate::proxy_url::for_connection(&config.settings.connection)? {
        settings.proxy_url = url;
    }
    Ok(settings)
}

type DirectoryCache = Mutex<HashMap<i64, Vec<(String, String)>>>;

const DIRECTORY_CACHE_PER_ACCOUNT: usize = 200;

fn directory_cache() -> &'static DirectoryCache {
    static CACHE: OnceLock<DirectoryCache> = OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

/// Keep what the organization directory answered, in memory only, so the
/// composer can offer it as the user types without waiting for the network.
pub(crate) fn remember_directory(account_id: i64, hits: &[(String, String)]) {
    let mut cache = directory_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let known = cache.entry(account_id).or_default();
    for (name, email) in hits {
        if !known
            .iter()
            .any(|(_, known_email)| known_email.eq_ignore_ascii_case(email))
        {
            known.push((name.clone(), email.clone()));
        }
    }
    let excess = known.len().saturating_sub(DIRECTORY_CACHE_PER_ACCOUNT);
    known.drain(..excess);
}

/// Directory entries heard earlier that match `query` (name or address).
pub fn cached_directory(
    account_id: Option<i64>,
    query: &str,
    limit: usize,
) -> Vec<(String, String)> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    let cache = directory_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache
        .iter()
        .filter(|(id, _)| account_id.is_none_or(|wanted| wanted == **id))
        .flat_map(|(_, entries)| entries.iter())
        .filter(|(name, email)| {
            name.to_lowercase().contains(&needle) || email.to_lowercase().contains(&needle)
        })
        .take(limit)
        .cloned()
        .collect()
}

pub(crate) fn forget_directory(account_id: i64) {
    directory_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&account_id);
}

static GLOBAL_WORK_OFFLINE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// The "Work offline" switch of the Settings dialog (all accounts).
pub fn set_global_work_offline(offline: bool) {
    GLOBAL_WORK_OFFLINE.store(offline, std::sync::atomic::Ordering::Relaxed);
}

/// The global "Work offline" switch (all accounts, every protocol).
pub fn global_work_offline() -> bool {
    GLOBAL_WORK_OFFLINE.load(std::sync::atomic::Ordering::Relaxed)
}

/// Whether the account must stay off the network: the global switch or the
/// account's own.
pub fn is_work_offline(settings: &ExchangeSettings) -> bool {
    settings.work_offline || GLOBAL_WORK_OFFLINE.load(std::sync::atomic::Ordering::Relaxed)
}

/// A Graph client for the account, using its stored credentials. While the
/// account works offline this fails at once with [`CoreError::Offline`]
/// instead of waiting for a connection that is not wanted.
pub(crate) fn graph_for(ctx: &SyncCtx, config: &AccountConfig) -> Result<client::GraphMail> {
    let settings = settings_for(config)?;
    if is_work_offline(&settings) {
        return Err(crate::error::CoreError::Offline);
    }
    let tokens = tokens_for(config.id, &settings, &ctx.credentials);
    client::GraphMail::new(&settings, tokens)
}

/// The value of a header in the head of a built message (unfolded, trimmed).
fn header_value(raw: &[u8], name: &str) -> Option<String> {
    let end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap_or(raw.len());
    let head = String::from_utf8_lossy(&raw[..end]).into_owned();
    let mut found: Option<String> = None;
    for line in head.split("\r\n") {
        if line.starts_with([' ', '\t']) {
            if let Some(value) = found.as_mut() {
                value.push_str(line.trim());
            }
        } else if found.is_some() {
            break;
        } else if let Some((key, value)) = line.split_once(':')
            && key.trim().eq_ignore_ascii_case(name)
        {
            found = Some(value.trim().to_owned());
        }
    }
    found.filter(|value| !value.is_empty())
}

/// Send a built message through Microsoft 365 (which files the Sent Items copy).
pub(crate) async fn send_raw(
    ctx: &SyncCtx,
    config: &AccountConfig,
    draft_id: i64,
    raw: &[u8],
) -> Result<()> {
    // The send dispatcher keeps the account as it was when it started, so a
    // setting changed since (the draft switch, the offline switch, the proxy)
    // is read again from the database for every send.
    let account_id = config.id;
    let current = ctx
        .db
        .read(move |conn| crate::db::repo::accounts::get_config(conn, account_id))
        .await
        .ok()
        .flatten();
    let config = current.as_ref().unwrap_or(config);
    let sent = if raw.len() > client::MAX_SIMPLE_MIME_BYTES {
        draft::send_large(ctx, config, draft_id).await
    } else if config.settings.connection.exchange.send_through_draft() {
        let message_id = header_value(raw, "message-id");
        let graph = graph_for(ctx, config)?;
        match graph
            .send_via_draft_or_refused(raw, message_id.as_deref())
            .await
        {
            Ok(client::DraftStep::Done(())) => Ok(()),
            // The draft route itself was refused (permission or feature), and
            // nothing was sent: this one message goes out with `sendMail`.
            Ok(client::DraftStep::Refused(error)) => {
                tracing::info!(
                    account_id = config.id,
                    "exchange send: drafts refused ({error}), using sendMail for this message"
                );
                graph.send_mime(raw).await
            }
            Err(error) => Err(error),
        }
    } else {
        graph_for(ctx, config)?.send_mime(raw).await
    };
    match sent {
        Ok(()) => {}
        Err(CoreError::SendUncertain(note)) => {
            // The request may have been processed. Sent Items tells: a copy
            // there means Microsoft 365 took the message.
            let delivered = match header_value(raw, "message-id") {
                Some(id) => graph_for(ctx, config)?
                    .sent_copy_exists(&id)
                    .await
                    .unwrap_or(false),
                None => false,
            };
            if !delivered {
                return Err(CoreError::SendUncertain(format!(
                    "{note}; Sent Items holds no copy of it yet, so it is not sent again automatically"
                )));
            }
            tracing::info!(
                account_id = config.id,
                "exchange send: the answer was lost but Sent Items holds the message"
            );
        }
        Err(error) => return Err(client::during("sending a message", error)),
    }
    // The server copy of the draft (if one was pushed) is not wanted now.
    draft::discard_after_send(ctx, config, draft_id).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_message_id_is_read_from_the_head_only() {
        let raw = b"From: a@b.c\r\nMessage-ID:\r\n <abc@example.org>\r\nSubject: x\r\n\r\nMessage-ID: <body@x>\r\n";
        assert_eq!(
            header_value(raw, "message-id").as_deref(),
            Some("<abc@example.org>")
        );
        assert_eq!(
            header_value(b"Subject: x\r\n\r\nMessage-ID: <b@x>", "message-id"),
            None
        );
    }
    use crate::models::{AccountSettings, AuthKind, MailProtocol, Provider, ProxyKind};

    fn config(proxy: ProxyKind, host: &str, port: u16) -> AccountConfig {
        let mut settings = AccountSettings::default();
        settings.connection.exchange.enabled = true;
        settings.connection.proxy = proxy;
        settings.connection.proxy_host = host.into();
        settings.connection.proxy_port = port;
        AccountConfig {
            id: 1,
            email: "me@example.org".into(),
            display_name: None,
            avatar_url: None,
            provider: Provider::Imap,
            auth_kind: AuthKind::Password,
            mail_protocol: MailProtocol::Exchange,
            username: "me@example.org".into(),
            jmap_url: String::new(),
            jmap_account_id: None,
            imap_host: String::new(),
            imap_port: 0,
            smtp_host: String::new(),
            smtp_port: 0,
            settings,
        }
    }

    #[test]
    fn the_global_and_the_account_switch_each_take_an_account_offline() {
        let mut settings = ExchangeSettings::default();
        assert!(!is_work_offline(&settings));
        settings.work_offline = true;
        assert!(is_work_offline(&settings));
        settings.work_offline = false;
        set_global_work_offline(true);
        let global = is_work_offline(&settings);
        set_global_work_offline(false);
        assert!(global && !is_work_offline(&settings));
    }

    #[test]
    fn the_account_proxy_setting_reaches_the_exchange_settings() {
        assert!(
            settings_for(&config(ProxyKind::None, "", 0))
                .unwrap()
                .proxy()
                .is_none()
        );
        let http = settings_for(&config(ProxyKind::Http, "proxy.example.org", 3128)).unwrap();
        assert_eq!(http.proxy(), Some("http://proxy.example.org:3128/"));
        assert!(settings_for(&config(ProxyKind::Http, "", 3128)).is_err());
        assert!(settings_for(&config(ProxyKind::Http, "proxy.example.org", 0)).is_err());
        let socks = settings_for(&config(ProxyKind::Socks5, "proxy.example.org", 1080)).unwrap();
        assert_eq!(socks.proxy(), Some("socks5h://proxy.example.org:1080"));
        let mut with_login = config(ProxyKind::Socks5, "proxy.example.org", 1080);
        with_login.settings.connection.proxy_username = "ben".into();
        with_login.settings.connection.proxy_password =
            crate::models::SecretString::new("p@ss/word");
        assert_eq!(
            settings_for(&with_login).unwrap().proxy(),
            Some("socks5h://ben:p%40ss%2Fword@proxy.example.org:1080")
        );
        assert!(settings_for(&config(ProxyKind::Socks5, "", 1080)).is_err());
        assert!(settings_for(&config(ProxyKind::Socks5, "proxy.example.org", 0)).is_err());
    }
}
