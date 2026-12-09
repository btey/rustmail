//! Optional task sync with Microsoft To Do (Microsoft Graph, Microsoft 365
//! accounts) and Google Tasks (Gmail accounts). Off by default; each remote
//! task list the user picks fills one project.
//!
//! # Shape
//! - `task_remote_sync` (mail database, migration 030) holds one row per
//!   (account, list): the provider (`graph` or `google`), the list, the
//!   project it fills and the pull state (a delta link or an "updated since"
//!   time, kept as an opaque token).
//! - The provider side is the [`RemoteTasks`] trait; `exchange/todo.rs` and
//!   `tasks/google_tasks.rs` implement it over HTTP. This file holds
//!   everything that does not depend on the provider, so it is tested once
//!   with an in-memory fake and the two HTTP clients are tested against
//!   in-process servers.
//! - `tasks.sync_state = 'dirty'` is the push queue (as for CalDAV),
//!   `tasks.remote_id` holds the provider's task id and `tasks.etag` its etag
//!   (or, for Google, the `updated` time when the API gives no etag).
//! - A cycle is: **pull** what changed on the server (applying it, with the
//!   conflict policy), then **push** the dirty tasks. Pulling first matters
//!   because Microsoft To Do has no conditional update: a task changed on both
//!   sides is settled before anything is sent.
//!
//! # Mapping
//! - title, notes (`body` / `notes`), due date, completion, importance
//!   (high is priority 3, low is 1, normal is none or 2).
//! - Status: completed is the Done column; In progress (Microsoft only) is
//!   Next actions; everything else is the Inbox. A task keeps its own column
//!   when the remote status does not change what kind of column it needs.
//! - Checklist items map to Microsoft's `checklistItems`; Google Tasks'
//!   subtasks are not mapped.
//! - Not synced: reminders, repeat rules, labels, contexts, assignees, links,
//!   dependencies. A pull never clears any of them.
//! - Both services keep only the **date** of a due date. A due time is kept
//!   here while the date on the server is the same day.
//!
//! # Rules
//! - Conflicts follow [`vtodo::resolve`]: the copy changed last wins, a tie
//!   goes to the local copy, an edit made after the server deleted the task
//!   keeps it (it is created again).
//! - Nothing here talks to the network except through the [`RemoteTasks`]
//!   given.

use super::vtodo::{self, Winner};
use super::{ColumnKind, ColumnSet, TaskStore, position};
use crate::db::Db;
use crate::error::{CoreError, Result};
use crate::events::{CoreEvent, EventBus};
use crate::models::now_ms;
use async_trait::async_trait;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashSet;

pub const PROVIDER_GRAPH: &str = "graph";
pub const PROVIDER_GOOGLE: &str = "google";
/// Tasks of an Exchange ActiveSync account (`activesync/tasks.rs`).
pub const PROVIDER_ACTIVESYNC: &str = "activesync";

/// Dirty tasks sent per cycle; the rest wait for the next one.
const MAX_PUSH_PER_CYCLE: i64 = 200;
const MAX_TITLE_CHARS: usize = 500;
const MAX_CHECKLIST_ITEMS: usize = 100;

fn err(message: impl Into<String>) -> CoreError {
    CoreError::Other(message.into())
}

// ------------------------------------------------------------ provider ----

/// A task list the provider offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteList {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RemoteStatus {
    #[default]
    NotStarted,
    InProgress,
    Completed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Importance {
    Low,
    #[default]
    Normal,
    High,
}

impl Importance {
    pub fn of_priority(priority: i64) -> Self {
        match priority {
            3 => Importance::High,
            1 => Importance::Low,
            _ => Importance::Normal,
        }
    }

    pub fn to_priority(self) -> i64 {
        match self {
            Importance::High => 3,
            Importance::Low => 1,
            Importance::Normal => 0,
        }
    }
}

