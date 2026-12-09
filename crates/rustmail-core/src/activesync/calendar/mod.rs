//! Calendars of an Exchange ActiveSync account (Phase 13, round 7).
//!
//! The calendar folders of the server's hierarchy (`FolderHierarchy` types 8
//! and 13) become calendars of the account in the calendar database (kind
//! `activesync`), sharing the `calendars` / `calendar_events` tables, the
//! action queue and the event bus with the other providers. A cycle of the
//! shared calendar task (`caldav::task`) does, for the account:
//!
//! 1. connect (negotiate, provision) and make sure the folder list is known;
//! 2. register the calendar folders;
//! 3. push the local changes of every calendar (`Sync` commands: `Add` with a
//!    stable `ClientId`, `Change`, `Delete`);
//! 4. pull each enabled calendar (`Sync` with the stored key, in pages).
//!
//! The folder's synchronization key is kept in the calendar's `sync_token`.
//! Meeting answers go through `MeetingResponse` ([`respond`]).
//!
//! * `proto`: the `Sync` request and answer.
//! * `map`: an item and the stored event, in both directions.
//! * `recur`: recurrence patterns and RRULE.
//! * `tz`: the `Timezone` structure.
//! * `pull`, `push`: the two halves of a cycle.

mod map;
mod proto;
mod pull;
mod push;
mod recur;
mod tz;

use super::session::Session;
use super::store::FolderRow;
use crate::accounts::secrets::CredentialStoreHandle;
use crate::db::Db;
use crate::db::repo;
use crate::error::{CoreError, Result};
use crate::events::{CoreEvent, EventBus, NewEventInfo};
use crate::models::{Calendar, MailProtocol};
use map::Own;

pub use push::MeetingAnswer;
pub(crate) use push::respond;

/// The `caldav_config` kind of an ActiveSync account's calendars.
pub const KIND: &str = "activesync";

/// Folder types of a calendar: the default one and a user-made one.
const CALENDAR_TYPES: [i64; 2] = [8, 13];

/// Give the account its calendar link (kind `activesync`) when it has none.
/// Returns whether it was created. A link the person switched off, or removed
/// and `existing` found, is left as it is.
pub(crate) async fn enable(db: &Db, account_id: i64, endpoint: &str) -> Result<bool> {
    let endpoint = endpoint.to_owned();
    db.write(move |conn| {
        if repo::caldav::get_config(conn, account_id)?.is_some() {
            return Ok(false);
        }
        repo::caldav::upsert_config(
            conn,
            &repo::caldav::CaldavConfig {
                account_id,
                kind: KIND.to_owned(),
                base_url: endpoint,
                username: None,
                principal_url: None,
                home_set_url: None,
                enabled: true,
                last_error: None,
            },
        )?;
        Ok(true)
    })
    .await
}

/// Everything one cycle works with.
pub(crate) struct Cycle<'a> {
    pub db: &'a Db,
    pub bus: &'a EventBus,
    pub account_id: i64,
    pub own: Own,
    /// How far back and ahead events are kept, in milliseconds.
    pub window: (i64, i64),
    pub session: Session,
    pub filter: &'static str,
    pub fresh: Vec<NewEventInfo>,
    /// The first thing that went wrong without stopping the cycle.
    pub failure: Option<String>,
}

