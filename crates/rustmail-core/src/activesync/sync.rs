//! The sync actor of an ActiveSync account.
//!
//! A cycle connects, negotiates the protocol version, provisions the device
//! when the server wants it, reads the folder hierarchy and then the mail
//! (`mail::run_cycle`). Calendar and contacts plug in after it in [`cycle`].
//!
//! Between cycles the actor holds a `Ping` (push, see `ping.rs`) when the
//! server supports it: a change in a watched folder wakes it at once and only
//! those folders are read ([`light_cycle`]); a full cycle still runs every
//! sync interval. Without `Ping`, or after repeated failures, it polls.
//! A failing cycle backs off (never a tight loop), a refused password waits
//! for the person, and "Work offline" makes no request at all.

use super::client::ClientParams;
use super::ping::{self, Heartbeat};
use super::session::Session;
use super::store;
use crate::accounts::secrets::{self, CredentialStoreHandle, Slot};
use crate::error::{CoreError, Result};
use crate::models::{AccountConfig, MailProtocol, SecretString};
use crate::sync::engine::{PriorityFetchCmd, SyncCmd, SyncCtx, set_state, set_state_error};
use std::collections::HashSet;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};

pub(crate) fn spawn(
    ctx: SyncCtx,
    config: AccountConfig,
    rx: mpsc::Receiver<SyncCmd>,
    body_rx: mpsc::Receiver<PriorityFetchCmd>,
    settings_rx: watch::Receiver<crate::models::AccountSettings>,
) -> Vec<tokio::task::JoinHandle<()>> {
    debug_assert_eq!(config.mail_protocol, MailProtocol::ActiveSync);
    vec![
        tokio::spawn(actor(ctx.clone(), config.clone(), rx, settings_rx)),
        tokio::spawn(super::mail_actions::body_actor(ctx, config, body_rx)),
    ]
}

/// The connection parameters of a stored account: the saved address, the
/// password from the credential store and the account's proxy and TLS
/// options. The device identity is filled in by [`Session::open`].
pub(crate) async fn client_params(
    credentials: &CredentialStoreHandle,
    config: &AccountConfig,
) -> Result<ClientParams> {
    // Working offline: no request leaves this computer, whoever asks.
    if config.settings.connection.activesync.is_work_offline() {
        return Err(CoreError::Offline);
    }
    let hydrated = secrets::hydrate_account(credentials, config).await;
    let password = secrets::load_async(credentials.clone(), config.id, Slot::Password).await?;
    let connection = &hydrated.settings.connection;
    let eas = &connection.activesync;
    Ok(ClientParams {
        endpoint: eas.endpoint()?,
        login: eas.login_name(&config.username),
        password: SecretString::new(password),
        device_id: String::new(),
        accept_invalid_certs: connection.accept_invalid_certs,
        client_certificate_pem: connection.client_certificate_pem.clone(),
        client_key_pem: connection.client_key_pem.clone(),
        trusted_certificate_pem: connection.trusted_certificate_pem.clone(),
        proxy: crate::proxy_url::for_connection(connection)?,
    })
}

fn finish_waiters(
    waiters: &mut Vec<tokio::sync::oneshot::Sender<std::result::Result<(), String>>>,
    result: std::result::Result<(), String>,
) {
    for waiter in waiters.drain(..) {
        let _ = waiter.send(result.clone());
    }
}

/// What the actor does when it wakes.
enum Plan {
    /// Everything: folder list, mail, contacts (calendar has its own task).
    Full,
    /// Only these mail folders (a `Ping` named them).
    Folders(HashSet<String>),
}

/// What ended the wait between cycles.
enum Wake {
    Command(SyncCmd),
    Closed,
    Settings,
    Timer,
    Changed(Vec<String>),
    HierarchyChanged,
}

/// How a `Ping` ended, as far as the wait loop cares.
enum PushStep {
    /// Ping again (or fall back to the timer).
    Again,
    Changed(Vec<String>),
    HierarchyChanged,
}

/// Failures in a row after which push is given up for a while.
const PUSH_FAILURES_BEFORE_POLLING: u32 = 3;
/// How long the actor polls before it tries `Ping` again.
const PUSH_RETRY_AFTER: Duration = Duration::from_secs(30 * 60);
/// The longest the actor waits after failed cycles.
const MAX_FAILURE_WAIT: Duration = Duration::from_secs(30 * 60);
/// A refused password is not retried by itself for this long (a command or a
/// changed setting wakes the actor sooner).
const REAUTH_WAIT: Duration = Duration::from_secs(6 * 3600);

