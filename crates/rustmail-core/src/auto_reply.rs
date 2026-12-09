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
        let scopes = self
            .google_scopes(account_id, &[auto_reply_gmail::GMAIL_SETTINGS_SCOPE])
            .await;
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
            .await?;
        // Later consents for other features keep this scope.
        crate::gmail_filters::remember_ids(
            &self.paths.data_dir,
            SETTINGS_SCOPE_FILE,
            account_id,
            &["granted".to_owned()],
        )
    }

    /// Every Google scope the account's features use now, plus `extra`.
    /// Scopes are fixed at consent time, so each new consent must name the
    /// ones granted before, or the account would lose them.
    pub(crate) async fn google_scopes(
        &self,
        account_id: i64,
        extra: &[&'static str],
    ) -> Vec<&'static str> {
        let mut scopes: Vec<&'static str> = extra.to_vec();
        let has_calendar = self
            .calendar_db
            .read(move |conn| repo::caldav::get_config(conn, account_id))
            .await
            .ok()
            .flatten()
            .is_some_and(|c| c.kind == "google");
        let has_tasks = self
            .db
            .read(|conn| crate::tasks::remote_sync::list_states(conn))
            .await
            .unwrap_or_default()
            .iter()
            .any(|s| s.account_id == account_id && s.enabled);
        let has_contacts = self
            .db
            .read(move |conn| repo::carddav::get_config(conn, account_id))
            .await
            .ok()
            .flatten()
            .is_some_and(|c| crate::carddav::is_google(&c.base_url));
        let has_settings =
            !crate::gmail_filters::ids_of(&self.paths.data_dir, SETTINGS_SCOPE_FILE, account_id)
                .is_empty();
        for (wanted, scope) in [
            (has_calendar, oauth::providers::GOOGLE_CALENDAR_SCOPE),
            (has_tasks, crate::tasks::google_tasks::GOOGLE_TASKS_SCOPE),
            (has_contacts, crate::carddav::GOOGLE_SCOPE),
            (has_settings, auto_reply_gmail::GMAIL_SETTINGS_SCOPE),
        ] {
            if wanted && !scopes.contains(&scope) {
                scopes.push(scope);
            }
        }
        scopes
    }
}

/// Which accounts granted `gmail.settings.basic` (kept in the data directory).
const SETTINGS_SCOPE_FILE: &str = "google-settings-scope.json";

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

/// What sending the filter rules to one account's server came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerRulesOutcome {
    pub email: String,
    /// Rules now on the server.
    pub sent: usize,
    /// The first enabled rule that stays in the app, and why.
    pub waiting: Option<(String, String)>,
    /// Why nothing was sent, when it was not.
    pub error: Option<String>,
}

/// The folder a rule action means on an account, from its folder list.
fn folder_for(folders: &[crate::models::FolderInfo], kind: &str, value: &str) -> Option<String> {
    let usable = |f: &&crate::models::FolderInfo| f.selectable && !f.is_jmap;
    let by_role = |role: &str| {
        folders
            .iter()
            .filter(usable)
            .find(|f| f.role.as_deref() == Some(role))
            .map(|f| f.imap_name.clone())
    };
    match kind {
        "archive" => by_role("archive"),
        "trash" => by_role("trash"),
        "spam" => by_role("spam"),
        "move" => {
            let wanted = value.trim().to_lowercase();
            if wanted.is_empty() {
                return None;
            }
            folders.iter().filter(usable).find_map(|f| {
                let last = f
                    .delimiter
                    .as_deref()
                    .filter(|d| !d.is_empty())
                    .and_then(|d| f.imap_name.rsplit(d).next())
                    .unwrap_or(&f.imap_name);
                (f.imap_name.to_lowercase() == wanted || last.to_lowercase() == wanted)
                    .then(|| f.imap_name.clone())
            })
        }
        _ => None,
    }
}

