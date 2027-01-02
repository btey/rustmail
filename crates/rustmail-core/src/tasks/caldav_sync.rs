//! Optional CalDAV task sync (Phase 11): the task collections (VTODO) of a
//! CalDAV account are each mirrored into one task project.
//!
//! # Shape
//! - `task_caldav_sync` (mail database, migration 027) holds one row per synced
//!   collection (migration 029: several per mail account): the collection, the project it fills, and the pull state
//!   (ctag, sync token). The CalDAV connection itself (URL, user, password)
//!   stays in the calendar database and is reached through the same transport
//!   as the calendar sync, so the proxy, certificate and login rules are the
//!   calendar's.
//! - `tasks.sync_state = 'dirty'` is the push queue (every task mutation sets
//!   it, see `store.rs::stamp`), `tasks.remote_id` holds the resource path and
//!   `tasks.etag` the server's etag.
//! - A cycle is: push dirty tasks, pull what changed on the server, push again
//!   if a conflict kept a local copy (its etag changed).
//!
//! # Rules
//! - The collection becomes a new project, named after it, with the columns the
//!   Tasks settings choose. `STATUS` picks the column by kind: NEEDS-ACTION is
//!   Inbox, IN-PROCESS is Next actions, COMPLETED and CANCELLED are Done;
//!   `X-RUSTMAIL-COLUMN` (written by this app) wins when it is there; a project
//!   without a column of that kind uses its Inbox.
//! - Conflicts follow [`vtodo::resolve`]: the copy changed last wins, a tie goes
//!   to the local copy, an edit made after the server deleted the task keeps it.
//!   A server delete carries no time, so "after" means after the last sync.
//! - Labels follow `CATEGORIES`. The checklist and mail links ride in
//!   `X-RUSTMAIL-*` lines; a server copy without any of them (another program
//!   wrote it, or the server drops unknown properties) never empties the local
//!   checklist, and links are only ever added by a pull.
//! - Nothing here talks to the network except through the [`Transport`] given.

use super::vtodo::{self, VTodo, Winner};
use super::{ColumnKind, ColumnSet, TaskStore, position};
use crate::caldav::sync::href_path;
use crate::caldav::{Transport, discovery, err, push::sanitize_uid, xml};
use crate::db::Db;
use crate::error::{CoreError, Result};
use crate::events::{CoreEvent, EventBus};
use crate::models::now_ms;
use rusqlite::{Connection, OptionalExtension, params};

const PRODID: &str = "-//Rustmail//Tasks//EN";
/// Dirty tasks sent per cycle; the rest wait for the next one.
const MAX_PUSH_PER_CYCLE: i64 = 200;
const MULTIGET_BATCH: usize = 50;
const MAX_TITLE_CHARS: usize = 500;

/// The task side of one CalDAV account.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TaskSyncState {
    /// Row id; 0 for an account that syncs no list yet.
    pub id: i64,
    pub account_id: i64,
    pub enabled: bool,
    pub collection_url: String,
    pub collection_name: String,
    pub project_id: Option<i64>,
    pub ctag: Option<String>,
    pub sync_token: Option<String>,
    pub last_synced_at: Option<i64>,
    pub last_error: Option<String>,
}

fn state_from_row(row: &rusqlite::Row) -> rusqlite::Result<TaskSyncState> {
    Ok(TaskSyncState {
        id: row.get(0)?,
        account_id: row.get(1)?,
        enabled: row.get::<_, i64>(2)? != 0,
        collection_url: row.get(3)?,
        collection_name: row.get(4)?,
        project_id: row.get(5)?,
        ctag: row.get(6)?,
        sync_token: row.get(7)?,
        last_synced_at: row.get(8)?,
        last_error: row.get(9)?,
    })
}

const STATE_SELECT: &str = "SELECT id, account_id, enabled, collection_url, collection_name, \
     project_id, ctag, sync_token, last_synced_at, last_error FROM task_caldav_sync";

/// The account's first list, an enabled one before a switched-off one.
pub fn get_state(conn: &Connection, account_id: i64) -> Result<Option<TaskSyncState>> {
    Ok(conn
        .query_row(
            &format!("{STATE_SELECT} WHERE account_id = ?1 ORDER BY enabled DESC, id LIMIT 1"),
            [account_id],
            state_from_row,
        )
        .optional()?)
}