/// How long to wait after `failures` failed cycles in a row: the sync
/// interval at first, then twice as long each time, up to half an hour.
pub(crate) fn failure_wait(failures: u32, interval: Duration) -> Duration {
    let shift = failures.saturating_sub(1).min(6);
    interval
        .saturating_mul(1u32 << shift)
        .clamp(interval, MAX_FAILURE_WAIT.max(interval))
}

/// The push connection of the actor.
struct Push {
    heartbeat: Heartbeat,
    max_folders: usize,
    failures: u32,
    out_of_range: u32,
    /// `Some(false)`: this server cannot ping; `None`: not known yet.
    supported: Option<bool>,
    disabled_until: Option<Instant>,
    session: Option<Session>,
}

impl Push {
    fn new() -> Self {
        Self {
            heartbeat: Heartbeat::default(),
            max_folders: ping::DEFAULT_MAX_FOLDERS,
            failures: 0,
            out_of_range: 0,
            supported: None,
            disabled_until: None,
            session: None,
        }
    }

    /// Whether a ping may run now.
    fn ready(&mut self) -> bool {
        if let Some(until) = self.disabled_until {
            if Instant::now() < until {
                return false;
            }
            self.disabled_until = None;
            self.failures = 0;
            self.supported = None;
        }
        self.supported != Some(false)
    }

    fn give_up_for_a_while(&mut self) {
        self.disabled_until = Some(Instant::now() + PUSH_RETRY_AFTER);
        self.session = None;
    }

    fn forget_connection(&mut self) {
        self.session = None;
    }

    /// One failure: forget the connection, wait a little and, after a few in
    /// a row, fall back to polling.
    async fn failed(&mut self) -> PushStep {
        self.failures += 1;
        self.session = None;
        if self.failures >= PUSH_FAILURES_BEFORE_POLLING {
            self.give_up_for_a_while();
        } else {
            let unit = super::client::backoff_unit_ms();
            tokio::time::sleep(Duration::from_millis(
                unit.saturating_mul(5 << self.failures.min(5)),
            ))
            .await;
        }
        PushStep::Again
    }

    /// Hold one `Ping`. Cancelling this future (the actor was woken) drops
    /// the request; the saved state is untouched.
    async fn ping_once(&mut self, ctx: &SyncCtx, config: &AccountConfig) -> PushStep {
        if self.session.is_none() {
            match open_ping_session(ctx, config).await {
                Ok(Some(session)) => self.session = Some(session),
                Ok(None) => {
                    self.supported = Some(false);
                    return PushStep::Again;
                }
                Err(error) => {
                    tracing::debug!(account_id = config.id, %error, "activesync ping: no session");
                    return self.failed().await;
                }
            }
        }
        let Some(session) = self.session.as_mut() else {
            return PushStep::Again;
        };
        let folders = match session.folders().await {
            Ok(folders) => folders,
            Err(_) => return self.failed().await,
        };
        let watch = ping::watch_list(&folders, self.max_folders);
        if watch.is_empty() {
            // No folders yet: the next full cycle reads the hierarchy.
            self.supported = Some(false);
            return PushStep::Again;
        }
        let started = Instant::now();
        let heartbeat = self.heartbeat.current();
        match ping::ping(session, &watch, heartbeat).await {
            Ok(ping::Outcome::Expired) => {
                self.failures = 0;
                self.out_of_range = 0;
                self.heartbeat.expired();
                PushStep::Again
            }
            Ok(ping::Outcome::Changed(ids)) => {
                self.failures = 0;
                self.out_of_range = 0;
                PushStep::Changed(ids)
            }
            Ok(ping::Outcome::HierarchyChanged) => {
                self.failures = 0;
                PushStep::HierarchyChanged
            }
            Ok(ping::Outcome::OutOfRange(limit)) => {
                self.out_of_range += 1;
                if self.out_of_range > 3 {
                    // The server and we do not agree: poll instead.
                    self.give_up_for_a_while();
                } else {
                    self.heartbeat.limit(limit);
                }
                PushStep::Again
            }
            Ok(ping::Outcome::TooManyFolders(max)) => {
                self.out_of_range += 1;
                if max == 0 || self.out_of_range > 3 {
                    self.give_up_for_a_while();
                } else {
                    self.max_folders = max;
                }
                PushStep::Again
            }
            Ok(ping::Outcome::Refused(status)) => {
                tracing::warn!(
                    account_id = config.id,
                    status,
                    "activesync: the server refused Ping; polling instead"
                );
                self.give_up_for_a_while();
                PushStep::Again
            }
            Err(error) => {
                tracing::debug!(account_id = config.id, %error, "activesync ping failed");
                // A connection that died before its heartbeat was over:
                // something on the way times idle connections out.
                if started.elapsed() < Duration::from_secs(heartbeat / 2) {
                    self.heartbeat.dropped_early();
                }
                self.failed().await
            }
        }
    }
}