/// One calendar cycle for the account. Returns whether anything changed.
pub(crate) async fn sync_account(
    db: &Db,
    mail_db: &Db,
    bus: &EventBus,
    credentials: CredentialStoreHandle,
    account_id: i64,
) -> Result<bool> {
    let config = mail_db
        .read(move |conn| repo::accounts::get_config(conn, account_id))
        .await?
        .ok_or_else(|| CoreError::NotFound("account".into()))?;
    if config.mail_protocol != MailProtocol::ActiveSync {
        return Ok(false);
    }
    let params = super::sync::client_params(&credentials, &config).await?;
    let mut session = Session::open(mail_db.clone(), account_id, params).await?;
    session.connect().await?;
    if session.state.folder_sync_key == "0" {
        session.folder_sync().await?;
    }
    let folders = session.folders().await?;
    let calendars = register(db, account_id, &folders).await?;

    let window = config.settings.connection.activesync.calendar_window_ms();
    let name = config
        .display_name
        .clone()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| config.email.clone());
    let mut cycle = Cycle {
        db,
        bus,
        account_id,
        own: Own {
            email: config.email.clone(),
            name,
        },
        window,
        session,
        filter: proto::filter_type(window.0),
        fresh: Vec::new(),
        failure: None,
    };
    let mut changed = cycle.push_dirty(&calendars).await?;
    for calendar in calendars.iter().filter(|c| c.enabled) {
        match cycle.pull(calendar).await {
            Ok(did) => changed |= did,
            Err(error @ (CoreError::NeedsReauth | CoreError::Auth(_) | CoreError::Offline)) => {
                return Err(error);
            }
            Err(error) => {
                tracing::warn!("activesync calendar {} sync failed: {error}", calendar.id);
                cycle.failure.get_or_insert_with(|| {
                    format!(
                        "reading calendar \"{}\": {error}",
                        calendar.display_name.as_deref().unwrap_or("Calendar")
                    )
                });
            }
        }
    }
    let failure = cycle.failure.take();
    let fresh = std::mem::take(&mut cycle.fresh);
    record_outcome(db, bus, account_id, failure).await;
    if changed {
        bus.emit(CoreEvent::CalendarUpdated { account_id });
    }
    if !fresh.is_empty() {
        bus.emit(CoreEvent::CalendarEventsAdded {
            account_id,
            events: fresh,
        });
    }
    Ok(changed)
}

/// Register the calendar folders as the account's calendars and return them.
/// A choice the person made (enabled, default, colour) is kept; a calendar
/// whose folder is gone is dropped (its events stay as local events).
async fn register(db: &Db, account_id: i64, folders: &[FolderRow]) -> Result<Vec<Calendar>> {
    let found: Vec<FolderRow> = folders
        .iter()
        .filter(|folder| CALENDAR_TYPES.contains(&folder.folder_type))
        .cloned()
        .collect();
    db.write(move |conn| {
        let tx = conn.transaction()?;
        let mut default_id = None;
        let mut first_id = None;
        let mut urls = std::collections::HashSet::new();
        for folder in &found {
            let name = if folder.display_name.trim().is_empty() {
                "Calendar"
            } else {
                folder.display_name.as_str()
            };
            let id = repo::caldav::upsert_calendar(
                &tx,
                account_id,
                &folder.server_id,
                Some(name),
                None,
                false,
            )?;
            urls.insert(folder.server_id.clone());
            first_id.get_or_insert(id);
            if folder.folder_type == 8 {
                default_id.get_or_insert(id);
            }
        }
        if !found.is_empty() {
            repo::caldav::retain_calendars(&tx, account_id, &urls)?;
            let has_default: i64 = tx.query_row(
                "SELECT COUNT(*) FROM calendars WHERE account_id = ?1 AND is_default = 1",
                rusqlite::params![account_id],
                |row| row.get(0),
            )?;
            if has_default == 0
                && let Some(id) = default_id.or(first_id)
            {
                repo::caldav::set_default_calendar(&tx, account_id, id)?;
            }
        }
        let calendars = repo::caldav::list_calendars(&tx, Some(account_id))?;
        tx.commit()?;
        Ok(calendars)
    })
    .await
}

/// Keeps what the last cycle found where the account list shows it, and tells
/// the person once when a new problem appears.
async fn record_outcome(db: &Db, bus: &EventBus, account_id: i64, failure: Option<String>) {
    let shown = failure.clone();
    let previous = db
        .write(move |conn| {
            let previous = repo::caldav::get_config(conn, account_id)?.and_then(|c| c.last_error);
            if previous != shown {
                repo::caldav::set_config_error(conn, account_id, shown.as_deref())?;
            }
            Ok(previous)
        })
        .await
        .unwrap_or(None);
    if let Some(message) = failure
        && previous.as_deref() != Some(message.as_str())
    {
        bus.emit(CoreEvent::Notice {
            account_id,
            message,
        });
    }
}
