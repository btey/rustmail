//! `Core` entry points for the optional Microsoft To Do / Google Tasks sync
//! (see [`super::remote_sync`]): which accounts can sync, the lists a provider
//! offers, turning a list on or off, the permission step Google needs, and the
//! loop that runs the cycles.

use super::ColumnSet;
use super::TaskListChoice;
use super::google_tasks::{self, GoogleTasks};
use super::remote_sync::{
    self, PROVIDER_ACTIVESYNC, PROVIDER_GOOGLE, PROVIDER_GRAPH, RemoteSyncState, RemoteTasks,
};
use crate::accounts::secrets;
use crate::db::repo;
use crate::events::CoreEvent;
use crate::exchange::client::{AccessTokenSource, GraphMail};
use crate::models::{AccountConfig, MailProtocol, Provider};
use crate::oauth::tokens::TokenProvider;
use crate::{Core, CoreError, oauth, proxy_url};
use async_trait::async_trait;

type Result<T> = crate::error::Result<T>;

/// How often the lists are read when nothing else wakes the loop.
const POLL_SECS: u64 = 5 * 60;

/// One cycle at a time: the loop, "sync now" and the tests share this.
static CYCLE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A mail account that can sync tasks, as the Tasks settings show it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSyncInfo {
    pub account_id: i64,
    pub email: String,
    /// `graph` (Microsoft To Do) or `google` (Google Tasks).
    pub provider: String,
    pub enabled: bool,
    /// The first synced list, when there is one.
    pub list_id: String,
    pub list_name: String,
    pub project_id: Option<i64>,
    pub last_synced_at: Option<i64>,
    pub last_error: Option<String>,
}

fn info(config: &AccountConfig, provider: &str, states: &[RemoteSyncState]) -> RemoteSyncInfo {
    let first = states.iter().find(|state| state.enabled);
    let shown = first.or(states.first());
    RemoteSyncInfo {
        account_id: config.id,
        email: config.email.clone(),
        provider: provider.to_owned(),
        enabled: first.is_some(),
        list_id: first.map(|s| s.list_id.clone()).unwrap_or_default(),
        list_name: first.map(|s| s.list_name.clone()).unwrap_or_default(),
        project_id: first.and_then(|s| s.project_id),
        last_synced_at: shown.and_then(|s| s.last_synced_at),
        last_error: shown.and_then(|s| s.last_error.clone()),
    }
}

/// Which service an account's tasks live in: Microsoft 365 accounts (Exchange
/// Online) use To Do, Gmail accounts Google Tasks, Exchange ActiveSync
/// accounts their task folders; nothing else syncs this way.
pub fn provider_of(config: &AccountConfig) -> Option<&'static str> {
    if config.mail_protocol == MailProtocol::ActiveSync {
        Some(PROVIDER_ACTIVESYNC)
    } else if config.settings.connection.exchange.enabled {
        Some(PROVIDER_GRAPH)
    } else if config.provider == Provider::Gmail {
        Some(PROVIDER_GOOGLE)
    } else {
        None
    }
}

struct GoogleToken {
    tokens: TokenProvider,
    account_id: i64,
}

#[async_trait]
impl AccessTokenSource for GoogleToken {
    async fn access_token(&self) -> Result<String> {
        self.tokens
            .access_token(self.account_id, Provider::Gmail)
            .await
    }

    async fn invalidate(&self) {
        self.tokens.invalidate(self.account_id).await;
    }
}

impl Core {
    async fn remote_config(&self, account_id: i64) -> Result<(AccountConfig, &'static str)> {
        let config = self
            .db
            .read(move |conn| repo::accounts::get_config(conn, account_id))
            .await?
            .ok_or_else(|| CoreError::NotFound("account".into()))?;
        let provider = provider_of(&config).ok_or_else(|| {
            CoreError::NotFound("a Microsoft 365, Google or ActiveSync account".into())
        })?;
        Ok((config, provider))
    }

