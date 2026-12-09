//! Sending local calendar changes, and answering meeting requests.
//!
//! A change is a `Sync` command in the folder: `Add` with a `ClientId` that
//! stays the same for the event (so a retry after a lost answer names the
//! same item), `Change` and `Delete` with the server's id. The server answers
//! an `Add` with its id and a failed command with a status; a command that
//! worked has no answer of its own.
//!
//! * Status 7 (changed on the server meanwhile): the server's version stays
//!   and arrives with the next read; the local edit is saved as a second
//!   event "(your edit)", so neither is lost.
//! * Status 8 on a change: the item is gone from the server; the event is
//!   sent again as a new one. On a deletion: it is gone, which was the wish.

use super::map::{self, Unsendable};
use super::proto::Commands;
use super::{Cycle, KIND};
use crate::accounts::secrets::CredentialStoreHandle;
use crate::db::Db;
use crate::db::repo;
use crate::db::repo::calendar::SyncRow;
use crate::error::{CoreError, Result};
use crate::events::CoreEvent;
use crate::models::{Calendar, EventAttendee, MailProtocol, now_ms};
use std::collections::BTreeMap;

/// Most changes sent in one request.
const PUSH_BATCH: usize = 50;

/// The answer to a meeting request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeetingAnswer {
    Accept,
    Tentative,
    Decline,
}

