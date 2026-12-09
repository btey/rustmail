//! Reading a calendar folder: `Sync` with the stored key, page by page.
//!
//! A folder starts with key `"0"`; the answer hands out a key and the next
//! request gets the items, `WindowSize` at a time while `MoreAvailable`. A key
//! the server no longer knows (status 3) starts the folder over; everything
//! arrives again and what the server no longer lists is removed (a row with a
//! local change is never removed by a read).

use super::Cycle;
use super::map::{self, Pulled};
use super::proto::{self, Commands, Reply};
use crate::db::repo;
use crate::error::{CoreError, Result};
use crate::events::NewEventInfo;
use crate::graphcal::{MAX_GRAPH_DELTA_PAGES, MAX_NEW_EVENT_NOTIFICATIONS};
use crate::models::{Calendar, now_ms};
use std::collections::HashSet;

impl Cycle<'_> {
    /// One `Sync` call on a folder.
    pub(super) async fn call(
        &mut self,
        folder: &str,
        key: &str,
        get_changes: bool,
        commands: Option<Commands>,
    ) -> Result<Reply> {
        let request = proto::request(folder, key, get_changes, self.filter, commands);
        let answer = self.session.run("Sync", Some(&request)).await?;
        proto::parse_reply(answer.as_ref())
    }

    /// The folder's synchronization key (`"0"` before the first `Sync`).
    pub(super) async fn stored_key(&self, calendar_id: i64) -> Result<String> {
        let (_, token) = self
            .db
            .read(move |conn| repo::caldav::sync_state(conn, calendar_id))
            .await?;
        Ok(token
            .filter(|key| !key.is_empty())
            .unwrap_or_else(|| "0".into()))
    }

    pub(super) async fn save_key(&self, calendar_id: i64, key: &str) -> Result<()> {
        let key = key.to_owned();
        self.db
            .write(move |conn| {
                repo::caldav::set_sync_state(conn, calendar_id, None, Some(&key), now_ms())
            })
            .await
    }

    /// Read what changed in one calendar. Returns whether anything did.
    pub(super) async fn pull(&mut self, calendar: &Calendar) -> Result<bool> {
        let calendar_id = calendar.id;
        let mut key = self.stored_key(calendar_id).await?;
        let mut incremental = key != "0";
        let mut full = key == "0";
        let mut restarted = false;
        let mut seen: HashSet<String> = HashSet::new();
        let mut changed = false;
        let mut pages = 0usize;
        loop {
            pages += 1;
            if pages > MAX_GRAPH_DELTA_PAGES {
                return Err(CoreError::Network(
                    "The calendar kept sending changes; it was cut off.".into(),
                ));
            }
            let reply = self.call(&calendar.url, &key, true, None).await?;
            match reply.status.as_str() {
                "1" => {}
                "3" if !restarted => {
                    // The server forgot the key: read the folder from the start.
                    restarted = true;
                    incremental = false;
                    full = true;
                    seen.clear();
                    key = "0".into();
                    self.save_key(calendar_id, "0").await?;
                    continue;
                }
                "12" => {
                    // The folder list changed: read it and try again next time.
                    self.session.folder_sync().await?;
                    return Ok(changed);
                }
                other => return Err(CoreError::Network(proto::status_text(other))),
            }
            let Some(new_key) = reply.key.clone() else {
                break; // an empty answer: nothing changed
            };
            let was_initial = key == "0";
            changed |= self
                .apply(calendar_id, &reply, &new_key, incremental, full, &mut seen)
                .await?;
            key = new_key;
            if !was_initial && !reply.more {
                break;
            }
        }
        if full {
            changed |= self.forget_unlisted(calendar_id, &seen).await?;
        }
        Ok(changed)
    }

    /// Store one page and its key together.
    async fn apply(
        &mut self,
        calendar_id: i64,
        reply: &Reply,
        new_key: &str,
        incremental: bool,
        full: bool,
        seen: &mut HashSet<String>,
    ) -> Result<bool> {
        let now = now_ms();
        let (past, future) = self.window;
        let account_id = self.account_id;
        let items: Vec<(String, Option<Pulled>)> = reply
            .adds
            .iter()
            .chain(reply.changes.iter())
            .map(|(id, data)| (id.clone(), map::from_application_data(id, data)))
            .collect();
        if full {
            seen.extend(items.iter().map(|(id, _)| id.clone()));
        }
        let deletes = reply.deletes.clone();
        let touched = !items.is_empty() || !deletes.is_empty();
        let key = new_key.to_owned();
        let room = MAX_NEW_EVENT_NOTIFICATIONS.saturating_sub(self.fresh.len());
        let fresh: Vec<NewEventInfo> = self
            .db
            .write(move |conn| {
                let tx = conn.transaction()?;
                let mut fresh = Vec::new();
                for (server_id, pulled) in &items {
                    let Some(pulled) = pulled else { continue };
                    let ics = &pulled.ics;
                    let end = ics.ends_at_ms.unwrap_or(ics.starts_at_ms);
                    // A single event outside the window is not kept.
                    if ics.rrule.is_none() && (end < now - past || ics.starts_at_ms > now + future)
                    {
                        repo::calendar::delete_by_href(&tx, calendar_id, server_id)?;
                        continue;
                    }
                    let inserted = repo::calendar::upsert_remote(
                        &tx,
                        account_id,
                        calendar_id,
                        server_id,
                        "",
                        &pulled.raw,
                        ics,
                    )?;
                    if let Some(answer) = pulled.rsvp {
                        tx.execute(
                            "UPDATE calendar_events SET rsvp_status = ?3
                             WHERE calendar_id = ?1 AND caldav_href = ?2 AND dirty = 0",
                            rusqlite::params![calendar_id, server_id, answer],
                        )?;
                    }
                    if inserted && incremental && fresh.len() < room {
                        fresh.push(NewEventInfo {
                            summary: ics.summary.clone(),
                            starts_at: ics.starts_at_ms,
                            all_day: ics.all_day,
                        });
                    }
                }
                for server_id in &deletes {
                    repo::calendar::delete_by_href(&tx, calendar_id, server_id)?;
                }
                repo::caldav::set_sync_state(&tx, calendar_id, None, Some(&key), now)?;
                tx.commit()?;
                Ok(fresh)
            })
            .await?;
        self.fresh.extend(fresh);
        Ok(touched)
    }

    /// After a full read: drop what the server no longer lists.
    async fn forget_unlisted(&self, calendar_id: i64, seen: &HashSet<String>) -> Result<bool> {
        let seen = seen.clone();
        self.db
            .write(move |conn| {
                let tx = conn.transaction()?;
                let mut any = false;
                for (_, href, _) in repo::calendar::hrefs_for_calendar(&tx, calendar_id)? {
                    if !seen.contains(&href) {
                        repo::calendar::delete_by_href(&tx, calendar_id, &href)?;
                        any = true;
                    }
                }
                tx.commit()?;
                Ok(any)
            })
            .await
    }
}