/// A connected session for pinging, or `None` when the server does not offer
/// `Ping`.
async fn open_ping_session(ctx: &SyncCtx, config: &AccountConfig) -> Result<Option<Session>> {
    let params = client_params(&ctx.credentials, config).await?;
    let mut session = Session::open(ctx.db.clone(), config.id, params).await?;
    session.connect().await?;
    if !session.server_info().supports("Ping") {
        return Ok(None);
    }
    Ok(Some(session))
}

/// Wait until something wakes the actor: a command, a changed setting, the
/// timer, or (when push works) a change on the server.
async fn wait_for_wake(
    ctx: &SyncCtx,
    config: &AccountConfig,
    rx: &mut mpsc::Receiver<SyncCmd>,
    settings: &mut watch::Receiver<crate::models::AccountSettings>,
    push: &mut Push,
    due_in: Duration,
    use_push: bool,
) -> Wake {
    let timer = tokio::time::sleep(due_in);
    tokio::pin!(timer);
    loop {
        if use_push && push.ready() {
            tokio::select! {
                command = rx.recv() => return command.map_or(Wake::Closed, Wake::Command),
                _ = settings.changed() => return Wake::Settings,
                () = &mut timer => return Wake::Timer,
                step = push.ping_once(ctx, config) => match step {
                    PushStep::Again => {}
                    PushStep::Changed(ids) => return Wake::Changed(ids),
                    PushStep::HierarchyChanged => return Wake::HierarchyChanged,
                },
            }
        } else {
            tokio::select! {
                command = rx.recv() => return command.map_or(Wake::Closed, Wake::Command),
                _ = settings.changed() => return Wake::Settings,
                () = &mut timer => return Wake::Timer,
            }
        }
    }
}

/// Which plan a ping answer calls for: only mail folders can be read on their
/// own; a changed calendar or contacts folder (or an answer that names no
/// folder) means a full cycle.
async fn plan_for(ctx: &SyncCtx, config: &AccountConfig, ids: Vec<String>) -> Plan {
    if ids.is_empty() {
        return Plan::Full;
    }
    let account_id = config.id;
    let known = ctx
        .db
        .read(move |conn| store::folders(conn, account_id))
        .await
        .unwrap_or_default();
    let mut only = HashSet::new();
    for id in ids {
        match known.iter().find(|folder| folder.server_id == id) {
            Some(folder) if super::folders::is_mail_type(folder.folder_type) => {
                only.insert(id);
            }
            _ => return Plan::Full,
        }
    }
    Plan::Folders(only)
}