/// What a command in the request was for.
enum Op<'a> {
    Add(String, &'a SyncRow),
    Change(&'a SyncRow, String),
    Delete(&'a SyncRow, String),
}

/// The `ClientId` of a new event: its UID cleaned up, so it is the same on
/// every try.
fn client_id(row: &SyncRow) -> String {
    let id: String = row
        .ical_uid
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@'))
        .take(64)
        .collect();
    if id.is_empty() {
        format!("rm{}", row.event.id)
    } else {
        id
    }
}

fn title(row: &SyncRow) -> String {
    row.event.summary.clone().unwrap_or_default()
}

impl Cycle<'_> {
    /// Send every local change. Returns whether anything was sent.
    pub(super) async fn push_dirty(&mut self, calendars: &[Calendar]) -> Result<bool> {
        let account_id = self.account_id;
        let rows = self
            .db
            .read(move |conn| repo::calendar::dirty_rows(conn, account_id))
            .await?;
        if rows.is_empty() {
            return Ok(false);
        }
        let writable = |calendar: &&Calendar| calendar.enabled && !calendar.read_only;
        let default = calendars
            .iter()
            .filter(writable)
            .find(|c| c.is_default)
            .or_else(|| calendars.iter().find(writable));
        let mut groups: BTreeMap<i64, Vec<SyncRow>> = BTreeMap::new();
        let mut any = false;
        for row in rows {
            if row.deleted && row.caldav_href.is_none() {
                // Never sent: nothing to delete on the server.
                let event_id = row.event.id;
                self.db
                    .write(move |conn| repo::calendar::hard_delete(conn, event_id))
                    .await?;
                any = true;
                continue;
            }
            let own_calendar = row
                .event
                .calendar_id
                .and_then(|id| calendars.iter().find(|c| c.id == id));
            let target = match own_calendar {
                Some(calendar) if writable(&calendar) => Some(calendar.id),
                Some(_) => None, // a read-only or hidden calendar: stays as it is
                None if row.caldav_href.is_none() => default.map(|c| c.id),
                None => None,
            };
            if let Some(id) = target {
                groups.entry(id).or_default().push(row);
            }
        }
        for (calendar_id, rows) in groups {
            let Some(calendar) = calendars.iter().find(|c| c.id == calendar_id) else {
                continue;
            };
            match self.push_calendar(calendar, &rows).await {
                Ok(sent) => any |= sent,
                Err(error @ (CoreError::NeedsReauth | CoreError::Auth(_) | CoreError::Offline)) => {
                    return Err(error);
                }
                Err(error) => {
                    tracing::warn!("activesync push to calendar {calendar_id} failed: {error}");
                    self.failure.get_or_insert_with(|| {
                        format!("sending changes to \"{}\": {error}", name_of(calendar))
                    });
                }
            }
        }
        Ok(any)
    }

    async fn push_calendar(&mut self, calendar: &Calendar, rows: &[SyncRow]) -> Result<bool> {
        let mut key = self.stored_key(calendar.id).await?;
        if key == "0" {
            // The folder has not been read yet: get a key first.
            let reply = self.call(&calendar.url, "0", false, None).await?;
            if reply.status != "1" {
                return Err(CoreError::Network(super::proto::status_text(&reply.status)));
            }
            let Some(first) = reply.key else {
                return Err(CoreError::Network(
                    "The server sent no synchronization key.".into(),
                ));
            };
            self.save_key(calendar.id, &first).await?;
            key = first;
        }
        let mut sent_any = false;
        for chunk in rows.chunks(PUSH_BATCH) {
            let now = now_ms();
            let mut commands = Commands::new();
            let mut ops: Vec<Op> = Vec::new();
            for row in chunk {
                if row.deleted {
                    if let Some(href) = &row.caldav_href {
                        commands.delete(href);
                        ops.push(Op::Delete(row, href.clone()));
                    }
                    continue;
                }
                match map::to_application_data(row, &self.own, now) {
                    Ok(data) => match &row.caldav_href {
                        Some(href) => {
                            commands.change(href, data);
                            ops.push(Op::Change(row, href.clone()));
                        }
                        None => {
                            let id = client_id(row);
                            commands.add(&id, data);
                            ops.push(Op::Add(id, row));
                        }
                    },
                    Err(Unsendable::Series) => {
                        // The pattern cannot be edited here: the server's copy
                        // stays as it is and the edit is dropped.
                        self.settle(row, calendar, None).await?;
                        self.failure.get_or_insert_with(|| {
                            format!(
                                "\"{}\" repeats in a way that can only be changed on the server; your edit was not sent",
                                title(row)
                            )
                        });
                    }
                    Err(Unsendable::Rule) => {
                        self.failure.get_or_insert_with(|| {
                            format!(
                                "\"{}\" repeats in a way the server cannot take; it stays here",
                                title(row)
                            )
                        });
                    }
                }
            }
            if commands.count == 0 {
                continue;
            }
            let reply = self
                .call(&calendar.url, &key, false, Some(commands))
                .await?;
            match reply.status.as_str() {
                "1" => {}
                "3" => {
                    // The key is gone: read the folder again before sending.
                    self.save_key(calendar.id, "0").await?;
                    return Err(CoreError::Network(super::proto::status_text("3")));
                }
                other => return Err(CoreError::Network(super::proto::status_text(other))),
            }
            if let Some(next) = &reply.key {
                self.save_key(calendar.id, next).await?;
                key.clone_from(next);
            }
            for op in ops {
                match op {
                    Op::Add(client, row) => {
                        let result = reply.add_results.iter().find(|r| r.client_id == client);
                        match result {
                            Some(r) if r.status == "1" && !r.server_id.is_empty() => {
                                self.settle(row, calendar, Some(&r.server_id)).await?;
                                sent_any = true;
                            }
                            Some(r) => self.refused(row, &r.status),
                            None => self.refused(row, "?"),
                        }
                    }
                    Op::Change(row, href) => {
                        let status = reply
                            .change_results
                            .iter()
                            .find(|(id, _)| *id == href)
                            .map_or("1", |(_, status)| status.as_str());
                        match status {
                            "1" => {
                                self.settle(row, calendar, Some(&href)).await?;
                                sent_any = true;
                            }
                            "7" => {
                                self.keep_both(row, calendar).await?;
                                sent_any = true;
                            }
                            "8" => {
                                // Gone from the server: send it again as new.
                                let event_id = row.event.id;
                                self.db
                                    .write(move |conn| {
                                        conn.execute(
                                            "UPDATE calendar_events SET caldav_href = NULL, etag = NULL
                                             WHERE id = ?1",
                                            rusqlite::params![event_id],
                                        )?;
                                        Ok(())
                                    })
                                    .await?;
                            }
                            other => self.refused(row, other),
                        }
                    }
                    Op::Delete(row, href) => {
                        let status = reply
                            .delete_results
                            .iter()
                            .find(|(id, _)| *id == href)
                            .map_or("1", |(_, status)| status.as_str());
                        if matches!(status, "1" | "8") {
                            let event_id = row.event.id;
                            self.db
                                .write(move |conn| repo::calendar::hard_delete(conn, event_id))
                                .await?;
                            sent_any = true;
                        } else {
                            self.refused(row, status);
                        }
                    }
                }
            }
        }
        Ok(sent_any)
    }

    /// The change is on the server (or was dropped): the row is clean, and
    /// remembers its server id. A row edited meanwhile stays dirty.
    async fn settle(
        &self,
        row: &SyncRow,
        calendar: &Calendar,
        server_id: Option<&str>,
    ) -> Result<()> {
        let event_id = row.event.id;
        let calendar_id = calendar.id;
        let revision = row.revision;
        let href = server_id
            .map(str::to_owned)
            .or_else(|| row.caldav_href.clone())
            .unwrap_or_default();
        let raw = row.ical_raw.clone().unwrap_or_default();
        self.db
            .write(move |conn| {
                if href.is_empty() {
                    conn.execute(
                        "UPDATE calendar_events SET dirty = 0 WHERE id = ?1 AND revision = ?2",
                        rusqlite::params![event_id, revision],
                    )?;
                    Ok(())
                } else {
                    repo::calendar::clear_dirty_set_etag(
                        conn,
                        event_id,
                        calendar_id,
                        &href,
                        None,
                        &raw,
                        revision,
                    )
                }
            })
            .await
    }

    fn refused(&mut self, row: &SyncRow, status: &str) {
        let text = super::proto::status_text(status);
        self.failure.get_or_insert_with(|| {
            format!(
                "\"{}\" could not be sent to the server ({text}); it stays here and is tried again",
                title(row)
            )
        });
    }

    /// The event was changed on the server as well: the server's version stays
    /// (it arrives with the next read) and the edit is kept as a second event.
    async fn keep_both(&mut self, row: &SyncRow, calendar: &Calendar) -> Result<()> {
        let account_id = self.account_id;
        let calendar_id = calendar.id;
        let event = row.event.clone();
        let event_id = event.id;
        let revision = row.revision;
        let uid = format!("{}-edit-{}", row.ical_uid, row.revision);
        let summary = format!("{} (your edit)", title(row));
        let organizer = event
            .organizer
            .clone()
            .filter(|o| !o.is_empty())
            .unwrap_or_else(|| self.own.email.clone());
        let attendees: Vec<EventAttendee> = event.attendees.clone();
        self.db
            .write(move |conn| {
                let tx = conn.transaction()?;
                let copy = repo::calendar::insert_local(
                    &tx,
                    account_id,
                    Some(calendar_id),
                    &uid,
                    &summary,
                    event.location.as_deref(),
                    event.description.as_deref(),
                    event.join_url.as_deref(),
                    &organizer,
                    &attendees,
                    event.starts_at,
                    event.ends_at.unwrap_or(event.starts_at),
                    event.all_day,
                )?;
                repo::calendar::mark_dirty(&tx, copy)?;
                tx.execute(
                    "UPDATE calendar_events SET dirty = 0 WHERE id = ?1 AND revision = ?2",
                    rusqlite::params![event_id, revision],
                )?;
                tx.commit()?;
                Ok(())
            })
            .await?;
        let name = title(row);
        self.bus.emit(CoreEvent::Notice {
            account_id,
            message: format!(
                "\"{name}\" was changed here and on the server. The server's version was kept and your edit was saved as \"{name} (your edit)\"."
            ),
        });
        Ok(())
    }
}

fn name_of(calendar: &Calendar) -> &str {
    calendar.display_name.as_deref().unwrap_or("Calendar")
}

/// Answer a meeting request of an event on the server (the organizer is told
/// by the server) and remember the answer.
pub(crate) async fn respond(
    db: &Db,
    mail_db: &Db,
    credentials: CredentialStoreHandle,
    event_id: i64,
    answer: MeetingAnswer,
) -> Result<()> {
    let row = db
        .read(move |conn| repo::calendar::sync_row_for(conn, event_id))
        .await?
        .ok_or_else(|| CoreError::NotFound("event".into()))?;
    let (Some(href), Some(calendar_id)) = (row.caldav_href.clone(), row.event.calendar_id) else {
        return Err(CoreError::CalDav(
            "this event is not on the ActiveSync server".into(),
        ));
    };
    let calendar = db
        .read(move |conn| repo::caldav::get_calendar(conn, calendar_id))
        .await?
        .ok_or_else(|| CoreError::NotFound("calendar".into()))?;
    let account_id = row.event.account_id;
    let kind = db
        .read(move |conn| Ok(repo::caldav::get_config(conn, account_id)?.map(|c| c.kind)))
        .await?;
    if kind.as_deref() != Some(KIND) {
        return Err(CoreError::CalDav(
            "this event is not on an ActiveSync account".into(),
        ));
    }
    let config = mail_db
        .read(move |conn| repo::accounts::get_config(conn, account_id))
        .await?
        .ok_or_else(|| CoreError::NotFound("account".into()))?;
    if config.mail_protocol != MailProtocol::ActiveSync {
        return Err(CoreError::CalDav(
            "this event is not on an ActiveSync account".into(),
        ));
    }
    let params = super::super::sync::client_params(&credentials, &config).await?;
    let mut session =
        super::super::session::Session::open(mail_db.clone(), account_id, params).await?;
    session.connect().await?;
    let (code, partstat) = match answer {
        MeetingAnswer::Accept => ("1", "ACCEPTED"),
        MeetingAnswer::Tentative => ("2", "TENTATIVE"),
        MeetingAnswer::Decline => ("3", "DECLINED"),
    };
    use super::super::wbxml::Node;
    let request = Node::el("MeetingResponse", "MeetingResponse").with(
        Node::el("MeetingResponse", "Request")
            .with(Node::text("MeetingResponse", "UserResponse", code))
            .with(Node::text("MeetingResponse", "CollectionId", calendar.url))
            .with(Node::text("MeetingResponse", "RequestId", href)),
    );
    let reply = session.run("MeetingResponse", Some(&request)).await?;
    let result = reply
        .as_ref()
        .and_then(|root| root.child("MeetingResponse", "Result"));
    let status = result
        .and_then(|result| result.child_text("MeetingResponse", "Status"))
        .or_else(|| {
            reply
                .as_ref()
                .and_then(|root| root.child_text("MeetingResponse", "Status"))
        })
        .map(str::trim);
    match status {
        Some("1") => {}
        Some(other) => {
            return Err(CoreError::CalDav(format!(
                "the server did not take the answer (meeting response status {other})"
            )));
        }
        None => {
            return Err(CoreError::CalDav(
                "the server sent no answer to the meeting response".into(),
            ));
        }
    }
    db.write(move |conn| repo::calendar::set_rsvp(conn, event_id, partstat))
        .await
}
