//! Automatic replies (out of office) kept on the account's server. Adapted from
//! Flectar Mail's design: the app saves them to the server and reads them back,
//! so replies set in webmail show too; it never sends replies itself, so the
//! server keeps its own rules against replying to lists, automatic mail and
//! spam. Where they live depends on the account: the JMAP VacationResponse, the
//! Gmail API's vacation responder, a Microsoft 365 mailbox's automatic replies,
//! or, for other IMAP accounts, a Sieve script the app keeps through
//! ManageSieve. Other kinds of account say so instead of pretending.

use crate::accounts::secrets::{self, Slot};
use crate::db::repo;
use crate::error::{CoreError, Result};
use crate::models::{AccountConfig, AutoReply, MailProtocol, Provider};
use crate::{Core, auto_reply_gmail, jmap, oauth, proxy_url, sieve};

const UNSUPPORTED: &str = "Automatic replies cannot be set from here for this account: it \
     needs a Gmail, Microsoft 365, JMAP or IMAP account whose server offers ManageSieve. \
     Use the provider's own settings.";

/// Where an account keeps its replies.
enum Place {
    Jmap(Box<jmap::client::ConnectedClient>),
    Gmail(auto_reply_gmail::GmailReplies),
    Microsoft(crate::exchange::client::GraphMail),
    Sieve(Box<AccountConfig>, String),
}

impl Core {
    async fn auto_reply_place(&self, account_id: i64) -> Result<Place> {
        let config: AccountConfig = self
            .db
            .read(move |conn| repo::accounts::get_config(conn, account_id))
            .await?
            .ok_or_else(|| CoreError::NotFound("account".into()))?;
        if config.settings.connection.exchange.enabled {
            let settings = crate::exchange::settings_for(&config)?;
            if crate::exchange::is_work_offline(&settings) {
                return Err(CoreError::Offline);
            }
            let tokens = crate::exchange::tokens_for(account_id, &settings, &self.credentials);
            return Ok(Place::Microsoft(crate::exchange::client::GraphMail::new(
                &settings, tokens,
            )?));
        }
        match config.mail_protocol {
            MailProtocol::Jmap => {
                let secret =
                    secrets::load_async(self.credentials.clone(), account_id, Slot::Password)
                        .await?;
                let connected = jmap::client::connect(&config, &secret).await?;
                if !jmap::vacation::offered(&connected) {
                    return Err(CoreError::Other(UNSUPPORTED.into()));
                }
                Ok(Place::Jmap(Box::new(connected)))
            }
            MailProtocol::Imap if config.provider == Provider::Gmail => {
                let proxy = proxy_url::for_account(&self.db, &self.credentials, account_id).await?;
                let tokens: std::sync::Arc<dyn crate::exchange::client::AccessTokenSource> =
                    std::sync::Arc::new(GmailToken {
                        tokens: self.tokens.clone(),
                        account_id,
                    });
                let client = proxy_url::scoped(proxy, async {
                    auto_reply_gmail::GmailReplies::new(auto_reply_gmail::DEFAULT_BASE, tokens)
                })
                .await?;
                Ok(Place::Gmail(client))
            }
            MailProtocol::Imap if config.provider == Provider::Imap => {
                let secret =
                    secrets::load_async(self.credentials.clone(), account_id, Slot::Password)
                        .await?;
                Ok(Place::Sieve(Box::new(config), secret))
            }
            _ => Err(CoreError::Other(UNSUPPORTED.into())),
        }
    }

    /// Whether this account's automatic replies can be set from here.
    pub async fn auto_reply_supported(&self, account_id: i64) -> bool {
        match self.auto_reply_place(account_id).await {
            Ok(Place::Sieve(config, secret)) => sieve::offered(&config, &secret).await,
            Ok(_) => true,
            Err(_) => false,
        }
    }

    /// The account's automatic replies as its server keeps them.
    pub async fn auto_reply(&self, account_id: i64) -> Result<AutoReply> {
        match self.auto_reply_place(account_id).await? {
            Place::Jmap(connected) => jmap::vacation::read(&connected).await,
            Place::Gmail(client) => client.auto_reply().await,
            Place::Microsoft(client) => client.auto_reply().await,
            Place::Sieve(config, secret) => sieve::load(&config, &secret).await,
        }
    }