/// One task as the provider holds it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteTask {
    pub id: String,
    pub etag: Option<String>,
    pub title: String,
    pub notes: String,
    pub status: RemoteStatus,
    /// Milliseconds since the epoch (midnight UTC for a date).
    pub due: Option<i64>,
    pub completed_at: Option<i64>,
    /// `None`: the provider has no importance, so our priority stays.
    pub importance: Option<Importance>,
    /// When the provider last changed it.
    pub updated_at: Option<i64>,
    /// `None`: this answer carries no checklist, so ours stays as it is.
    pub checklist: Option<Vec<(bool, String)>>,
    /// The task was deleted on the server (a delta entry).
    pub removed: bool,
}

/// What a pull brought.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pull {
    pub tasks: Vec<RemoteTask>,
    /// The token for the next pull (kept only when the pull was complete).
    pub token: Option<String>,
    /// The answer lists every task of the list, so what is missing is gone.
    pub full: bool,
}

/// The answer to an update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Update {
    Done(RemoteTask),
    /// The server's copy changed since `etag` was read.
    Conflict,
    /// The task no longer exists on the server.
    Gone,
}

#[async_trait]
pub trait RemoteTasks: Send + Sync {
    async fn lists(&self) -> Result<Vec<RemoteList>>;
    /// The tasks changed since `token` (all of them without one). An expired
    /// token is the provider's own business: it starts over and says `full`.
    async fn pull(&self, list_id: &str, token: Option<&str>) -> Result<Pull>;
    async fn get(&self, list_id: &str, id: &str) -> Result<Option<RemoteTask>>;
    async fn create(&self, list_id: &str, task: &RemoteTask) -> Result<RemoteTask>;
    async fn update(
        &self,
        list_id: &str,
        id: &str,
        etag: Option<&str>,
        task: &RemoteTask,
    ) -> Result<Update>;
    /// A task that is already gone is not an error.
    async fn delete(&self, list_id: &str, id: &str) -> Result<()>;
}

// --------------------------------------------------------------- state ----

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RemoteSyncState {
    pub id: i64,
    pub account_id: i64,
    pub provider: String,
    pub enabled: bool,
    pub list_id: String,
    pub list_name: String,
    pub project_id: Option<i64>,
    pub delta_token: Option<String>,
    pub last_synced_at: Option<i64>,
    pub last_error: Option<String>,
}

const STATE_SELECT: &str = "SELECT id, account_id, provider, enabled, list_id, list_name, \
     project_id, delta_token, last_synced_at, last_error FROM task_remote_sync";

fn state_from_row(row: &rusqlite::Row) -> rusqlite::Result<RemoteSyncState> {
    Ok(RemoteSyncState {
        id: row.get(0)?,
        account_id: row.get(1)?,
        provider: row.get(2)?,
        enabled: row.get::<_, i64>(3)? != 0,
        list_id: row.get(4)?,
        list_name: row.get(5)?,
        project_id: row.get(6)?,
        delta_token: row.get(7)?,
        last_synced_at: row.get(8)?,
        last_error: row.get(9)?,
    })
}