async fn actor(
    ctx: SyncCtx,
    mut config: AccountConfig,
    mut rx: mpsc::Receiver<SyncCmd>,
    mut settings: watch::Receiver<crate::models::AccountSettings>,
) {
    let mut waiters = Vec::new();
    let mut failures: u32 = 0;
    let mut push = Push::new();
    let mut plan = Plan::Full;
    let mut last_full: Option<Instant> = None;
    loop {
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                SyncCmd::Shutdown => return,
                SyncCmd::SyncNow {
                    complete: Some(done),
                } => {
                    waiters.push(done);
                    plan = Plan::Full;
                }
                _ => plan = Plan::Full,
            }
        }
        // Always the current value: `changed()` in the waits below marks a
        // change as seen.
        config.settings = settings.borrow_and_update().clone();
        let interval = crate::sync::engine::account_sync_interval(&ctx.db, config.id).await;

        if config.settings.connection.activesync.is_work_offline() {
            // Offline on purpose: no request, changes wait in the queue.
            push.forget_connection();
            set_state(&ctx, config.id, "offline").await;
            finish_waiters(&mut waiters, Err("working offline".into()));
            plan = Plan::Full;
            match wait_for_wake(
                &ctx,
                &config,
                &mut rx,
                &mut settings,
                &mut push,
                interval,
                false,
            )
            .await
            {
                Wake::Closed | Wake::Command(SyncCmd::Shutdown) => return,
                Wake::Command(SyncCmd::SyncNow {
                    complete: Some(done),
                }) => waiters.push(done),
                _ => {}
            }
            continue;
        }

        set_state(&ctx, config.id, "syncing").await;
        let ran_full = matches!(plan, Plan::Full);
        let outcome = match std::mem::replace(&mut plan, Plan::Full) {
            Plan::Full => cycle(&ctx, &config).await,
            Plan::Folders(only) => light_cycle(&ctx, &config, &only).await,
        };
        let mut after_error = false;
        let mut wait_for_person = false;
        match outcome {
            Ok(()) => {
                failures = 0;
                if ran_full {
                    last_full = Some(Instant::now());
                }
                set_state(&ctx, config.id, "idle").await;
                finish_waiters(&mut waiters, Ok(()));
            }
            Err(CoreError::Offline) if config.settings.connection.activesync.is_work_offline() => {
                set_state(&ctx, config.id, "offline").await;
                finish_waiters(&mut waiters, Err("working offline".into()));
            }
            Err(error) => {
                after_error = true;
                failures = failures.saturating_add(1);
                let message = error.to_string();
                tracing::warn!(account_id = config.id, %message, "activesync sync failed");
                let state = if matches!(error, CoreError::NeedsReauth | CoreError::Auth(_)) {
                    wait_for_person = true;
                    "needs_reauth"
                } else {
                    "offline"
                };
                set_state_error(&ctx, config.id, state, &message).await;
                let account_id = config.id;
                let saved = message.clone();
                let _ = ctx
                    .db
                    .write(move |conn| store::record_result(conn, account_id, Some(&saved)))
                    .await;
                finish_waiters(&mut waiters, Err(message));
            }
        }
        // A failure that is not about the password waits longer each time; a
        // refused password waits for the person (a new sync command or a
        // changed setting wakes the actor).
        let due_in = if wait_for_person {
            REAUTH_WAIT
        } else if after_error {
            failure_wait(failures, interval)
        } else {
            let since_full = last_full.map_or(interval, |at| at.elapsed());
            interval
                .saturating_sub(since_full)
                .max(Duration::from_secs(1))
        };
        let use_push = !after_error;
        match wait_for_wake(
            &ctx,
            &config,
            &mut rx,
            &mut settings,
            &mut push,
            due_in,
            use_push,
        )
        .await
        {
            Wake::Closed | Wake::Command(SyncCmd::Shutdown) => return,
            Wake::Command(SyncCmd::SyncNow {
                complete: Some(done),
            }) => waiters.push(done),
            Wake::Changed(ids) => plan = plan_for(&ctx, &config, ids).await,
            Wake::HierarchyChanged | Wake::Command(_) | Wake::Settings | Wake::Timer => {}
        }
    }
}

/// One sync cycle.
pub(crate) async fn cycle(ctx: &SyncCtx, config: &AccountConfig) -> Result<()> {
    let params = client_params(&ctx.credentials, config).await?;
    let mut session = Session::open(ctx.db.clone(), config.id, params).await?;
    session.connect().await?;
    session.folder_sync().await?;
    // Mail: queued changes go out, then every folder is read. A failure is
    // reported after the other kinds of data had their turn.
    let mail = super::mail::run_cycle(ctx, config, &mut session).await;
    super::contacts_sync::run(ctx, config, &mut session).await?;
    mail?;
    let account_id = config.id;
    ctx.db
        .write(move |conn| store::record_result(conn, account_id, None))
        .await?;
    Ok(())
}

/// A short cycle after a `Ping` named some mail folders: queued changes go
/// out, then only those folders are read. Contacts and the folder list wait
/// for the next full cycle.
async fn light_cycle(ctx: &SyncCtx, config: &AccountConfig, only: &HashSet<String>) -> Result<()> {
    let params = client_params(&ctx.credentials, config).await?;
    let mut session = Session::open(ctx.db.clone(), config.id, params).await?;
    session.connect().await?;
    super::mail::run_cycle_for(ctx, config, &mut session, Some(only)).await?;
    let account_id = config.id;
    ctx.db
        .write(move |conn| store::record_result(conn, account_id, None))
        .await?;
    Ok(())
}