    /// The provider client of an account. A Microsoft 365 account that works
    /// offline fails at once with [`CoreError::Offline`].
    async fn remote_api(&self, account_id: i64) -> Result<Box<dyn RemoteTasks>> {
        let (config, provider) = self.remote_config(account_id).await?;
        if provider == PROVIDER_ACTIVESYNC {
            let tasks = crate::activesync::tasks::EasTasks::open(
                self.db.clone(),
                &self.credentials,
                &config,
            )
            .await?;
            return Ok(Box::new(tasks));
        }
        if provider == PROVIDER_GRAPH {
            let settings = crate::exchange::settings_for(&config)?;
            if crate::exchange::is_work_offline(&settings) {
                return Err(CoreError::Offline);
            }
            let tokens = crate::exchange::tokens_for(account_id, &settings, &self.credentials);
            return Ok(Box::new(GraphMail::new(&settings, tokens)?));
        }
        let proxy = proxy_url::for_account(&self.db, &self.credentials, account_id).await?;
        let token: std::sync::Arc<dyn AccessTokenSource> = std::sync::Arc::new(GoogleToken {
            tokens: self.tokens.clone(),
            account_id,
        });
        let client = proxy_url::scoped(proxy, async {
            GoogleTasks::new(google_tasks::DEFAULT_BASE, token)
        })
        .await?;
        Ok(Box::new(client))
    }

    /// The accounts that can sync tasks with their service (Microsoft 365 and
    /// Gmail accounts) and what each syncs now.
    pub async fn task_remote_accounts(&self) -> Result<Vec<RemoteSyncInfo>> {
        let (configs, states) = self
            .db
            .read(|conn| {
                Ok((
                    repo::accounts::list_configs(conn)?,
                    remote_sync::list_states(conn)?,
                ))
            })
            .await?;
        Ok(configs
            .iter()
            .filter_map(|config| {
                let provider = provider_of(config)?;
                let mine: Vec<RemoteSyncState> = states
                    .iter()
                    .filter(|state| state.account_id == config.id)
                    .cloned()
                    .collect();
                Some(info(config, provider, &mine))
            })
            .collect())
    }