impl Core {
    /// Writes the filter rules the account's server can run into its Sieve
    /// script, for every IMAP account that has a server of its own. Rules the
    /// server cannot run, and every rule after the first of them, stay in the
    /// app. The result says, account by account, what happened; nothing here
    /// changes the rules in Settings.
    pub async fn send_rules_to_servers(&self) -> Result<Vec<ServerRulesOutcome>> {
        let rules = self.get_settings().await?.filter_rules;
        let mut outcomes = Vec::new();
        for account in self.list_accounts().await? {
            let email = account.email.clone();
            let place = self.auto_reply_place(account.id).await;
            match place {
                Ok(Place::Sieve(config, secret)) => {
                    if config.imap_host.trim().is_empty() {
                        continue;
                    }
                    let folders = self
                        .list_folders(Some(account.id))
                        .await
                        .unwrap_or_default();
                    let resolve = |kind: &str, value: &str| folder_for(&folders, kind, value);
                    outcomes.push(
                        match sieve::save_rules(&config, &secret, &rules, &resolve).await {
                            Ok(mirror) => ServerRulesOutcome {
                                email,
                                sent: mirror.sent,
                                waiting: mirror.stopped,
                                error: None,
                            },
                            Err(error) => ServerRulesOutcome {
                                email,
                                sent: 0,
                                waiting: None,
                                error: Some(error.to_string()),
                            },
                        },
                    );
                }
                Ok(Place::Gmail(client)) => {
                    let sent = async {
                        let labels = client.labels().await?;
                        let find = |name: &str| {
                            labels
                                .iter()
                                .find(|(_, n)| n.eq_ignore_ascii_case(name.trim()))
                                .map(|(id, _)| id.clone())
                        };
                        let compiled = crate::gmail_filters::compile(&rules, &find);
                        let sent = crate::gmail_filters::replace(
                            &client,
                            &self.paths.data_dir,
                            account.id,
                            &compiled,
                        )
                        .await?;
                        Ok::<_, CoreError>((sent, compiled.stopped))
                    }
                    .await;
                    outcomes.push(match sent {
                        Ok((sent, waiting)) => ServerRulesOutcome {
                            email,
                            sent,
                            waiting,
                            error: None,
                        },
                        Err(error) => ServerRulesOutcome {
                            email,
                            sent: 0,
                            waiting: None,
                            error: Some(error.to_string()),
                        },
                    });
                }
                Ok(Place::Microsoft(client)) => {
                    let compiled = crate::exchange::message_rules_compile(&rules);
                    let sent = client
                        .replace_rules(&self.paths.data_dir, account.id, &compiled)
                        .await;
                    outcomes.push(match sent {
                        Ok(sent) => ServerRulesOutcome {
                            email,
                            sent,
                            waiting: compiled.stopped,
                            error: None,
                        },
                        Err(error) => ServerRulesOutcome {
                            email,
                            sent: 0,
                            waiting: None,
                            error: Some(error.to_string()),
                        },
                    });
                }
                _ => {}
            }
        }
        Ok(outcomes)
    }
}

#[cfg(test)]
mod server_rules_tests {
    use super::*;
    use crate::models::FolderInfo;

    fn folder(name: &str, delimiter: &str, role: Option<&str>) -> FolderInfo {
        FolderInfo {
            id: 1,
            account_id: 1,
            parent_id: None,
            display_name: name.into(),
            is_jmap: false,
            imap_name: name.into(),
            delimiter: Some(delimiter.into()),
            role: role.map(str::to_owned),
            selectable: true,
            can_create_children: true,
            can_rename: true,
            can_delete: true,
        }
    }

    #[test]
    fn actions_find_their_folder_by_role_or_by_the_last_part_of_a_name() {
        let folders = vec![
            folder("INBOX", ".", Some("inbox")),
            folder("INBOX.Archive", ".", Some("archive")),
            folder("INBOX.Work.Bills", ".", None),
        ];
        assert_eq!(
            folder_for(&folders, "archive", "").as_deref(),
            Some("INBOX.Archive")
        );
        assert_eq!(folder_for(&folders, "trash", ""), None);
        assert_eq!(
            folder_for(&folders, "move", "bills").as_deref(),
            Some("INBOX.Work.Bills")
        );
        assert_eq!(
            folder_for(&folders, "move", "INBOX.work.bills").as_deref(),
            Some("INBOX.Work.Bills")
        );
        assert_eq!(folder_for(&folders, "move", "  "), None);
        assert_eq!(folder_for(&folders, "mark_read", ""), None);
    }
}