pub fn get_states(conn: &Connection, account_id: i64) -> Result<Vec<RemoteSyncState>> {
    let mut stmt = conn.prepare(&format!("{STATE_SELECT} WHERE account_id = ?1 ORDER BY id"))?;
    let rows = stmt
        .query_map([account_id], state_from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub fn list_states(conn: &Connection) -> Result<Vec<RemoteSyncState>> {
    let mut stmt = conn.prepare(&format!("{STATE_SELECT} ORDER BY id"))?;
    let rows = stmt
        .query_map([], state_from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn get_state(conn: &Connection, id: i64) -> Result<Option<RemoteSyncState>> {
    Ok(conn
        .query_row(
            &format!("{STATE_SELECT} WHERE id = ?1"),
            [id],
            state_from_row,
        )
        .optional()?)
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

/// Turn the sync on for `list` (id and name) of an account, or off for every
/// list of the account with `None`. A list that was not synced before becomes
/// a new project, or fills `into_project` (its live tasks that are not on the
/// server yet are then sent). A project serves one list only; the tasks of a
/// project that is no longer synced stay as local tasks.
pub fn configure(
    conn: &mut Connection,
    account_id: i64,
    provider: &str,
    list: Option<(&str, &str)>,
    into_project: Option<i64>,
    columns: ColumnSet,
) -> Result<Vec<RemoteSyncState>> {
    let Some((list_id, name)) = list else {
        conn.execute(
            "UPDATE task_remote_sync SET enabled = 0 WHERE account_id = ?1",
            [account_id],
        )?;
        return get_states(conn, account_id);
    };
    let list_id = list_id.trim();
    if list_id.is_empty() {
        return Err(err("no task list was chosen"));
    }
    let existing: Option<RemoteSyncState> = get_states(conn, account_id)?
        .into_iter()
        .find(|state| state.list_id == list_id);
    if let Some(project) = into_project {
        if !project_alive(conn, project)? {
            return Err(err("the project no longer exists"));
        }
        let taken: bool = conn
            .query_row(
                "SELECT 1 FROM task_remote_sync WHERE project_id = ?1 AND NOT (account_id = ?2 AND list_id = ?3)
                 UNION ALL SELECT 1 FROM task_caldav_sync WHERE project_id = ?1",
                params![project, account_id, list_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if taken {
            return Err(err("the project already syncs with another task list"));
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
            "UPDATE task_remote_sync SET enabled = 1, last_error = NULL
             WHERE account_id = ?1 AND list_id = ?2",
            params![account_id, list_id],
        )?;
    } else {
        if let Some(old) = existing.as_ref().and_then(|state| state.project_id) {
            conn.execute(
                "UPDATE tasks SET remote_id = NULL, etag = NULL WHERE project_id = ?1",
                [old],
            )?;
        }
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
            "INSERT INTO task_remote_sync
                (account_id, provider, enabled, list_id, list_name, project_id,
                 delta_token, last_synced_at, last_error)
             VALUES (?1, ?2, 1, ?3, ?4, ?5, NULL, NULL, NULL)
             ON CONFLICT(account_id, list_id) DO UPDATE SET
                provider = excluded.provider, enabled = 1, list_name = excluded.list_name,
                project_id = excluded.project_id, delta_token = NULL,
                last_synced_at = NULL, last_error = NULL",
            params![account_id, provider, list_id, title, project_id],
        )?;
    }
    get_states(conn, account_id)
}

/// Accounts with a synced list that has unsent changes (for the nudge).
pub fn accounts_with_unsent_changes(conn: &Connection) -> Result<Vec<i64>> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT s.account_id FROM task_remote_sync s
         JOIN tasks t ON t.project_id = s.project_id
         WHERE s.enabled = 1 AND t.sync_state = 'dirty'",
    )?;
    let rows = stmt
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    Ok(rows)
}

/// What one cycle did, for the log and the tests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteSyncReport {
    pub pushed: usize,
    pub deleted_remote: usize,
    pub pulled_new: usize,
    pub pulled_updated: usize,
    pub pulled_removed: usize,
    /// Changed on both sides and the local copy won.
    pub kept_local: usize,
    /// One line per task that could not be sent.
    pub failures: Vec<String>,
}

impl RemoteSyncReport {
    fn local_changed(&self) -> bool {
        self.pulled_new + self.pulled_updated + self.pulled_removed > 0
    }
}

fn is_fatal(error: &CoreError) -> bool {
    matches!(error, CoreError::Offline | CoreError::NeedsReauth)
}

// ---------------------------------------------------------------- pull ----

enum Applied {
    Created,
    Updated,
    KeptLocal,
    Skipped,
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

const DAY_MS: i64 = 86_400_000;

fn same_day(a: i64, b: i64) -> bool {
    a.div_euclid(DAY_MS) == b.div_euclid(DAY_MS)
}

/// Write the server's copy into the task table: a new row (`existing` is
/// `None`) or an overwrite. The row ends up synced with the id and etag.
fn write_task(
    tx: &Connection,
    existing: Option<i64>,
    project_id: i64,
    remote: &RemoteTask,
    now: i64,
) -> Result<i64> {
    let modified = remote.updated_at.unwrap_or(now);
    let title: String = {
        let title: String = remote.title.trim().chars().take(MAX_TITLE_CHARS).collect();
        if title.is_empty() {
            "Untitled task".to_owned()
        } else {
            title
        }
    };
    let done = remote.status == RemoteStatus::Completed;
    let completed = done.then(|| remote.completed_at.unwrap_or(modified));
    let wanted_kind = match remote.status {
        RemoteStatus::Completed => ColumnKind::Done,
        RemoteStatus::InProgress => ColumnKind::Next,
        RemoteStatus::NotStarted => ColumnKind::Inbox,
    };
    let id = match existing {
        None => {
            let column = column_for(tx, project_id, wanted_kind)?;
            let position = end_position(tx, column)?;
            tx.execute(
                "INSERT INTO tasks (uid, project_id, column_id, title, description, due_at,
                    priority, position, completed_at, source, created_at, updated_at,
                    sync_state, remote_id, etag)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'manual', ?10, ?11,
                    'synced', ?12, ?13)",
                params![
                    super::store::new_uid(),
                    project_id,
                    column,
                    title,
                    remote.notes,
                    remote.due,
                    remote.importance.map_or(0, Importance::to_priority),
                    position,
                    completed,
                    now,
                    modified,
                    remote.id,
                    remote.etag,
                ],
            )?;
            let id = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO task_activity (task_id, kind, text, at)
                 VALUES (?1, 'synced', 'Created from the task service', ?2)",
                params![id, now],
            )?;
            id
        }
        Some(id) => {
            let (current_column, current_kind, current_due, current_priority): (
                i64,
                String,
                Option<i64>,
                i64,
            ) = tx.query_row(
                "SELECT t.column_id, c.kind, t.due_at, t.priority
                 FROM tasks t JOIN task_columns c ON c.id = t.column_id WHERE t.id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?;
            // Done follows the server; an open task keeps its own column
            // (Waiting, Scheduled, a custom one) unless it was done before.
            let keep_column = if done {
                current_kind == ColumnKind::Done.as_str()
            } else {
                current_kind != ColumnKind::Done.as_str()
            };
            let (column, position) = if keep_column {
                (current_column, None)
            } else {
                let column = column_for(tx, project_id, wanted_kind)?;
                (column, Some(end_position(tx, column)?))
            };
            // Only the date is kept on the server: a due time stays while the
            // day is the same. Same importance keeps a priority of 2.
            let due = match (current_due, remote.due) {
                (Some(local), Some(server)) if same_day(local, server) => Some(local),
                (_, server) => server,
            };
            let priority = match remote.importance {
                Some(importance) if Importance::of_priority(current_priority) != importance => {
                    importance.to_priority()
                }
                _ => current_priority,
            };
            tx.execute(
                "UPDATE tasks SET title = ?2, description = ?3, due_at = ?4, priority = ?5,
                    completed_at = ?6, column_id = ?7, position = COALESCE(?8, position),
                    updated_at = ?9, deleted_at = NULL, sync_state = 'synced',
                    remote_id = ?10, etag = ?11
                 WHERE id = ?1",
                params![
                    id,
                    title,
                    remote.notes,
                    due,
                    priority,
                    completed,
                    column,
                    position,
                    modified,
                    remote.id,
                    remote.etag,
                ],
            )?;
            tx.execute(
                "INSERT INTO task_activity (task_id, kind, text, at)
                 VALUES (?1, 'synced', 'Updated from the task service', ?2)",
                params![id, now],
            )?;
            id
        }
    };
    if let Some(items) = &remote.checklist {
        let current: Vec<(bool, String)> = tx
            .prepare(
                "SELECT done, text FROM task_checklist_items
                 WHERE task_id = ?1 AND deleted_at IS NULL ORDER BY position",
            )?
            .query_map([id], |r| Ok((r.get::<_, i64>(0)? != 0, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        if &current != items {
            tx.execute("DELETE FROM task_checklist_items WHERE task_id = ?1", [id])?;
            let mut last: Option<String> = None;
            for (done, text) in items.iter().take(MAX_CHECKLIST_ITEMS) {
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
    Ok(id)
}

/// Apply one server task. `remote_wins` is set when the caller already
/// decided the conflict in the server's favour.
fn apply_pulled(
    conn: &mut Connection,
    project_id: i64,
    remote: &RemoteTask,
    now: i64,
    remote_wins: bool,
) -> Result<Applied> {
    let tx = conn.transaction()?;
    #[allow(clippy::type_complexity)]
    let local: Option<(i64, String, i64, Option<i64>, Option<String>)> = tx
        .query_row(
            "SELECT id, sync_state, updated_at, deleted_at, etag FROM tasks
             WHERE project_id = ?1 AND remote_id = ?2",
            params![project_id, remote.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let applied = match local {
        None => {
            write_task(&tx, None, project_id, remote, now)?;
            Applied::Created
        }
        Some((id, state, updated_at, deleted_at, etag)) => {
            let dirty = state == "dirty";
            if !dirty && remote.etag.is_some() && etag == remote.etag && !remote_wins {
                Applied::Skipped
            } else {
                let winner = if dirty && !remote_wins {
                    vtodo::resolve(Some(updated_at), deleted_at, remote.updated_at, false)
                } else {
                    Winner::Remote
                };
                match winner {
                    Winner::Remote => {
                        write_task(&tx, Some(id), project_id, remote, now)?;
                        Applied::Updated
                    }
                    Winner::Local => {
                        // Only take the new etag, so our next push is not refused.
                        tx.execute(
                            "UPDATE tasks SET etag = ?2 WHERE id = ?1",
                            params![id, remote.etag],
                        )?;
                        Applied::KeptLocal
                    }
                }
            }
        }
    };
    tx.commit()?;
    Ok(applied)
}

/// A task that is gone from the server.
fn apply_removed(
    conn: &mut Connection,
    project_id: i64,
    remote_id: &str,
    last_synced_at: Option<i64>,
    now: i64,
) -> Result<Applied> {
    let tx = conn.transaction()?;
    let local: Option<(i64, String, i64, Option<i64>)> = tx
        .query_row(
            "SELECT id, sync_state, updated_at, deleted_at FROM tasks
             WHERE project_id = ?1 AND remote_id = ?2",
            params![project_id, remote_id],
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
                "UPDATE tasks SET remote_id = NULL, etag = NULL WHERE id = ?1",
                [id],
            )?;
            Applied::KeptLocal
        }
        Winner::Remote => {
            if deleted_at.is_none() {
                tx.execute(
                    "UPDATE tasks SET deleted_at = ?2, updated_at = ?2, sync_state = 'synced',
                        remote_id = NULL, etag = NULL WHERE id = ?1",
                    params![id, now],
                )?;
            } else {
                tx.execute(
                    "UPDATE tasks SET sync_state = 'synced', remote_id = NULL, etag = NULL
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
    api: &dyn RemoteTasks,
    state: &RemoteSyncState,
    project_id: i64,
    report: &mut RemoteSyncReport,
) -> Result<()> {
    let pulled = api
        .pull(&state.list_id, state.delta_token.as_deref())
        .await?;
    let (state_id, last_synced_at) = (state.id, state.last_synced_at);
    let counts = db
        .write(move |conn| {
            let now = now_ms();
            let mut counts = RemoteSyncReport::default();
            let mut seen: HashSet<String> = HashSet::new();
            for remote in &pulled.tasks {
                seen.insert(remote.id.clone());
                let applied = if remote.removed {
                    apply_removed(conn, project_id, &remote.id, last_synced_at, now)?
                } else {
                    apply_pulled(conn, project_id, remote, now, false)?
                };
                match (applied, remote.removed) {
                    (Applied::Created, _) => counts.pulled_new += 1,
                    (Applied::Updated, true) => counts.pulled_removed += 1,
                    (Applied::Updated, false) => counts.pulled_updated += 1,
                    (Applied::KeptLocal, _) => counts.kept_local += 1,
                    (Applied::Skipped, _) => {}
                }
            }
            if pulled.full {
                let held: Vec<String> = conn
                    .prepare(
                        "SELECT remote_id FROM tasks WHERE project_id = ?1 AND remote_id IS NOT NULL",
                    )?
                    .query_map([project_id], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                for remote_id in held.into_iter().filter(|id| !seen.contains(id)) {
                    match apply_removed(conn, project_id, &remote_id, last_synced_at, now)? {
                        Applied::Updated => counts.pulled_removed += 1,
                        Applied::KeptLocal => counts.kept_local += 1,
                        _ => {}
                    }
                }
            }
            conn.execute(
                "UPDATE task_remote_sync SET delta_token = ?2, last_synced_at = ?3 WHERE id = ?1",
                params![state_id, pulled.token, now],
            )?;
            Ok(counts)
        })
        .await?;
    report.pulled_new += counts.pulled_new;
    report.pulled_updated += counts.pulled_updated;
    report.pulled_removed += counts.pulled_removed;
    report.kept_local += counts.kept_local;
    Ok(())
}

// ---------------------------------------------------------------- push ----

struct PushRow {
    id: i64,
    title: String,
    description: String,
    due_at: Option<i64>,
    priority: i64,
    completed_at: Option<i64>,
    updated_at: i64,
    deleted_at: Option<i64>,
    remote_id: Option<String>,
    etag: Option<String>,
    column: ColumnKind,
    checklist: Vec<(bool, String)>,
}

impl PushRow {
    fn remote(&self) -> RemoteTask {
        let done = self.column == ColumnKind::Done || self.completed_at.is_some();
        RemoteTask {
            id: self.remote_id.clone().unwrap_or_default(),
            etag: self.etag.clone(),
            title: self.title.chars().take(MAX_TITLE_CHARS).collect(),
            notes: self.description.clone(),
            status: if done {
                RemoteStatus::Completed
            } else if self.column == ColumnKind::Next {
                RemoteStatus::InProgress
            } else {
                RemoteStatus::NotStarted
            },
            due: self.due_at,
            completed_at: done.then(|| self.completed_at.unwrap_or(self.updated_at)),
            importance: Some(Importance::of_priority(self.priority)),
            updated_at: Some(self.updated_at),
            checklist: Some(
                self.checklist
                    .iter()
                    .take(MAX_CHECKLIST_ITEMS)
                    .cloned()
                    .collect(),
            ),
            removed: false,
        }
    }
}

fn dirty_rows(conn: &Connection, project_id: i64) -> Result<Vec<PushRow>> {
    let mut stmt = conn.prepare(
        "SELECT t.id, t.title, t.description, t.due_at, t.priority, t.completed_at,
                t.updated_at, t.deleted_at, t.remote_id, t.etag, c.kind
         FROM tasks t JOIN task_columns c ON c.id = t.column_id
         WHERE t.project_id = ?1 AND t.sync_state = 'dirty'
         ORDER BY t.updated_at LIMIT ?2",
    )?;
    let mut rows = stmt
        .query_map(params![project_id, MAX_PUSH_PER_CYCLE], |r| {
            let kind: String = r.get(10)?;
            Ok(PushRow {
                id: r.get(0)?,
                title: r.get(1)?,
                description: r.get(2)?,
                due_at: r.get(3)?,
                priority: r.get(4)?,
                completed_at: r.get(5)?,
                updated_at: r.get(6)?,
                deleted_at: r.get(7)?,
                remote_id: r.get(8)?,
                etag: r.get(9)?,
                column: ColumnKind::parse(&kind).unwrap_or(ColumnKind::Custom),
                checklist: Vec::new(),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for row in &mut rows {
        row.checklist = conn
            .prepare(
                "SELECT done, text FROM task_checklist_items
                 WHERE task_id = ?1 AND deleted_at IS NULL ORDER BY position",
            )?
            .query_map([row.id], |r| Ok((r.get::<_, i64>(0)? != 0, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
    }
    Ok(rows)
}

enum Pushed {
    Sent,
    Deleted,
    Nothing,
    TookRemote,
}

async fn push_all(
    db: &Db,
    api: &dyn RemoteTasks,
    state: &RemoteSyncState,
    project_id: i64,
    report: &mut RemoteSyncReport,
) -> Result<()> {
    let rows = db.read(move |conn| dirty_rows(conn, project_id)).await?;
    for row in rows {
        match push_row(db, api, state, project_id, &row).await {
            Ok(Pushed::Sent) => report.pushed += 1,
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

/// Keep what the server answered; the task stays dirty when it was edited
/// while the request was on the way.
async fn store_sent(db: &Db, row: &PushRow, sent: &RemoteTask) -> Result<()> {
    let (id, updated) = (row.id, row.updated_at);
    let (remote_id, etag) = (sent.id.clone(), sent.etag.clone());
    db.write(move |conn| {
        conn.execute(
            "UPDATE tasks SET
                sync_state = CASE WHEN updated_at = ?2 THEN 'synced' ELSE 'dirty' END,
                remote_id = ?3, etag = ?4
             WHERE id = ?1",
            params![id, updated, remote_id, etag],
        )?;
        Ok(())
    })
    .await
}

async fn mark_gone(db: &Db, row: &PushRow) -> Result<()> {
    let (id, updated) = (row.id, row.updated_at);
    db.write(move |conn| {
        conn.execute(
            "UPDATE tasks SET sync_state = 'synced', remote_id = NULL, etag = NULL
             WHERE id = ?1 AND updated_at = ?2",
            params![id, updated],
        )?;
        Ok(())
    })
    .await
}

async fn push_row(
    db: &Db,
    api: &dyn RemoteTasks,
    state: &RemoteSyncState,
    project_id: i64,
    row: &PushRow,
) -> Result<Pushed> {
    let list = state.list_id.as_str();
    if row.deleted_at.is_some() {
        let Some(id) = row.remote_id.as_deref() else {
            // Never sent: nothing to delete on the server.
            mark_gone(db, row).await?;
            return Ok(Pushed::Nothing);
        };
        api.delete(list, id).await?;
        mark_gone(db, row).await?;
        return Ok(Pushed::Deleted);
    }
    let task = row.remote();
    let Some(id) = row.remote_id.as_deref() else {
        let sent = api.create(list, &task).await?;
        store_sent(db, row, &sent).await?;
        return Ok(Pushed::Sent);
    };
    match api.update(list, id, row.etag.as_deref(), &task).await? {
        Update::Done(sent) => {
            store_sent(db, row, &sent).await?;
            Ok(Pushed::Sent)
        }
        Update::Gone => {
            // Deleted on the server while we edited: our edit keeps the task.
            let sent = api.create(list, &task).await?;
            store_sent(db, row, &sent).await?;
            Ok(Pushed::Sent)
        }
        Update::Conflict => settle_conflict(db, api, list, project_id, row, id, &task).await,
    }
}

/// The server's copy changed since we read it: the copy changed last wins.
async fn settle_conflict(
    db: &Db,
    api: &dyn RemoteTasks,
    list: &str,
    project_id: i64,
    row: &PushRow,
    id: &str,
    task: &RemoteTask,
) -> Result<Pushed> {
    let Some(remote) = api.get(list, id).await? else {
        let sent = api.create(list, task).await?;
        store_sent(db, row, &sent).await?;
        return Ok(Pushed::Sent);
    };
    match vtodo::resolve(Some(row.updated_at), None, remote.updated_at, false) {
        Winner::Remote => {
            db.write(move |conn| {
                apply_pulled(conn, project_id, &remote, now_ms(), true).map(|_| ())
            })
            .await?;
            Ok(Pushed::TookRemote)
        }
        Winner::Local => match api.update(list, id, remote.etag.as_deref(), task).await? {
            Update::Done(sent) => {
                store_sent(db, row, &sent).await?;
                Ok(Pushed::Sent)
            }
            Update::Gone => {
                let sent = api.create(list, task).await?;
                store_sent(db, row, &sent).await?;
                Ok(Pushed::Sent)
            }
            Update::Conflict => Err(err(
                "the task changed again on the server; trying again later",
            )),
        },
    }
}

// ---------------------------------------------------------------- cycle ----

/// One sync of one list. Per-task failures are kept in the report (and in
/// `last_error`); an error is returned for what stops the whole list.
pub async fn sync_list(
    db: &Db,
    bus: &EventBus,
    api: &dyn RemoteTasks,
    state_id: i64,
) -> Result<RemoteSyncReport> {
    let state = db
        .read(move |conn| get_state(conn, state_id))
        .await?
        .filter(|state| state.enabled);
    let Some(state) = state else {
        return Ok(RemoteSyncReport::default());
    };
    let Some(project_id) = state.project_id else {
        return Ok(RemoteSyncReport::default());
    };
    if !db.read(move |conn| project_alive(conn, project_id)).await? {
        let message = "the project of this task list was deleted; choose the list again".to_owned();
        store_error(db, state_id, Some(message.clone())).await?;
        return Err(err(message));
    }
    let mut report = RemoteSyncReport::default();
    let result = async {
        pull(db, api, &state, project_id, &mut report).await?;
        push_all(db, api, &state, project_id, &mut report).await?;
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
    store_error(db, state_id, error).await?;
    if report.local_changed() {
        bus.emit(CoreEvent::TasksChanged);
    }
    result.map(|()| report)
}

/// One sync of every enabled list of an account; an error that stops a list is
/// returned after the others were tried (the first one wins).
pub async fn sync_account_lists(
    db: &Db,
    bus: &EventBus,
    api: &dyn RemoteTasks,
    account_id: i64,
) -> Result<RemoteSyncReport> {
    let states = db
        .read(move |conn| get_states(conn, account_id))
        .await?
        .into_iter()
        .filter(|state| state.enabled)
        .collect::<Vec<_>>();
    let mut total = RemoteSyncReport::default();
    let mut first_error: Option<CoreError> = None;
    for state in states {
        match sync_list(db, bus, api, state.id).await {
            Ok(report) => {
                total.pushed += report.pushed;
                total.deleted_remote += report.deleted_remote;
                total.pulled_new += report.pulled_new;
                total.pulled_updated += report.pulled_updated;
                total.pulled_removed += report.pulled_removed;
                total.kept_local += report.kept_local;
                total.failures.extend(report.failures);
            }
            Err(error) => {
                let fatal = is_fatal(&error);
                first_error.get_or_insert(error);
                if fatal {
                    break;
                }
            }
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(total),
    }
}

/// Keep a failure that happened before any list could be tried (no sign-in,
/// no permission yet) where the settings show it.
pub async fn store_account_error(db: &Db, account_id: i64, error: String) -> Result<()> {
    db.write(move |conn| {
        conn.execute(
            "UPDATE task_remote_sync SET last_error = ?2 WHERE account_id = ?1 AND enabled = 1",
            params![account_id, error],
        )?;
        Ok(())
    })
    .await
}

async fn store_error(db: &Db, state_id: i64, error: Option<String>) -> Result<()> {
    // A "(Sync status 7)" gets its meaning in words (ActiveSync texts).
    let error = error.map(|text| crate::activesync::errors::explain_status(&text));
    db.write(move |conn| {
        conn.execute(
            "UPDATE task_remote_sync SET last_error = ?2 WHERE id = ?1",
            params![state_id, error],
        )?;
        Ok(())
    })
    .await
}

#[cfg(test)]
mod tests;