    /// The projects a list could fill: live projects that no CalDAV, To Do or
    /// Google list fills yet, as `(id, name)`.
    pub async fn task_remote_projects(&self) -> Result<Vec<(i64, String)>> {
        self.db
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, name FROM task_projects
                     WHERE deleted_at IS NULL
                       AND id NOT IN (SELECT project_id FROM task_remote_sync
                                      WHERE project_id IS NOT NULL)
                       AND id NOT IN (SELECT project_id FROM task_caldav_sync
                                      WHERE project_id IS NOT NULL)
                     ORDER BY position, id",
                )?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await
    }

    /// Ask the service for the account's task lists (`url` of a choice is the
    /// list id). Google answers [`google_tasks::CONSENT_NEEDED`] until
    /// [`Self::task_remote_grant_google`] was done.
    pub async fn task_remote_lists(&self, account_id: i64) -> Result<Vec<TaskListChoice>> {
        let api = self.remote_api(account_id).await?;
        Ok(api
            .lists()
            .await?
            .into_iter()
            .map(|list| TaskListChoice {
                url: list.id,
                name: list.name,
            })
            .collect())
    }

    /// Sync the account's tasks with `list`, or stop with `None` (every list of
    /// the account). With `project_id` the list fills that existing project.
    pub async fn task_remote_set(
        &self,
        account_id: i64,
        list: Option<TaskListChoice>,
        project_id: Option<i64>,
    ) -> Result<RemoteSyncInfo> {
        let (config, provider) = self.remote_config(account_id).await?;
        let columns = ColumnSet::from_setting(&self.get_settings().await?.task_project_columns);
        let states = self
            .db
            .write(move |conn| {
                remote_sync::configure(
                    conn,
                    account_id,
                    provider,
                    list.as_ref().map(|l| (l.url.as_str(), l.name.as_str())),
                    project_id,
                    columns,
                )
            })
            .await?;
        self.bus.emit(CoreEvent::TasksChanged);
        self.task_remote_now().await;
        Ok(info(&config, provider, &states))
    }

    /// Google Tasks needs a scope that signing in does not ask for. This opens
    /// the consent page (`open_url`) with the tasks scope, keeping the
    /// calendar scope when the account has a Google calendar connection, and
    /// stores the widened tokens. Nothing is requested until this is called.
    pub async fn task_remote_grant_google(
        &self,
        account_id: i64,
        open_url: impl FnOnce(String) -> std::result::Result<(), String> + Send,
    ) -> Result<()> {
        let proxy = proxy_url::for_account(&self.db, &self.credentials, account_id).await?;
        proxy_url::scoped(proxy, self.grant_google_in_proxy(account_id, open_url)).await
    }

    async fn grant_google_in_proxy(
        &self,
        account_id: i64,
        open_url: impl FnOnce(String) -> std::result::Result<(), String> + Send,
    ) -> Result<()> {
        let (config, provider) = self.remote_config(account_id).await?;
        if provider != PROVIDER_GOOGLE {
            return Err(CoreError::Auth("Google Tasks needs a Gmail account".into()));
        }
        secrets::check_available_async(self.credentials.clone()).await?;
        // Scopes are fixed at consent time: a Google calendar connection keeps
        // its own.
        let has_calendar = self
            .calendar_db
            .read(move |conn| repo::caldav::get_config(conn, account_id))
            .await?
            .is_some_and(|c| c.kind == "google");
        let mut scopes = vec![google_tasks::GOOGLE_TASKS_SCOPE];
        if has_calendar {
            scopes.push(oauth::providers::GOOGLE_CALENDAR_SCOPE);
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

    /// Run the cycles now (the Tasks view was opened, or the user asked).
    pub async fn task_remote_now(&self) {
        self.task_remote_cycle(false).await;
    }

    async fn task_remote_cycle(&self, only_unsent: bool) {
        let _one_at_a_time = CYCLE.lock().await;
        let (states, unsent) = match self
            .db
            .read(|conn| {
                Ok((
                    remote_sync::list_states(conn)?,
                    remote_sync::accounts_with_unsent_changes(conn)?,
                ))
            })
            .await
        {
            Ok(found) => found,
            Err(error) => {
                tracing::warn!("task sync could not read its state: {error}");
                return;
            }
        };
        let mut accounts: Vec<i64> = states
            .iter()
            .filter(|state| state.enabled)
            .map(|state| state.account_id)
            .collect();
        accounts.dedup();
        for account_id in accounts {
            if only_unsent && !unsent.contains(&account_id) {
                continue;
            }
            let outcome = match self.remote_api(account_id).await {
                Ok(api) => {
                    remote_sync::sync_account_lists(&self.db, &self.bus, api.as_ref(), account_id)
                        .await
                        .map(|_| ())
                }
                Err(error) => {
                    if !matches!(error, CoreError::Offline) {
                        let _ = remote_sync::store_account_error(
                            &self.db,
                            account_id,
                            error.to_string(),
                        )
                        .await;
                    }
                    Err(error)
                }
            };
            if let Err(error) = outcome {
                tracing::warn!("task sync for account {account_id} failed: {error}");
            }
        }
    }

    /// Long-lived loop: a few seconds after a task changes the lists with
    /// unsent changes are synced, and every few minutes all of them are read.
    pub(crate) async fn task_remote_loop(&self) {
        use tokio::sync::broadcast::error::RecvError;
        let mut rx = self.bus.subscribe();
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(POLL_SECS));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        loop {
            tokio::select! {
                _ = ticker.tick() => self.task_remote_cycle(false).await,
                event = rx.recv() => match event {
                    Ok(CoreEvent::TasksChanged) => {
                        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                        while rx.try_recv().is_ok() {}
                        self.task_remote_cycle(true).await;
                    }
                    Ok(_) => {}
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => break,
                },
            }
        }
    }
}