    /// Save `reply` on the account's server; returns it as the server keeps it
    /// now (whole seconds).
    pub async fn set_auto_reply(&self, account_id: i64, reply: AutoReply) -> Result<AutoReply> {
        if reply.text.chars().count() > 20_000 || reply.subject.chars().count() > 500 {
            return Err(CoreError::Other(
                "The reply or its subject is too long".into(),
            ));
        }
        if reply
            .starts_at
            .zip(reply.ends_at)
            .is_some_and(|(start, end)| end < start)
        {
            return Err(CoreError::Other(
                "The replies cannot end before they start".into(),
            ));
        }
        match self.auto_reply_place(account_id).await? {
            Place::Jmap(connected) => {
                if reply.contacts_only || reply.domain_only {
                    return Err(CoreError::Other(
                        "This server cannot limit replies to contacts or a domain.".into(),
                    ));
                }
                jmap::vacation::save(&connected, &reply).await
            }
            Place::Gmail(client) => client.set_auto_reply(&reply).await,
            Place::Microsoft(client) => client.set_auto_reply(&reply).await,
            Place::Sieve(config, secret) => {
                if reply.contacts_only {
                    return Err(CoreError::Other(
                        "A Sieve server cannot limit replies to your contacts; \
                         it can limit them to your own domain."
                            .into(),
                    ));
                }
                sieve::save(&config, &secret, &reply).await
            }
        }
    }

    /// Gmail needs a scope that signing in does not ask for. This opens the
    /// consent page (`open_url`) for `gmail.settings.basic`, keeping the
    /// calendar and tasks scopes the account already uses, and stores the
    /// widened tokens.
    pub async fn auto_reply_grant_google(
        &self,
        account_id: i64,
        open_url: impl FnOnce(String) -> std::result::Result<(), String> + Send,
    ) -> Result<()> {
        let proxy = proxy_url::for_account(&self.db, &self.credentials, account_id).await?;
        proxy_url::scoped(proxy, self.grant_gmail_settings(account_id, open_url)).await
    }

    async fn grant_gmail_settings(
        &self,
        account_id: i64,
        open_url: impl FnOnce(String) -> std::result::Result<(), String> + Send,
    ) -> Result<()> {
        let config: AccountConfig = self
            .db
            .read(move |conn| repo::accounts::get_config(conn, account_id))
            .await?
            .ok_or_else(|| CoreError::NotFound("account".into()))?;
        if config.provider != Provider::Gmail {
            return Err(CoreError::Auth("This needs a Gmail account".into()));
        }
        secrets::check_available_async(self.credentials.clone()).await?;
        let has_calendar = self
            .calendar_db
            .read(move |conn| repo::caldav::get_config(conn, account_id))
            .await?
            .is_some_and(|c| c.kind == "google");
        let has_tasks = self
            .db
            .read(move |conn| crate::tasks::remote_sync::list_states(conn))
            .await?
            .iter()
            .any(|s| s.account_id == account_id && s.enabled);
        let mut scopes = vec![auto_reply_gmail::GMAIL_SETTINGS_SCOPE];
        if has_calendar {
            scopes.push(oauth::providers::GOOGLE_CALENDAR_SCOPE);
        }
        if has_tasks {
            scopes.push(crate::tasks::google_tasks::GOOGLE_TASKS_SCOPE);
        }
        let outcome = tokio::select! {
            r = oauth::flow::authorize_with_broker(
                Provider::Gmail,
                &scopes,
                Some(&config.email),
                self.oauth_redirects.clone(),
                open_url,
            ) => r?,
            _ = self.oauth_cancel.notified() => {
                return Err(CoreError::Auth("sign-in cancelled".into()));
            }
        };
        if !outcome.email.eq_ignore_ascii_case(&config.email) {
            return Err(CoreError::Auth(format!(
                "consent was granted for {} - expected {}",
                outcome.email, config.email
            )));
        }
        self.tokens
            .store_initial(
                account_id,
                outcome.access_token,
                outcome.expires_in,
                outcome.refresh_token,
                outcome.client_id,
                outcome.client_secret,
            )
            .await
    }
}

struct GmailToken {
    tokens: crate::oauth::tokens::TokenProvider,
    account_id: i64,
}

#[async_trait::async_trait]
impl crate::exchange::client::AccessTokenSource for GmailToken {
    async fn access_token(&self) -> Result<String> {
        self.tokens
            .access_token(self.account_id, Provider::Gmail)
            .await
    }

    async fn invalidate(&self) {
        self.tokens.invalidate(self.account_id).await;
    }
}