/// Every list the account has (enabled or switched off), oldest first.
pub fn get_states(conn: &Connection, account_id: i64) -> Result<Vec<TaskSyncState>> {
    let mut stmt = conn.prepare(&format!("{STATE_SELECT} WHERE account_id = ?1 ORDER BY id"))?;
    let rows = stmt
        .query_map([account_id], state_from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn get_state_by_id(conn: &Connection, id: i64) -> Result<Option<TaskSyncState>> {
    Ok(conn
        .query_row(
            &format!("{STATE_SELECT} WHERE id = ?1"),
            [id],
            state_from_row,
        )
        .optional()?)
}

pub fn list_states(conn: &Connection) -> Result<Vec<TaskSyncState>> {
    let mut stmt = conn.prepare(&format!("{STATE_SELECT} ORDER BY account_id, id"))?;
    let rows = stmt
        .query_map([], state_from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn project_alive(conn: &Connection, project_id: i64) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM task_projects WHERE id = ?1 AND deleted_at IS NULL",
            [project_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Replace the account's lists with `list` (collection URL and name), or turn
/// all of them off with `None`: the single-list behaviour. Any other list of
/// the account is dropped (its project's tasks stay as local tasks); use
/// [`add_list`] and [`remove_list`] to keep several. See [`add_list`] for how
/// the chosen list is mapped.
pub fn configure(
    conn: &mut Connection,
    account_id: i64,
    list: Option<(&str, &str)>,
    into_project: Option<i64>,
    columns: ColumnSet,
) -> Result<TaskSyncState> {
    let Some((url, name)) = list else {
        conn.execute(
            "UPDATE task_caldav_sync SET enabled = 0 WHERE account_id = ?1",
            [account_id],
        )?;
        return Ok(get_state(conn, account_id)?.unwrap_or(TaskSyncState {
            account_id,
            ..TaskSyncState::default()
        }));
    };
    let url = url.trim();
    for other in get_states(conn, account_id)? {
        if other.collection_url != url {
            detach_project(conn, other.project_id)?;
            conn.execute("DELETE FROM task_caldav_sync WHERE id = ?1", [other.id])?;
        }
    }
    add_list(conn, account_id, url, name, into_project, columns)
}

/// Forget the server's copies of a project's tasks: they stay as local tasks.
fn detach_project(conn: &Connection, project_id: Option<i64>) -> Result<()> {
    if let Some(old) = project_id {
        conn.execute(
            "UPDATE tasks SET remote_id = NULL, etag = NULL, remote_ical = NULL
             WHERE project_id = ?1",
            [old],
        )?;
    }
    Ok(())
}

/// Turn the sync on for one more list of the account (other lists keep
/// syncing). Choosing a collection for the first time, or into another
/// project, makes a new project for it unless `into_project` names an existing
/// one: its live tasks that are not on the server yet are marked for sending
/// and the server's tasks arrive in it. Choosing the same list again just turns
/// it back on. A project serves one list only. The tasks of a list that is no
/// longer synced stay as local tasks.
pub fn add_list(
    conn: &mut Connection,
    account_id: i64,
    url: &str,
    name: &str,
    into_project: Option<i64>,
    columns: ColumnSet,
) -> Result<TaskSyncState> {
    let url = url.trim();
    if url.is_empty() {
        return Err(err("no task list was chosen"));
    }
    let existing = get_states(conn, account_id)?
        .into_iter()
        .find(|state| state.collection_url == url);
    if let Some(project) = into_project {
        if !project_alive(conn, project)? {
            return Err(err("the project no longer exists"));
        }
        let taken: Option<i64> = conn
            .query_row(
                "SELECT id FROM task_caldav_sync
                 WHERE project_id = ?1 AND NOT (account_id = ?2 AND collection_url = ?3)",
                params![project, account_id, url],
                |r| r.get(0),
            )
            .optional()?;
        if taken.is_some() {
            return Err(err("the project already syncs with another list"));
        }
    }
    let same = match &existing {
        Some(state) => match (state.project_id, into_project) {
            (Some(current), Some(wanted)) if current != wanted => false,
            (Some(project), _) => project_alive(conn, project)?,
            (None, _) => false,
        },
        None => false,
    };
    if same {
        conn.execute(
            "UPDATE task_caldav_sync SET enabled = 1, last_error = NULL
             WHERE account_id = ?1 AND collection_url = ?2",
            params![account_id, url],
        )?;
    } else {
        detach_project(conn, existing.as_ref().and_then(|state| state.project_id))?;
        let title: String = name.trim().chars().take(200).collect();
        let title = if title.is_empty() {
            "Tasks".to_owned()
        } else {
            title
        };
        let project_id = match into_project {
            Some(project) => {
                conn.execute(
                    "UPDATE tasks SET sync_state = 'dirty'
                     WHERE project_id = ?1 AND deleted_at IS NULL AND remote_id IS NULL",
                    [project],
                )?;
                project
            }
            None => {
                let mut store = super::SqliteTaskStore::new(conn);
                store.create_project_with(&title, "", columns)?.id
            }
        };
        conn.execute(
            "INSERT INTO task_caldav_sync
                (account_id, enabled, collection_url, collection_name, project_id,
                 ctag, sync_token, last_synced_at, last_error)
             VALUES (?1, 1, ?2, ?3, ?4, NULL, NULL, NULL, NULL)
             ON CONFLICT(account_id, collection_url) DO UPDATE SET
                enabled = 1, collection_name = excluded.collection_name,
                project_id = excluded.project_id, ctag = NULL, sync_token = NULL,
                last_synced_at = NULL, last_error = NULL",
            params![account_id, url, title, project_id],
        )?;
    }
    get_states(conn, account_id)?
        .into_iter()
        .find(|state| state.collection_url == url)
        .ok_or_else(|| CoreError::NotFound("task sync".into()))
}

/// Turn one list of the account off (its tasks stay, the other lists go on).
pub fn remove_list(conn: &Connection, account_id: i64, url: &str) -> Result<()> {
    conn.execute(
        "UPDATE task_caldav_sync SET enabled = 0
         WHERE account_id = ?1 AND collection_url = ?2",
        params![account_id, url.trim()],
    )?;
    Ok(())
}

/// What one cycle did, for the log and the tests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskSyncReport {
    /// Tasks created or changed on the server.
    pub pushed: usize,
    /// Tasks deleted on the server.
    pub deleted_remote: usize,
    pub pulled_new: usize,
    pub pulled_updated: usize,
    pub pulled_removed: usize,
    /// Changed on both sides and the local copy won.
    pub kept_local: usize,
    /// Server objects that were not used (unreadable, or the id is in use by a
    /// task of another project).
    pub skipped: usize,
    /// One line per task that could not be sent.
    pub failures: Vec<String>,
}

impl TaskSyncReport {
    fn absorb(&mut self, other: TaskSyncReport) {
        self.pushed += other.pushed;
        self.deleted_remote += other.deleted_remote;
        self.pulled_new += other.pulled_new;
        self.pulled_updated += other.pulled_updated;
        self.pulled_removed += other.pulled_removed;
        self.kept_local += other.kept_local;
        self.skipped += other.skipped;
        self.failures.extend(other.failures);
    }

    fn local_changed(&self) -> bool {
        self.pulled_new + self.pulled_updated + self.pulled_removed > 0
    }
}

// ---------------------------------------------------------------- push ----

struct PushRow {
    id: i64,
    uid: String,
    title: String,
    description: String,
    due_at: Option<i64>,
    start_at: Option<i64>,
    priority: i64,
    completed_at: Option<i64>,
    percent: Option<i64>,
    updated_at: i64,
    deleted_at: Option<i64>,
    remote_id: Option<String>,
    etag: Option<String>,
    column: ColumnKind,
    labels: Vec<String>,
    checklist: Vec<(bool, String)>,
    mail_ids: Vec<String>,
    remote_ical: Option<String>,
    context: Option<String>,
    assignee_email: Option<String>,
    assignee_name: Option<String>,
    follow_up_at: Option<i64>,
    move_back: bool,
    depends: Vec<String>,
    blocks: Vec<String>,
}

impl PushRow {
    fn todo(&self) -> VTodo {
        VTodo {
            uid: self.uid.clone(),
            summary: self.title.clone(),
            description: self.description.clone(),
            start: self.start_at,
            due: self.due_at,
            completed: self.completed_at,
            priority: self.priority.clamp(0, 3),
            percent: self.percent,
            categories: self.labels.clone(),
            checklist: self.checklist.clone(),
            mail_ids: self.mail_ids.clone(),
            column: Some(self.column),
            last_modified: Some(self.updated_at),
            has_extensions: true,
            context: self.context.clone(),
            assignee_email: self.assignee_email.clone().filter(|e| !e.is_empty()),
            assignee_name: self.assignee_name.clone().filter(|e| !e.is_empty()),
            follow_up: self.follow_up_at,
            move_back: self.move_back,
            depends: self.depends.clone(),
            blocks: self.blocks.clone(),
            ..VTodo::default()
        }
    }
}

fn dirty_rows(conn: &Connection, project_id: i64) -> Result<Vec<PushRow>> {
    let mut stmt = conn.prepare(
        "SELECT t.id, t.uid, t.title, t.description, t.due_at, t.start_at, t.priority,
                t.completed_at, t.percent, t.updated_at, t.deleted_at, t.remote_id, t.etag, c.kind,
                t.remote_ical, x.name, t.assignee_email, t.assignee_name, t.follow_up_at,
                t.move_back_on_reply
         FROM tasks t JOIN task_columns c ON c.id = t.column_id
         LEFT JOIN task_contexts x ON x.id = t.context_id AND x.deleted_at IS NULL
         WHERE t.project_id = ?1 AND t.sync_state = 'dirty'
         ORDER BY t.updated_at LIMIT ?2",
    )?;
    let mut rows = stmt
        .query_map(params![project_id, MAX_PUSH_PER_CYCLE], |r| {
            let kind: String = r.get(13)?;
            Ok(PushRow {
                id: r.get(0)?,
                uid: r.get(1)?,
                title: r.get(2)?,
                description: r.get(3)?,
                due_at: r.get(4)?,
                start_at: r.get(5)?,
                priority: r.get(6)?,
                completed_at: r.get(7)?,
                percent: r.get(8)?,
                updated_at: r.get(9)?,
                deleted_at: r.get(10)?,
                remote_id: r.get(11)?,
                etag: r.get(12)?,
                column: ColumnKind::parse(&kind).unwrap_or(ColumnKind::Custom),
                labels: Vec::new(),
                checklist: Vec::new(),
                mail_ids: Vec::new(),
                remote_ical: r.get(14)?,
                context: r.get(15)?,
                assignee_email: r.get(16)?,
                assignee_name: r.get(17)?,
                follow_up_at: r.get(18)?,
                move_back: r.get::<_, i64>(19)? != 0,
                depends: Vec::new(),
                blocks: Vec::new(),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for row in &mut rows {
        row.labels = conn
            .prepare(
                "SELECT l.name FROM task_label_links k JOIN task_labels l ON l.id = k.label_id
                 WHERE k.task_id = ?1 AND l.deleted_at IS NULL ORDER BY l.name",
            )?
            .query_map([row.id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        row.checklist = conn
            .prepare(
                "SELECT done, text FROM task_checklist_items
                 WHERE task_id = ?1 AND deleted_at IS NULL ORDER BY position",
            )?
            .query_map([row.id], |r| Ok((r.get::<_, i64>(0)? != 0, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        row.mail_ids = conn
            .prepare(
                "SELECT message_id FROM task_links
                 WHERE task_id = ?1 AND kind IN ('mail_received', 'mail_sent')
                   AND deleted_at IS NULL AND message_id IS NOT NULL ORDER BY id",
            )?
            .query_map([row.id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for (kind, target) in [
            ("task_depends", &mut row.depends),
            ("task_blocks", &mut row.blocks),
        ] {
            *target = conn
                .prepare(
                    "SELECT other_task_uid FROM task_links
                     WHERE task_id = ?1 AND kind = ?2 AND deleted_at IS NULL
                       AND other_task_uid IS NOT NULL ORDER BY id",
                )?
                .query_map(params![row.id, kind], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
        }
    }
    Ok(rows)
}

/// The path part of a collection URL, always ending in `/`.
fn collection_path(collection_url: &str) -> String {
    let mut path = match url::Url::parse(collection_url) {
        Ok(parsed) => parsed.path().to_owned(),
        Err(_) => collection_url.to_owned(),
    };
    if !path.ends_with('/') {
        path.push('/');
    }
    path
}

fn is_fatal(error: &CoreError) -> bool {
    matches!(error, CoreError::Offline | CoreError::NeedsReauth)
}

async fn push_all(
    db: &Db,
    t: &dyn Transport,
    state: &TaskSyncState,
    project_id: i64,
    report: &mut TaskSyncReport,
) -> Result<()> {
    let rows = db.read(move |conn| dirty_rows(conn, project_id)).await?;
    for row in rows {
        match push_row(db, t, state, project_id, &row).await {
            Ok(Pushed::Sent) => report.pushed += 1,
            Ok(Pushed::Reopened) => {
                report.pushed += 1;
                report.pulled_updated += 1;
            }
            Ok(Pushed::Deleted) => report.deleted_remote += 1,
            Ok(Pushed::Nothing) => {}
            Ok(Pushed::TookRemote) => report.pulled_updated += 1,
            Err(error) if is_fatal(&error) => return Err(error),
            Err(error) => report.failures.push(format!(
                "{}: {error}",
                row.title.chars().take(60).collect::<String>()
            )),
        }
    }
    Ok(())
}

enum Pushed {
    Sent,
    /// Sent as the next round of a series: the task here changed too.
    Reopened,
    Deleted,
    Nothing,
    /// A conflict was settled in favour of the server's copy.
    TookRemote,
}

async fn push_row(
    db: &Db,
    t: &dyn Transport,
    state: &TaskSyncState,
    project_id: i64,
    row: &PushRow,
) -> Result<Pushed> {
    let collection = &state.collection_url;
    let href = match row.remote_id.as_deref().filter(|h| !h.is_empty()) {
        Some(href) => href.to_owned(),
        None => format!(
            "{}{}.ics",
            collection_path(collection),
            sanitize_uid(&row.uid)
        ),
    };
    let abs = discovery::resolve(collection, &href)?;

    if row.deleted_at.is_some() {
        if row.remote_id.is_none() {
            // Never sent: nothing to delete on the server.
            let (id, updated) = (row.id, row.updated_at);
            db.write(move |conn| {
                conn.execute(
                    "UPDATE tasks SET sync_state = 'synced' WHERE id = ?1 AND updated_at = ?2",
                    params![id, updated],
                )?;
                Ok(())
            })
            .await?;
            return Ok(Pushed::Nothing);
        }
        return push_delete(db, t, &abs, &href, project_id, row).await;
    }

    let (body, rolled) = outgoing(row, row.remote_ical.as_deref());
    let response = put(t, &abs, &body, conditional(row)).await?;
    match response.status {
        s if (200..300).contains(&s) => {
            finish_put(db, t, &abs, &href, row, Some(response), &body, rolled).await
        }
        // 412/409: the server's copy changed; 404 on a conditional PUT: it is gone.
        412 | 409 | 404 => {
            settle_put_conflict(db, t, &abs, &href, project_id, row, &body, rolled).await
        }
        s => Err(err(format!("PUT {abs}: HTTP {s}"))),
    }
}

/// A finished repeating task, moved on to its next date.
struct Rolled {
    start: Option<i64>,
    due: Option<i64>,
}

/// What to `PUT` for `row`, written into `base`. A finished task that repeats
/// goes out as the next round of its series instead of as done.
fn outgoing(row: &PushRow, base: Option<&str>) -> (String, Option<Rolled>) {
    let next = base
        .filter(|_| row.completed_at.is_some())
        .and_then(vtodo::next_round);
    if let Some(next) = next
        && let Ok(parsed) = vtodo::parse(&next)
    {
        let mut todo = row.todo();
        todo.completed = None;
        todo.percent = None;
        todo.column = Some(ColumnKind::Inbox);
        todo.start = parsed.start;
        todo.due = parsed.due;
        todo.checklist.iter_mut().for_each(|item| item.0 = false);
        let rolled = Rolled {
            start: parsed.start,
            due: parsed.due,
        };
        let body = vtodo::render_merged(&todo, PRODID, Some(&next));
        return (body, Some(rolled));
    }
    (vtodo::render_merged(&row.todo(), PRODID, base), None)
}

fn conditional(row: &PushRow) -> Vec<(&'static str, String)> {
    match (&row.remote_id, &row.etag) {
        (Some(_), Some(etag)) => vec![("If-Match", etag.clone())],
        _ => vec![("If-None-Match", "*".to_owned())],
    }
}

async fn put(
    t: &dyn Transport,
    abs: &str,
    body: &str,
    headers: Vec<(&'static str, String)>,
) -> Result<crate::caldav::DavResponse> {
    let borrowed: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
    t.request("PUT", abs, None, &borrowed, Some(body.to_owned()))
        .await
}

/// A successful `PUT`: keep the etag (asking for it when the server left it
/// out of the answer) and clear the dirty mark.
#[allow(clippy::too_many_arguments)]
async fn finish_put(
    db: &Db,
    t: &dyn Transport,
    abs: &str,
    href: &str,
    row: &PushRow,
    response: Option<crate::caldav::DavResponse>,
    sent: &str,
    rolled: Option<Rolled>,
) -> Result<Pushed> {
    let mut etag = response.and_then(|r| r.etag);
    if etag.is_none()
        && let Ok(head) = t.request("HEAD", abs, None, &[], None).await
    {
        etag = head.etag;
    }
    let (id, updated) = (row.id, row.updated_at);
    let href = href.to_owned();
    // What the server now holds is what we sent; the next push merges into it.
    let sent = (sent.len() <= 256 * 1024).then(|| sent.to_owned());
    db.write(move |conn| {
        let tx = conn.transaction()?;
        // The series goes on: the task is open again, on its next date. Not
        // when it was changed again while the answer was on its way.
        let mut reopened = false;
        if let Some(rolled) = rolled {
            let project: i64 =
                tx.query_row("SELECT project_id FROM tasks WHERE id = ?1", [id], |r| {
                    r.get(0)
                })?;
            let column = column_for(&tx, project, ColumnKind::Inbox)?;
            reopened = tx.execute(
                "UPDATE tasks SET column_id = ?3, completed_at = NULL, percent = 0,
                     start_at = ?4, due_at = ?5
                 WHERE id = ?1 AND updated_at = ?2",
                params![id, updated, column, rolled.start, rolled.due],
            )? > 0;
            if reopened {
                tx.execute(
                    "UPDATE task_checklist_items SET done = 0 WHERE task_id = ?1",
                    [id],
                )?;
            }
        }
        tx.execute(
            "UPDATE tasks SET
                sync_state = CASE WHEN updated_at = ?2 THEN 'synced' ELSE 'dirty' END,
                remote_id = ?3, etag = ?4, remote_ical = ?5
             WHERE id = ?1",
            params![id, updated, href, etag, sent],
        )?;
        tx.commit()?;
        Ok(if reopened {
            Pushed::Reopened
        } else {
            Pushed::Sent
        })
    })
    .await
}

async fn push_delete(
    db: &Db,
    t: &dyn Transport,
    abs: &str,
    href: &str,
    project_id: i64,
    row: &PushRow,
) -> Result<Pushed> {
    let headers: Vec<(&str, &str)> = match &row.etag {
        Some(etag) => vec![("If-Match", etag.as_str())],
        None => Vec::new(),
    };
    let response = t.request("DELETE", abs, None, &headers, None).await?;
    match response.status {
        s if (200..300).contains(&s) || s == 404 => {
            db.write({
                let (id, updated) = (row.id, row.updated_at);
                move |conn| {
                    conn.execute(
                        "UPDATE tasks SET sync_state = 'synced', remote_id = NULL, etag = NULL, remote_ical = NULL
                         WHERE id = ?1 AND updated_at = ?2",
                        params![id, updated],
                    )?;
                    Ok(())
                }
            })
            .await?;
            Ok(Pushed::Deleted)
        }
        412 | 409 => {
            // Changed on the server since we last read it: the later change wins.
            let server = t.request("GET", abs, None, &[], None).await?;
            if server.status == 404 {
                return mark_gone(db, row).await.map(|()| Pushed::Deleted);
            }
            if !(200..300).contains(&server.status) {
                return Err(err(format!("GET {abs}: HTTP {}", server.status)));
            }
            let todo = vtodo::parse(&server.body).ok();
            let winner = vtodo::resolve(
                Some(row.updated_at),
                row.deleted_at,
                todo.as_ref().and_then(|todo| todo.last_modified),
                false,
            );
            match (winner, todo) {
                (Winner::Remote, Some(todo)) => {
                    let (href, etag) = (href.to_owned(), server.etag.clone());
                    db.write(move |conn| {
                        apply_pulled(
                            conn,
                            project_id,
                            &href,
                            etag.as_deref(),
                            &todo,
                            now_ms(),
                            true,
                        )
                        .map(|_| ())
                    })
                    .await?;
                    Ok(Pushed::TookRemote)
                }
                _ => {
                    let latest = server.etag.clone();
                    let headers: Vec<(&str, &str)> = match &latest {
                        Some(etag) => vec![("If-Match", etag.as_str())],
                        None => Vec::new(),
                    };
                    let again = t.request("DELETE", abs, None, &headers, None).await?;
                    if (200..300).contains(&again.status) || again.status == 404 {
                        mark_gone(db, row).await.map(|()| Pushed::Deleted)
                    } else {
                        Err(err(format!("DELETE {abs}: HTTP {}", again.status)))
                    }
                }
            }
        }
        s => Err(err(format!("DELETE {abs}: HTTP {s}"))),
    }
}

async fn mark_gone(db: &Db, row: &PushRow) -> Result<()> {
    let (id, updated) = (row.id, row.updated_at);
    db.write(move |conn| {
        conn.execute(
            "UPDATE tasks SET sync_state = 'synced', remote_id = NULL, etag = NULL, remote_ical = NULL
             WHERE id = ?1 AND updated_at = ?2",
            params![id, updated],
        )?;
        Ok(())
    })
    .await
}

/// `412`/`409` on a `PUT`: the server's copy changed (or vanished) since we
/// last read it. The copy changed last wins; our copy then goes up again with
/// the server's current etag.
#[allow(clippy::too_many_arguments)]
async fn settle_put_conflict(
    db: &Db,
    t: &dyn Transport,
    abs: &str,
    href: &str,
    project_id: i64,
    row: &PushRow,
    body: &str,
    rolled: Option<Rolled>,
) -> Result<Pushed> {
    let server = t.request("GET", abs, None, &[], None).await?;
    if server.status == 404 {
        // Deleted on the server while we edited: our edit keeps the task.
        let created = put(t, abs, body, vec![("If-None-Match", "*".to_owned())]).await?;
        if !created.ok() {
            return Err(err(format!("PUT {abs}: HTTP {}", created.status)));
        }
        return finish_put(db, t, abs, href, row, Some(created), body, rolled).await;
    }
    if !server.ok() {
        return Err(err(format!("GET {abs}: HTTP {}", server.status)));
    }
    let remote = vtodo::parse(&server.body).ok();
    let readable = remote.is_some();
    let winner = match &remote {
        Some(remote) => vtodo::resolve(Some(row.updated_at), None, remote.last_modified, false),
        // An unreadable copy is replaced by ours.
        None => Winner::Local,
    };
    match (winner, remote) {
        (Winner::Remote, Some(remote)) => {
            let (href, etag) = (href.to_owned(), server.etag.clone());
            db.write(move |conn| {
                apply_pulled(
                    conn,
                    project_id,
                    &href,
                    etag.as_deref(),
                    &remote,
                    now_ms(),
                    true,
                )
                .map(|_| ())
            })
            .await?;
            Ok(Pushed::TookRemote)
        }
        _ => {
            let headers = match &server.etag {
                Some(etag) => vec![("If-Match", etag.clone())],
                None => Vec::new(),
            };
            // Our fields go into the copy the server holds now, so what
            // another program added meanwhile (an alarm, say) is kept.
            let (body, rolled) = if readable {
                outgoing(row, Some(&server.body))
            } else {
                (body.to_owned(), rolled)
            };
            let again = put(t, abs, &body, headers).await?;
            if !again.ok() {
                return Err(err(format!(
                    "PUT {abs}: HTTP {} (the server copy changed again)",
                    again.status
                )));
            }
            finish_put(db, t, abs, href, row, Some(again), &body, rolled).await
        }
    }
}

// ---------------------------------------------------------------- pull ----

enum Applied {
    Created,
    Updated,
    /// Changed on both sides and ours is newer: only the etag was taken.
    KeptLocal,
    Skipped,
}

fn kind_of(todo: &VTodo) -> ColumnKind {
    let kind = todo.column.unwrap_or(ColumnKind::Inbox);
    if todo.completed.is_some() && kind != ColumnKind::Done {
        ColumnKind::Done
    } else {
        kind
    }
}

/// The project's column for a kind: the first of that kind, else its Inbox,
/// else its first column.
fn column_for(tx: &Connection, project_id: i64, kind: ColumnKind) -> Result<i64> {
    for wanted in [kind, ColumnKind::Inbox] {
        let found: Option<i64> = tx
            .query_row(
                "SELECT id FROM task_columns
                 WHERE project_id = ?1 AND kind = ?2 AND deleted_at IS NULL
                 ORDER BY position LIMIT 1",
                params![project_id, wanted.as_str()],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = found {
            return Ok(id);
        }
    }
    tx.query_row(
        "SELECT id FROM task_columns WHERE project_id = ?1 AND deleted_at IS NULL
         ORDER BY position LIMIT 1",
        [project_id],
        |r| r.get(0),
    )
    .optional()?
    .ok_or_else(|| err("the task project has no columns"))
}

fn end_position(tx: &Connection, column_id: i64) -> Result<String> {
    let last: Option<String> = tx
        .query_row(
            "SELECT position FROM tasks WHERE column_id = ?1 AND deleted_at IS NULL
             ORDER BY position DESC LIMIT 1",
            [column_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(position::after(last.as_deref()))
}

fn label_id(tx: &Connection, name: &str, now: i64) -> Result<i64> {
    let name: String = name.trim().chars().take(200).collect();
    let found: Option<i64> = tx
        .query_row(
            "SELECT id FROM task_labels WHERE name = ?1 COLLATE NOCASE AND deleted_at IS NULL",
            [&name],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(id) = found {
        return Ok(id);
    }
    tx.execute(
        "INSERT INTO task_labels (uid, name, colour, created_at, updated_at)
         VALUES (?1, ?2, '', ?3, ?3)",
        params![super::store::new_uid(), name, now],
    )?;
    Ok(tx.last_insert_rowid())
}

fn note(tx: &Connection, task_id: i64, text: &str, now: i64) -> Result<()> {
    tx.execute(
        "INSERT INTO task_activity (task_id, kind, text, at) VALUES (?1, 'synced', ?2, ?3)",
        params![task_id, text, now],
    )?;
    Ok(())
}

/// Write the server's copy into the task table: a new row (`existing` is
/// `None`) or an overwrite. The row ends up synced with the given href and etag.
fn write_task(
    tx: &Connection,
    existing: Option<i64>,
    project_id: i64,
    href: &str,
    etag: Option<&str>,
    todo: &VTodo,
    now: i64,
) -> Result<i64> {
    let modified = todo.last_modified.unwrap_or(now);
    let kind = kind_of(todo);
    let title: String = {
        let title: String = todo.summary.trim().chars().take(MAX_TITLE_CHARS).collect();
        if title.is_empty() {
            "Untitled task".to_owned()
        } else {
            title
        }
    };
    let completed = (kind == ColumnKind::Done).then(|| todo.completed.unwrap_or(modified));
    let id = match existing {
        None => {
            let column = column_for(tx, project_id, kind)?;
            let position = end_position(tx, column)?;
            tx.execute(
                "INSERT INTO tasks (uid, project_id, column_id, title, description, due_at,
                    start_at, priority, position, completed_at, source, created_at, updated_at,
                    percent, sync_state, remote_id, etag, remote_ical)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'manual', ?11, ?12, ?13,
                    'synced', ?14, ?15, ?16)",
                params![
                    todo.uid,
                    project_id,
                    column,
                    title,
                    todo.description,
                    todo.due,
                    todo.start,
                    todo.priority.clamp(0, 3),
                    position,
                    completed,
                    now,
                    modified,
                    todo.percent,
                    href,
                    etag,
                    todo.raw,
                ],
            )?;
            let id = tx.last_insert_rowid();
            note(tx, id, "Created from the CalDAV server", now)?;
            id
        }
        Some(id) => {
            // Keep the column when it already has the right kind; moving
            // between two columns of one kind would shuffle the board.
            let (current_column, current_kind): (i64, String) = tx.query_row(
                "SELECT t.column_id, c.kind FROM tasks t JOIN task_columns c ON c.id = t.column_id
                 WHERE t.id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let (column, position) = if current_kind == kind.as_str() {
                (current_column, None)
            } else {
                let column = column_for(tx, project_id, kind)?;
                (column, Some(end_position(tx, column)?))
            };
            tx.execute(
                "UPDATE tasks SET title = ?2, description = ?3, due_at = ?4, start_at = ?5,
                    priority = ?6, completed_at = ?7, percent = ?8, column_id = ?9,
                    position = COALESCE(?10, position), updated_at = ?11, deleted_at = NULL,
                    sync_state = 'synced', remote_id = ?12, etag = ?13, remote_ical = ?14
                 WHERE id = ?1",
                params![
                    id,
                    title,
                    todo.description,
                    todo.due,
                    todo.start,
                    todo.priority.clamp(0, 3),
                    completed,
                    todo.percent,
                    column,
                    position,
                    modified,
                    href,
                    etag,
                    todo.raw,
                ],
            )?;
            note(tx, id, "Updated from the CalDAV server", now)?;
            id
        }
    };

    // Context, assignee and follow-up: a copy without them never clears ours.
    if let Some(name) = &todo.context {
        let found: Option<i64> = tx
            .query_row(
                "SELECT id FROM task_contexts WHERE name = ?1 COLLATE NOCASE AND deleted_at IS NULL",
                [name],
                |r| r.get(0),
            )
            .optional()?;
        let context = match found {
            Some(context) => context,
            None => {
                tx.execute(
                    "INSERT INTO task_contexts (uid, name, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?3)",
                    params![super::store::new_uid(), name, now],
                )?;
                tx.last_insert_rowid()
            }
        };
        tx.execute(
            "UPDATE tasks SET context_id = ?2 WHERE id = ?1",
            params![id, context],
        )?;
    }
    if let Some(email) = &todo.assignee_email {
        tx.execute(
            "UPDATE tasks SET assignee_email = ?2, assignee_name = ?3 WHERE id = ?1",
            params![id, email, todo.assignee_name],
        )?;
    }
    if let Some(at) = todo.follow_up {
        tx.execute(
            "UPDATE tasks SET follow_up_at = ?2 WHERE id = ?1",
            params![id, at],
        )?;
    }
    if todo.move_back {
        tx.execute(
            "UPDATE tasks SET move_back_on_reply = 1 WHERE id = ?1",
            [id],
        )?;
    }

    // Dependencies are only ever added by a pull, like mail links.
    for (kind, uids) in [
        ("task_depends", &todo.depends),
        ("task_blocks", &todo.blocks),
    ] {
        for other in uids.iter().filter(|other| **other != todo.uid) {
            let known: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM task_links
                     WHERE task_id = ?1 AND kind = ?2 AND other_task_uid = ?3
                       AND deleted_at IS NULL",
                    params![id, kind, other],
                    |r| r.get(0),
                )
                .optional()?;
            if known.is_none() {
                tx.execute(
                    "INSERT INTO task_links (uid, task_id, kind, other_task_uid, created_at,
                        updated_at, sync_state)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?5, 'synced')",
                    params![super::store::new_uid(), id, kind, other, now],
                )?;
            }
        }
    }

    // Labels follow CATEGORIES.
    tx.execute("DELETE FROM task_label_links WHERE task_id = ?1", [id])?;
    for name in &todo.categories {
        let label = label_id(tx, name, now)?;
        tx.execute(
            "INSERT OR IGNORE INTO task_label_links (task_id, label_id) VALUES (?1, ?2)",
            params![id, label],
        )?;
    }

    // The checklist is ours: only a copy that carries our lines may replace it.
    if todo.has_extensions {
        let current: Vec<(bool, String)> = tx
            .prepare(
                "SELECT done, text FROM task_checklist_items
                 WHERE task_id = ?1 AND deleted_at IS NULL ORDER BY position",
            )?
            .query_map([id], |r| Ok((r.get::<_, i64>(0)? != 0, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        if current != todo.checklist {
            tx.execute("DELETE FROM task_checklist_items WHERE task_id = ?1", [id])?;
            let mut last: Option<String> = None;
            for (done, text) in &todo.checklist {
                let key = position::after(last.as_deref());
                tx.execute(
                    "INSERT INTO task_checklist_items
                        (uid, task_id, text, done, position, created_at, updated_at, sync_state)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, 'synced')",
                    params![super::store::new_uid(), id, text, *done as i64, key, now],
                )?;
                last = Some(key);
            }
        }
    }

    // Mail links are only ever added by a pull.
    for message_id in &todo.mail_ids {
        let known: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM task_links
                 WHERE task_id = ?1 AND message_id = ?2 AND deleted_at IS NULL",
                params![id, message_id],
                |r| r.get(0),
            )
            .optional()?;
        if known.is_none() {
            tx.execute(
                "INSERT INTO task_links (uid, task_id, kind, message_id, created_at, updated_at,
                    sync_state)
                 VALUES (?1, ?2, 'mail_received', ?3, ?4, ?4, 'synced')",
                params![super::store::new_uid(), id, message_id, now],
            )?;
        }
    }
    Ok(id)
}

/// Apply one server object. `remote_wins` is set when the caller already
/// decided the conflict in the server's favour.
fn apply_pulled(
    conn: &mut Connection,
    project_id: i64,
    href: &str,
    etag: Option<&str>,
    todo: &VTodo,
    now: i64,
    remote_wins: bool,
) -> Result<Applied> {
    let tx = conn.transaction()?;
    let local: Option<(i64, i64, String, i64, Option<i64>)> = tx
        .query_row(
            "SELECT id, project_id, sync_state, updated_at, deleted_at FROM tasks WHERE uid = ?1",
            [&todo.uid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let applied = match local {
        None => {
            write_task(&tx, None, project_id, href, etag, todo, now)?;
            Applied::Created
        }
        Some((_, other_project, ..)) if other_project != project_id => Applied::Skipped,
        Some((id, _, state, updated_at, deleted_at)) => {
            let dirty = state == "dirty";
            let winner = if dirty && !remote_wins {
                vtodo::resolve(Some(updated_at), deleted_at, todo.last_modified, false)
            } else {
                Winner::Remote
            };
            match winner {
                Winner::Remote => {
                    write_task(&tx, Some(id), project_id, href, etag, todo, now)?;
                    Applied::Updated
                }
                Winner::Local => {
                    // Only take the new etag, so our next push is not refused.
                    tx.execute(
                        "UPDATE tasks SET remote_id = ?2, etag = ?3, remote_ical = ?4 WHERE id = ?1",
                        params![id, href, etag, todo.raw],
                    )?;
                    Applied::KeptLocal
                }
            }
        }
    };
    tx.commit()?;
    Ok(applied)
}

/// A resource that is gone from the server.
fn apply_removed(
    conn: &mut Connection,
    project_id: i64,
    href: &str,
    last_synced_at: Option<i64>,
    now: i64,
) -> Result<Applied> {
    let tx = conn.transaction()?;
    let local: Option<(i64, String, i64, Option<i64>)> = tx
        .query_row(
            "SELECT id, sync_state, updated_at, deleted_at FROM tasks
             WHERE project_id = ?1 AND remote_id = ?2",
            params![project_id, href],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((id, state, updated_at, deleted_at)) = local else {
        return Ok(Applied::Skipped);
    };
    let winner = if state == "dirty" {
        vtodo::resolve(Some(updated_at), deleted_at, last_synced_at, true)
    } else {
        Winner::Remote
    };
    let applied = match winner {
        Winner::Local => {
            // Edited after the server deleted it: the task stays and is
            // created again by the next push.
            tx.execute(
                "UPDATE tasks SET remote_id = NULL, etag = NULL, remote_ical = NULL WHERE id = ?1",
                [id],
            )?;
            Applied::KeptLocal
        }
        Winner::Remote => {
            if deleted_at.is_none() {
                tx.execute(
                    "UPDATE tasks SET deleted_at = ?2, updated_at = ?2, sync_state = 'synced',
                        remote_id = NULL, etag = NULL, remote_ical = NULL WHERE id = ?1",
                    params![id, now],
                )?;
            } else {
                tx.execute(
                    "UPDATE tasks SET sync_state = 'synced', remote_id = NULL, etag = NULL, remote_ical = NULL
                     WHERE id = ?1",
                    [id],
                )?;
            }
            Applied::Updated
        }
    };
    tx.commit()?;
    Ok(applied)
}

async fn pull(
    db: &Db,
    t: &dyn Transport,
    state: &TaskSyncState,
    project_id: i64,
    report: &mut TaskSyncReport,
) -> Result<()> {
    let row_id = state.id;
    let collection = state.collection_url.as_str();
    let probe = t
        .request(
            "PROPFIND",
            collection,
            Some("0"),
            &[],
            Some(xml::propfind_ctag()),
        )
        .await?;
    if probe.status == 404 {
        return Err(err("the task list no longer exists on the server"));
    }
    if probe.status != 207 {
        return Err(err(format!("task list: HTTP {}", probe.status)));
    }
    let probed = xml::parse_multistatus(&probe.body)?;
    let ctag = probed.items.first().and_then(|i| i.ctag.clone());
    let current_token = probed.items.first().and_then(|i| i.sync_token.clone());
    if ctag.is_some() && ctag == state.ctag {
        let at = now_ms();
        db.write(move |conn| record_pull(conn, row_id, None, None, at, true))
            .await?;
        return Ok(());
    }

    let mut removed: Vec<String> = Vec::new();
    let mut changed: Vec<(String, Option<String>)> = Vec::new();
    let mut new_token: Option<String> = None;
    let mut incremental = false;

    if let Some(token) = &state.sync_token {
        let response = t
            .request(
                "REPORT",
                collection,
                Some("1"),
                &[],
                Some(xml::report_sync_collection(token)),
            )
            .await?;
        if response.status == 207 && !response.body.contains("valid-sync-token") {
            let listing = xml::parse_multistatus(&response.body)?;
            let own = href_path(collection);
            for item in &listing.items {
                let path = href_path(&item.href);
                if path.is_empty() || path == own {
                    continue;
                }
                if item.status == 404 {
                    removed.push(path);
                } else {
                    changed.push((path, item.etag.clone()));
                }
            }
            new_token = listing.sync_token.or_else(|| current_token.clone());
            incremental = true;
        }
    }

    if !incremental {
        let response = t
            .request(
                "REPORT",
                collection,
                Some("1"),
                &[],
                Some(xml::report_task_query()),
            )
            .await?;
        if response.status != 207 {
            return Err(err(format!("task query: HTTP {}", response.status)));
        }
        let listing = xml::parse_multistatus(&response.body)?;
        let server: Vec<(String, Option<String>)> = listing
            .items
            .iter()
            .filter(|i| i.status == 200 && !i.href.is_empty())
            .map(|i| (href_path(&i.href), i.etag.clone()))
            .collect();
        let known: Vec<(String, Option<String>)> =
            db.read(move |conn| local_hrefs(conn, project_id)).await?;
        let on_server: std::collections::HashSet<&str> =
            server.iter().map(|(h, _)| h.as_str()).collect();
        for (href, _) in &known {
            if !on_server.contains(href.as_str()) {
                removed.push(href.clone());
            }
        }
        changed = server;
        new_token = current_token.clone();
    }

    // Skip what we already hold at the same etag.
    {
        let known: std::collections::HashMap<String, Option<String>> = db
            .read(move |conn| local_hrefs(conn, project_id))
            .await?
            .into_iter()
            .collect();
        changed.retain(|(href, etag)| match known.get(href) {
            Some(stored) => etag.is_none() || stored != etag,
            None => true,
        });
    }

    for batch in changed.chunks(MULTIGET_BATCH) {
        let hrefs: Vec<String> = batch.iter().map(|(h, _)| h.clone()).collect();
        let response = t
            .request(
                "REPORT",
                collection,
                Some("1"),
                &[],
                Some(xml::report_multiget(&hrefs)),
            )
            .await?;
        if response.status != 207 {
            return Err(err(format!("task multiget: HTTP {}", response.status)));
        }
        let listing = xml::parse_multistatus(&response.body)?;
        let items: Vec<(String, Option<String>, String)> = listing
            .items
            .iter()
            .filter(|i| i.status == 200)
            .filter_map(|i| Some((href_path(&i.href), i.etag.clone(), i.calendar_data.clone()?)))
            .collect();
        let outcome = db
            .write(move |conn| {
                let now = now_ms();
                let mut counts = [0usize; 4];
                for (href, etag, data) in &items {
                    let Ok(todo) = vtodo::parse(data) else {
                        counts[3] += 1;
                        continue;
                    };
                    match apply_pulled(conn, project_id, href, etag.as_deref(), &todo, now, false)?
                    {
                        Applied::Created => counts[0] += 1,
                        Applied::Updated => counts[1] += 1,
                        Applied::KeptLocal => counts[2] += 1,
                        Applied::Skipped => counts[3] += 1,
                    }
                }
                Ok(counts)
            })
            .await?;
        report.pulled_new += outcome[0];
        report.pulled_updated += outcome[1];
        report.kept_local += outcome[2];
        report.skipped += outcome[3];
    }

    if !removed.is_empty() {
        let last = state.last_synced_at;
        let outcome = db
            .write(move |conn| {
                let now = now_ms();
                let mut counts = [0usize; 2];
                for href in &removed {
                    match apply_removed(conn, project_id, href, last, now)? {
                        Applied::Updated => counts[0] += 1,
                        Applied::KeptLocal => counts[1] += 1,
                        _ => {}
                    }
                }
                Ok(counts)
            })
            .await?;
        report.pulled_removed += outcome[0];
        report.kept_local += outcome[1];
    }

    let at = now_ms();
    db.write(move |conn| {
        record_pull(
            conn,
            row_id,
            ctag.as_deref(),
            new_token.as_deref(),
            at,
            false,
        )
    })
    .await
}

/// `(href, etag)` of the project's live tasks that exist on the server.
fn local_hrefs(conn: &Connection, project_id: i64) -> Result<Vec<(String, Option<String>)>> {
    let mut stmt = conn.prepare(
        "SELECT remote_id, etag FROM tasks
         WHERE project_id = ?1 AND remote_id IS NOT NULL AND deleted_at IS NULL",
    )?;
    let rows = stmt
        .query_map([project_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Keep the pull state. With `unchanged` the stored ctag and token stay.
fn record_pull(
    conn: &Connection,
    row_id: i64,
    ctag: Option<&str>,
    token: Option<&str>,
    at: i64,
    unchanged: bool,
) -> Result<()> {
    if unchanged {
        conn.execute(
            "UPDATE task_caldav_sync SET last_synced_at = ?2 WHERE id = ?1",
            params![row_id, at],
        )?;
    } else {
        conn.execute(
            "UPDATE task_caldav_sync SET ctag = ?2, sync_token = ?3, last_synced_at = ?4
             WHERE id = ?1",
            params![row_id, ctag, token, at],
        )?;
    }
    Ok(())
}

// ---------------------------------------------------------------- cycle ----

/// One sync of every task list of one account. Per-task failures are kept in
/// the report (and in each list's `last_error`); an error is returned for what
/// stops a list (no connection, sign-in, the collection itself) after the other
/// lists were tried, the first one wins.
pub async fn sync_account_tasks(
    db: &Db,
    bus: &EventBus,
    t: &dyn Transport,
    account_id: i64,
) -> Result<TaskSyncReport> {
    let states = db
        .read(move |conn| get_states(conn, account_id))
        .await?
        .into_iter()
        .filter(|state| state.enabled)
        .collect::<Vec<_>>();
    let mut total = TaskSyncReport::default();
    let mut first_error: Option<CoreError> = None;
    for state in states {
        match sync_list(db, bus, t, state).await {
            Ok(report) => total.absorb(report),
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(total),
    }
}

async fn sync_list(
    db: &Db,
    bus: &EventBus,
    t: &dyn Transport,
    state: TaskSyncState,
) -> Result<TaskSyncReport> {
    let row_id = state.id;
    let Some(project_id) = state.project_id else {
        return Ok(TaskSyncReport::default());
    };
    let alive = db.read(move |conn| project_alive(conn, project_id)).await?;
    if !alive {
        let message = "the project of this task list was deleted; choose the list again".to_owned();
        store_error(db, row_id, Some(message.clone())).await?;
        return Err(err(message));
    }

    let mut report = TaskSyncReport::default();
    let result = async {
        push_all(db, t, &state, project_id, &mut report).await?;
        // A cycle's own pushes change the server's ctag, which the pull then
        // reads as news; the etag check skips what we already hold.
        let fresh = db
            .read(move |conn| get_state_by_id(conn, row_id))
            .await?
            .unwrap_or(state.clone());
        pull(db, t, &fresh, project_id, &mut report).await?;
        if report.kept_local > 0 {
            push_all(db, t, &fresh, project_id, &mut report).await?;
        }
        Ok::<(), CoreError>(())
    }
    .await;

    let error = match &result {
        Err(error) => Some(error.to_string()),
        Ok(()) if !report.failures.is_empty() => Some(format!(
            "{} task(s) could not be synced; first: {}",
            report.failures.len(),
            report.failures[0]
        )),
        Ok(()) => None,
    };
    store_error(db, row_id, error).await?;
    if report.local_changed() {
        bus.emit(CoreEvent::TasksChanged);
    }
    result.map(|()| report)
}

async fn store_error(db: &Db, row_id: i64, error: Option<String>) -> Result<()> {
    db.write(move |conn| {
        conn.execute(
            "UPDATE task_caldav_sync SET last_error = ?2 WHERE id = ?1",
            params![row_id, error],
        )?;
        Ok(())
    })
    .await
}

/// Accounts with a task sync that has unsent changes.
pub fn accounts_with_unsent_changes(conn: &Connection) -> Result<Vec<i64>> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT s.account_id FROM task_caldav_sync s
         JOIN tasks t ON t.project_id = s.project_id
         WHERE s.enabled = 1 AND t.sync_state = 'dirty'",
    )?;
    let rows = stmt
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    Ok(rows)
}

#[cfg(test)]
mod tests;
