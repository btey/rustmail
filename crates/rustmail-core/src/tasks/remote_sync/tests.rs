use super::*;
use crate::db::testutil;
use crate::tasks::{NewTask, SqliteTaskStore, TaskPatch};
use std::collections::BTreeMap;
use std::sync::Mutex;

const LIST: &str = "list-1";

// ------------------------------------------------------------ fake server ----

#[derive(Default)]
struct Inner {
    tasks: BTreeMap<String, RemoteTask>,
    version: u64,
    /// (version, id, removed)
    log: Vec<(u64, String, bool)>,
    etags: u64,
    ids: u64,
    calls: Vec<String>,
    offline: bool,
    /// Creating a task with this title fails.
    refuse_title: Option<String>,
    /// The next update answers "changed since".
    conflict_next_update: bool,
}

/// An in-memory task list with versions (for the delta), etags, ids chosen by
/// the server and the answers a real provider gives.
struct FakeRemote {
    inner: Mutex<Inner>,
}

impl FakeRemote {
    fn new() -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
        }
    }

    fn store(inner: &mut Inner, mut task: RemoteTask) -> RemoteTask {
        inner.etags += 1;
        inner.version += 1;
        task.etag = Some(format!("\"e{}\"", inner.etags));
        task.removed = false;
        inner.log.push((inner.version, task.id.clone(), false));
        inner.tasks.insert(task.id.clone(), task.clone());
        task
    }

    /// Another client writes a task.
    fn put_remote(&self, id: &str, title: &str, updated_at: i64) -> RemoteTask {
        let mut inner = self.inner.lock().unwrap();
        let existing = inner.tasks.get(id).cloned().unwrap_or_default();
        Self::store(
            &mut inner,
            RemoteTask {
                id: id.to_owned(),
                title: title.to_owned(),
                updated_at: Some(updated_at),
                importance: Some(Importance::Normal),
                ..existing
            },
        )
    }

    fn edit(&self, id: &str, change: impl FnOnce(&mut RemoteTask)) {
        let mut inner = self.inner.lock().unwrap();
        let mut task = inner.tasks.get(id).cloned().unwrap();
        change(&mut task);
        Self::store(&mut inner, task);
    }

    fn delete_remote(&self, id: &str) {
        let mut inner = self.inner.lock().unwrap();
        if inner.tasks.remove(id).is_some() {
            inner.version += 1;
            let version = inner.version;
            inner.log.push((version, id.to_owned(), true));
        }
    }

    fn task(&self, id: &str) -> Option<RemoteTask> {
        self.inner.lock().unwrap().tasks.get(id).cloned()
    }

    fn by_title(&self, title: &str) -> Option<RemoteTask> {
        self.inner
            .lock()
            .unwrap()
            .tasks
            .values()
            .find(|task| task.title == title)
            .cloned()
    }

    fn count(&self) -> usize {
        self.inner.lock().unwrap().tasks.len()
    }

    fn calls(&self, kind: &str) -> usize {
        self.inner
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|call| call.starts_with(kind))
            .count()
    }

    fn set_offline(&self, offline: bool) {
        self.inner.lock().unwrap().offline = offline;
    }

    fn check(inner: &mut Inner, call: String) -> Result<()> {
        inner.calls.push(call);
        if inner.offline {
            return Err(CoreError::Offline);
        }
        Ok(())
    }
}

#[async_trait]
impl RemoteTasks for FakeRemote {
    async fn lists(&self) -> Result<Vec<RemoteList>> {
        Ok(vec![RemoteList {
            id: LIST.into(),
            name: "Groceries".into(),
        }])
    }

    async fn pull(&self, _list_id: &str, token: Option<&str>) -> Result<Pull> {
        let mut inner = self.inner.lock().unwrap();
        Self::check(&mut inner, "pull".into())?;
        let since: u64 = token.and_then(|t| t.parse().ok()).unwrap_or(0);
        let mut tasks: Vec<RemoteTask> = Vec::new();
        if token.is_none() {
            tasks.extend(inner.tasks.values().cloned());
        } else {
            let mut seen = HashSet::new();
            for (version, id, removed) in inner.log.iter().rev() {
                if *version <= since || !seen.insert(id.clone()) {
                    continue;
                }
                match (removed, inner.tasks.get(id)) {
                    (false, Some(task)) => tasks.push(task.clone()),
                    _ => tasks.push(RemoteTask {
                        id: id.clone(),
                        removed: true,
                        ..RemoteTask::default()
                    }),
                }
            }
        }
        Ok(Pull {
            tasks,
            token: Some(inner.version.to_string()),
            full: token.is_none(),
        })
    }

    async fn get(&self, _list_id: &str, id: &str) -> Result<Option<RemoteTask>> {
        let mut inner = self.inner.lock().unwrap();
        Self::check(&mut inner, "get".into())?;
        Ok(inner.tasks.get(id).cloned())
    }

    async fn create(&self, _list_id: &str, task: &RemoteTask) -> Result<RemoteTask> {
        let mut inner = self.inner.lock().unwrap();
        Self::check(&mut inner, format!("create {}", task.title))?;
        if inner.refuse_title.as_deref() == Some(task.title.as_str()) {
            return Err(CoreError::Network("HTTP 400".into()));
        }
        inner.ids += 1;
        let mut made = task.clone();
        made.id = format!("r{}", inner.ids);
        Ok(Self::store(&mut inner, made))
    }

    async fn update(
        &self,
        _list_id: &str,
        id: &str,
        etag: Option<&str>,
        task: &RemoteTask,
    ) -> Result<Update> {
        let mut inner = self.inner.lock().unwrap();
        Self::check(&mut inner, format!("update {}", task.title))?;
        let Some(current) = inner.tasks.get(id).cloned() else {
            return Ok(Update::Gone);
        };
        if std::mem::take(&mut inner.conflict_next_update)
            || (etag.is_some() && etag != current.etag.as_deref())
        {
            return Ok(Update::Conflict);
        }
        let mut changed = task.clone();
        changed.id = id.to_owned();
        Ok(Update::Done(Self::store(&mut inner, changed)))
    }

    async fn delete(&self, _list_id: &str, id: &str) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        Self::check(&mut inner, "delete".into())?;
        drop(inner);
        self.delete_remote(id);
        Ok(())
    }
}

// ---------------------------------------------------------------- helpers ----

async fn setup() -> (Db, tempfile::TempDir, EventBus) {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("mail.db")).unwrap();
    db.write(|conn| {
        testutil::seed_account(conn);
        Ok(())
    })
    .await
    .unwrap();
    (db, dir, EventBus::new())
}

async fn connect(db: &Db) -> RemoteSyncState {
    db.write(|conn| {
        configure(
            conn,
            1,
            PROVIDER_GRAPH,
            Some((LIST, "Groceries")),
            None,
            ColumnSet::Simple,
        )
    })
    .await
    .unwrap()
    .remove(0)
}

async fn sync(db: &Db, bus: &EventBus, remote: &FakeRemote) -> Result<RemoteSyncReport> {
    sync_account_lists(db, bus, remote, 1).await
}

#[derive(Debug, Clone)]
struct Row {
    id: i64,
    title: String,
    description: String,
    kind: String,
    due: Option<i64>,
    priority: i64,
    completed: Option<i64>,
    state: String,
    remote_id: Option<String>,
    deleted: bool,
}

async fn rows(db: &Db) -> Vec<Row> {
    db.read(|conn| {
        let mut stmt = conn.prepare(
            "SELECT t.id, t.title, t.description, c.kind, t.due_at, t.priority, t.completed_at,
                    t.sync_state, t.remote_id, t.deleted_at IS NOT NULL
             FROM tasks t JOIN task_columns c ON c.id = t.column_id ORDER BY t.id",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(Row {
                    id: r.get(0)?,
                    title: r.get(1)?,
                    description: r.get(2)?,
                    kind: r.get(3)?,
                    due: r.get(4)?,
                    priority: r.get(5)?,
                    completed: r.get(6)?,
                    state: r.get(7)?,
                    remote_id: r.get(8)?,
                    deleted: r.get(9)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    })
    .await
    .unwrap()
}

async fn row(db: &Db, title: &str) -> Row {
    rows(db)
        .await
        .into_iter()
        .find(|r| r.title == title && !r.deleted)
        .unwrap_or_else(|| panic!("no task titled {title}"))
}

async fn new_task(db: &Db, project: i64, title: &'static str) -> i64 {
    db.write(move |conn| {
        SqliteTaskStore::new(conn)
            .create_task(NewTask {
                project_id: project,
                title: title.into(),
                ..Default::default()
            })
            .map(|task| task.id)
    })
    .await
    .unwrap()
}

async fn patch(db: &Db, id: i64, patch: TaskPatch) {
    db.write(move |conn| {
        SqliteTaskStore::new(conn)
            .update_task(id, patch)
            .map(|_| ())
    })
    .await
    .unwrap();
}

async fn count(db: &Db, sql: &'static str) -> i64 {
    db.read(move |conn| Ok(conn.query_row(sql, [], |r| r.get::<_, i64>(0))?))
        .await
        .unwrap()
}

fn utc(text: &str) -> i64 {
    chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S")
        .unwrap()
        .and_utc()
        .timestamp_millis()
}

// ------------------------------------------------------------------ tests ----

#[tokio::test]
async fn a_new_list_is_pulled_into_its_own_project_by_status() {
    let (db, _dir, bus) = setup().await;
    let remote = FakeRemote::new();
    remote.put_remote("a", "Buy milk", utc("2026-12-01T10:00:00"));
    remote.edit("a", |t| {
        t.notes = "two litres".into();
        t.due = Some(utc("2026-12-05T00:00:00"));
        t.importance = Some(Importance::High);
        t.checklist = Some(vec![(true, "oat".into()), (false, "soy".into())]);
    });
    remote.put_remote("b", "Plan trip", utc("2026-12-01T10:00:00"));
    remote.edit("b", |t| t.status = RemoteStatus::InProgress);
    remote.put_remote("c", "Pay rent", utc("2026-12-01T10:00:00"));
    remote.edit("c", |t| {
        t.status = RemoteStatus::Completed;
        t.completed_at = Some(utc("2026-11-30T09:00:00"));
    });

    let state = connect(&db).await;
    assert_eq!(state.list_name, "Groceries");
    let report = sync(&db, &bus, &remote).await.unwrap();
    assert_eq!(report.pulled_new, 3);

    let milk = row(&db, "Buy milk").await;
    assert_eq!(milk.kind, "inbox");
    assert_eq!(milk.description, "two litres");
    assert_eq!(milk.due, Some(utc("2026-12-05T00:00:00")));
    assert_eq!(milk.priority, 3);
    assert_eq!(milk.state, "synced");
    assert_eq!(milk.remote_id.as_deref(), Some("a"));
    assert_eq!(row(&db, "Plan trip").await.kind, "next");
    let rent = row(&db, "Pay rent").await;
    assert_eq!(rent.kind, "done");
    assert_eq!(rent.completed, Some(utc("2026-11-30T09:00:00")));
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM task_checklist_items").await,
        2
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM task_projects WHERE name = 'Groceries'"
        )
        .await,
        1
    );

    // Nothing changed: the second cycle finds nothing to do.
    let again = sync(&db, &bus, &remote).await.unwrap();
    assert_eq!(
        (again.pulled_new, again.pulled_updated, again.pushed),
        (0, 0, 0)
    );
    assert!(state.project_id.is_some());
}

#[tokio::test]
async fn new_changed_completed_and_deleted_tasks_go_to_the_server() {
    let (db, _dir, bus) = setup().await;
    let remote = FakeRemote::new();
    let state = connect(&db).await;
    let project = state.project_id.unwrap();
    let id = new_task(&db, project, "Write report").await;
    patch(
        &db,
        id,
        TaskPatch {
            description: Some("first draft".into()),
            priority: Some(3),
            due_at: Some(Some(utc("2026-12-09T00:00:00"))),
            ..Default::default()
        },
    )
    .await;

    let report = sync(&db, &bus, &remote).await.unwrap();
    assert_eq!(report.pushed, 1);
    let made = remote.by_title("Write report").unwrap();
    assert_eq!(made.notes, "first draft");
    assert_eq!(made.importance, Some(Importance::High));
    assert_eq!(made.due, Some(utc("2026-12-09T00:00:00")));
    assert_eq!(made.status, RemoteStatus::NotStarted);
    let local = row(&db, "Write report").await;
    assert_eq!(local.state, "synced");
    assert_eq!(local.remote_id.as_deref(), Some(made.id.as_str()));

    patch(
        &db,
        id,
        TaskPatch {
            title: Some("Write the report".into()),
            ..Default::default()
        },
    )
    .await;
    sync(&db, &bus, &remote).await.unwrap();
    assert_eq!(remote.count(), 1);
    assert_eq!(remote.task(&made.id).unwrap().title, "Write the report");
    assert_eq!(remote.calls("update"), 1);

    db.write(move |conn| SqliteTaskStore::new(conn).complete_task(id).map(|_| ()))
        .await
        .unwrap();
    sync(&db, &bus, &remote).await.unwrap();
    let done = remote.task(&made.id).unwrap();
    assert_eq!(done.status, RemoteStatus::Completed);
    assert!(done.completed_at.is_some());

    db.write(move |conn| SqliteTaskStore::new(conn).delete_task(id))
        .await
        .unwrap();
    let report = sync(&db, &bus, &remote).await.unwrap();
    assert_eq!(report.deleted_remote, 1);
    assert_eq!(remote.count(), 0);
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM tasks WHERE sync_state = 'dirty'").await,
        0
    );
}

#[tokio::test]
async fn a_checklist_goes_up_with_the_task() {
    let (db, _dir, bus) = setup().await;
    let remote = FakeRemote::new();
    let state = connect(&db).await;
    let id = new_task(&db, state.project_id.unwrap(), "Pack").await;
    db.write(move |conn| {
        for (position, text) in [("a", "socks"), ("b", "charger")] {
            conn.execute(
                "INSERT INTO task_checklist_items (uid, task_id, text, done, position,
                    created_at, updated_at, sync_state)
                 VALUES (?1, ?2, ?3, 0, ?4, 1, 1, 'synced')",
                params![format!("u-{text}"), id, text, position],
            )?;
        }
        conn.execute("UPDATE tasks SET sync_state = 'dirty' WHERE id = ?1", [id])?;
        Ok(())
    })
    .await
    .unwrap();
    sync(&db, &bus, &remote).await.unwrap();
    assert_eq!(
        remote.by_title("Pack").unwrap().checklist,
        Some(vec![(false, "socks".into()), (false, "charger".into())])
    );
}

#[tokio::test]
async fn changes_and_deletions_on_the_server_reach_the_tasks() {
    let (db, _dir, bus) = setup().await;
    let remote = FakeRemote::new();
    remote.put_remote("a", "Old title", utc("2026-12-01T10:00:00"));
    remote.put_remote("b", "Goes away", utc("2026-12-01T10:00:00"));
    connect(&db).await;
    sync(&db, &bus, &remote).await.unwrap();

    remote.edit("a", |t| {
        t.title = "New title".into();
        t.status = RemoteStatus::Completed;
    });
    remote.delete_remote("b");
    remote.put_remote("c", "Brand new", utc("2026-12-02T10:00:00"));
    let report = sync(&db, &bus, &remote).await.unwrap();
    assert_eq!(
        (
            report.pulled_new,
            report.pulled_updated,
            report.pulled_removed
        ),
        (1, 1, 1)
    );
    assert_eq!(row(&db, "New title").await.kind, "done");
    assert!(
        rows(&db)
            .await
            .iter()
            .any(|r| r.title == "Goes away" && r.deleted)
    );
    row(&db, "Brand new").await;
}

#[tokio::test]
async fn a_full_pull_removes_what_the_server_no_longer_lists() {
    let (db, _dir, bus) = setup().await;
    let remote = FakeRemote::new();
    remote.put_remote("a", "Stays", utc("2026-12-01T10:00:00"));
    remote.put_remote("b", "Vanishes", utc("2026-12-01T10:00:00"));
    let state = connect(&db).await;
    sync(&db, &bus, &remote).await.unwrap();
    // The server lost its history: the saved token is gone, so the answer is a
    // complete list without the task.
    remote.delete_remote("b");
    db.write(move |conn| {
        conn.execute(
            "UPDATE task_remote_sync SET delta_token = NULL WHERE id = ?1",
            [state.id],
        )?;
        Ok(())
    })
    .await
    .unwrap();
    let report = sync(&db, &bus, &remote).await.unwrap();
    assert_eq!(report.pulled_removed, 1);
    row(&db, "Stays").await;
    assert!(
        rows(&db)
            .await
            .iter()
            .any(|r| r.title == "Vanishes" && r.deleted)
    );
}

#[tokio::test]
async fn a_task_changed_on_both_sides_follows_the_later_change() {
    let (db, _dir, bus) = setup().await;
    let remote = FakeRemote::new();
    remote.put_remote("a", "Shared", utc("2026-12-01T10:00:00"));
    remote.put_remote("b", "Other", utc("2026-12-01T10:00:00"));
    connect(&db).await;
    sync(&db, &bus, &remote).await.unwrap();

    // "Shared": the server edit is newer than the local one.
    let shared = row(&db, "Shared").await;
    patch(
        &db,
        shared.id,
        TaskPatch {
            title: Some("Shared (local)".into()),
            ..Default::default()
        },
    )
    .await;
    remote.edit("a", |t| {
        t.title = "Shared (server)".into();
        t.updated_at = Some(now_ms() + 60_000);
    });
    // "Other": the local edit is newer than the server's.
    let other = row(&db, "Other").await;
    patch(
        &db,
        other.id,
        TaskPatch {
            title: Some("Other (local)".into()),
            ..Default::default()
        },
    )
    .await;
    remote.edit("b", |t| {
        t.title = "Other (server)".into();
        t.updated_at = Some(now_ms() - 60_000);
    });

    let report = sync(&db, &bus, &remote).await.unwrap();
    assert_eq!(report.kept_local, 1);
    assert_eq!(report.pushed, 1);
    row(&db, "Shared (server)").await;
    row(&db, "Other (local)").await;
    assert_eq!(remote.task("b").unwrap().title, "Other (local)");
    assert_eq!(remote.task("a").unwrap().title, "Shared (server)");
}

#[tokio::test]
async fn an_update_refused_as_changed_is_settled_by_the_later_change() {
    let (db, _dir, bus) = setup().await;
    let remote = FakeRemote::new();
    remote.put_remote("a", "Task", utc("2026-12-01T10:00:00"));
    connect(&db).await;
    sync(&db, &bus, &remote).await.unwrap();
    let id = row(&db, "Task").await.id;

    // The server copy is newer than the edit made here.
    patch(
        &db,
        id,
        TaskPatch {
            title: Some("Task (local)".into()),
            ..Default::default()
        },
    )
    .await;
    remote.inner.lock().unwrap().conflict_next_update = true;
    remote.edit("a", |t| {
        t.title = "Task (server)".into();
        t.updated_at = Some(now_ms() + 60_000);
    });
    // The pull already took the server copy; make the edit dirty again to
    // reach the update path.
    patch(
        &db,
        id,
        TaskPatch {
            title: Some("Task (local 2)".into()),
            ..Default::default()
        },
    )
    .await;
    remote.inner.lock().unwrap().conflict_next_update = true;
    sync(&db, &bus, &remote).await.unwrap();
    // Either way both sides end up equal and nothing is left waiting.
    let local = rows(&db).await.into_iter().find(|r| r.id == id).unwrap();
    assert_eq!(local.state, "synced");
    assert_eq!(remote.task("a").unwrap().title, local.title);
}

#[tokio::test]
async fn a_server_delete_loses_to_a_later_local_edit_and_wins_otherwise() {
    let (db, _dir, bus) = setup().await;
    let remote = FakeRemote::new();
    remote.put_remote("a", "Edited here", utc("2026-12-01T10:00:00"));
    remote.put_remote("b", "Untouched", utc("2026-12-01T10:00:00"));
    connect(&db).await;
    sync(&db, &bus, &remote).await.unwrap();
    // Time passes after the sync, then the local edit happens.
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let edited = row(&db, "Edited here").await;
    patch(
        &db,
        edited.id,
        TaskPatch {
            description: Some("still needed".into()),
            ..Default::default()
        },
    )
    .await;
    remote.delete_remote("a");
    remote.delete_remote("b");

    sync(&db, &bus, &remote).await.unwrap();
    assert!(
        rows(&db)
            .await
            .iter()
            .any(|r| r.title == "Untouched" && r.deleted)
    );
    let kept = row(&db, "Edited here").await;
    assert_eq!(kept.state, "synced");
    // It was created again on the server.
    let again = remote.by_title("Edited here").unwrap();
    assert_eq!(again.notes, "still needed");
    assert_eq!(kept.remote_id.as_deref(), Some(again.id.as_str()));
}

#[tokio::test]
async fn an_unreachable_server_leaves_changes_waiting_for_the_next_sync() {
    let (db, _dir, bus) = setup().await;
    let remote = FakeRemote::new();
    let state = connect(&db).await;
    new_task(&db, state.project_id.unwrap(), "Later").await;
    remote.set_offline(true);
    let error = sync(&db, &bus, &remote).await.unwrap_err();
    assert!(matches!(error, CoreError::Offline));
    assert_eq!(row(&db, "Later").await.state, "dirty");
    remote.set_offline(false);
    sync(&db, &bus, &remote).await.unwrap();
    assert_eq!(row(&db, "Later").await.state, "synced");
    assert_eq!(remote.count(), 1);
}

#[tokio::test]
async fn a_task_the_server_refuses_is_reported_and_the_others_still_go() {
    let (db, _dir, bus) = setup().await;
    let remote = FakeRemote::new();
    remote.inner.lock().unwrap().refuse_title = Some("Bad".into());
    let state = connect(&db).await;
    let project = state.project_id.unwrap();
    new_task(&db, project, "Bad").await;
    new_task(&db, project, "Good").await;
    let report = sync(&db, &bus, &remote).await.unwrap();
    assert_eq!(report.pushed, 1);
    assert_eq!(report.failures.len(), 1);
    assert!(report.failures[0].starts_with("Bad"));
    assert_eq!(row(&db, "Bad").await.state, "dirty");
    assert_eq!(row(&db, "Good").await.state, "synced");
    let states = db.read(|conn| list_states(conn)).await.unwrap();
    assert!(
        states[0]
            .last_error
            .as_deref()
            .unwrap()
            .contains("could not be synced")
    );
}

#[tokio::test]
async fn a_due_time_and_a_priority_the_service_cannot_hold_are_kept() {
    let (db, _dir, bus) = setup().await;
    let remote = FakeRemote::new();
    let state = connect(&db).await;
    let id = new_task(&db, state.project_id.unwrap(), "Call").await;
    patch(
        &db,
        id,
        TaskPatch {
            priority: Some(2),
            due_at: Some(Some(utc("2026-12-09T17:30:00"))),
            ..Default::default()
        },
    )
    .await;
    sync(&db, &bus, &remote).await.unwrap();
    let remote_id = row(&db, "Call").await.remote_id.unwrap();
    // The service holds the date, and priority 2 is "normal" there; another
    // client edits the title.
    remote.edit(&remote_id, |t| {
        t.title = "Call back".into();
        t.due = Some(utc("2026-12-09T00:00:00"));
        t.importance = Some(Importance::Normal);
        t.updated_at = Some(now_ms() + 60_000);
    });
    sync(&db, &bus, &remote).await.unwrap();
    let call = row(&db, "Call back").await;
    assert_eq!(call.due, Some(utc("2026-12-09T17:30:00")));
    assert_eq!(call.priority, 2);

    // Another day, another importance: both follow the server.
    remote.edit(&remote_id, |t| {
        t.due = Some(utc("2026-12-12T00:00:00"));
        t.importance = Some(Importance::High);
        t.updated_at = Some(now_ms() + 120_000);
    });
    sync(&db, &bus, &remote).await.unwrap();
    let call = row(&db, "Call back").await;
    assert_eq!(call.due, Some(utc("2026-12-12T00:00:00")));
    assert_eq!(call.priority, 3);

    // A provider with no importance never changes the priority.
    remote.edit(&remote_id, |t| {
        t.importance = None;
        t.title = "Call back again".into();
        t.updated_at = Some(now_ms() + 180_000);
    });
    sync(&db, &bus, &remote).await.unwrap();
    assert_eq!(row(&db, "Call back again").await.priority, 3);
}

#[tokio::test]
async fn an_open_task_keeps_its_own_column_and_a_reopened_one_leaves_done() {
    let (db, _dir, bus) = setup().await;
    let remote = FakeRemote::new();
    remote.put_remote("a", "Waiting item", utc("2026-12-01T10:00:00"));
    remote.put_remote("b", "Finished", utc("2026-12-01T10:00:00"));
    remote.edit("b", |t| t.status = RemoteStatus::Completed);
    connect(&db).await;
    sync(&db, &bus, &remote).await.unwrap();
    let waiting = row(&db, "Waiting item").await;
    db.write(move |conn| {
        let column: i64 = conn.query_row(
            "SELECT id FROM task_columns WHERE kind = 'waiting' LIMIT 1",
            [],
            |r| r.get(0),
        )?;
        SqliteTaskStore::new(conn)
            .move_task(waiting.id, column, None)
            .map(|_| ())
    })
    .await
    .unwrap();
    // Settle the move so only the server's edit is news.
    sync(&db, &bus, &remote).await.unwrap();
    remote.edit("a", |t| {
        t.title = "Waiting item!".into();
        t.updated_at = Some(now_ms() + 60_000);
    });
    remote.edit("b", |t| {
        t.status = RemoteStatus::NotStarted;
        t.updated_at = Some(now_ms() + 60_000);
    });
    sync(&db, &bus, &remote).await.unwrap();
    assert_eq!(row(&db, "Waiting item!").await.kind, "waiting");
    assert_eq!(row(&db, "Finished").await.kind, "inbox");
}

#[tokio::test]
async fn choosing_lists_makes_projects_and_turning_it_off_keeps_the_tasks() {
    let (db, _dir, bus) = setup().await;
    let remote = FakeRemote::new();
    remote.put_remote("a", "Kept", utc("2026-12-01T10:00:00"));
    let first = connect(&db).await;
    sync(&db, &bus, &remote).await.unwrap();

    // The same list again reuses its project.
    let again = connect(&db).await;
    assert_eq!(again.project_id, first.project_id);
    // Another list makes its own project; both are listed for the account.
    let states = db
        .write(|conn| {
            configure(
                conn,
                1,
                PROVIDER_GRAPH,
                Some(("list-2", "Work")),
                None,
                ColumnSet::Simple,
            )
        })
        .await
        .unwrap();
    assert_eq!(states.len(), 2);
    assert_ne!(states[0].project_id, states[1].project_id);

    let off = db
        .write(|conn| configure(conn, 1, PROVIDER_GRAPH, None, None, ColumnSet::Simple))
        .await
        .unwrap();
    assert!(off.iter().all(|state| !state.enabled));
    // Nothing is synced while it is off.
    let calls = remote.calls("pull");
    sync(&db, &bus, &remote).await.unwrap();
    assert_eq!(remote.calls("pull"), calls);
    row(&db, "Kept").await;
}

#[tokio::test]
async fn a_list_can_fill_an_existing_project_but_not_one_that_is_taken() {
    let (db, _dir, bus) = setup().await;
    let remote = FakeRemote::new();
    remote.put_remote("a", "From server", utc("2026-12-01T10:00:00"));
    let project = db
        .write(|conn| {
            SqliteTaskStore::new(conn)
                .create_project_with("Mine", "", ColumnSet::Simple)
                .map(|p| p.id)
        })
        .await
        .unwrap();
    new_task(&db, project, "Made here").await;
    db.write(move |conn| {
        conn.execute("UPDATE tasks SET sync_state = 'synced'", [])?;
        Ok(())
    })
    .await
    .unwrap();

    let states = db
        .write(move |conn| {
            configure(
                conn,
                1,
                PROVIDER_GRAPH,
                Some((LIST, "Groceries")),
                Some(project),
                ColumnSet::Simple,
            )
        })
        .await
        .unwrap();
    assert_eq!(states[0].project_id, Some(project));
    sync(&db, &bus, &remote).await.unwrap();
    // The task made here went up and the server's task came in.
    assert!(remote.by_title("Made here").is_some());
    assert_eq!(row(&db, "From server").await.state, "synced");
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM task_projects WHERE deleted_at IS NULL"
        )
        .await,
        1
    );

    // The project cannot serve a second list.
    let taken = db
        .write(move |conn| {
            configure(
                conn,
                1,
                PROVIDER_GRAPH,
                Some(("list-2", "Work")),
                Some(project),
                ColumnSet::Simple,
            )
        })
        .await;
    assert!(taken.is_err());
    // Nor one that a CalDAV list already fills.
    let caldav_project = db
        .write(|conn| {
            SqliteTaskStore::new(conn)
                .create_project_with("Dav", "", ColumnSet::Simple)
                .map(|p| p.id)
        })
        .await
        .unwrap();
    db.write(move |conn| {
        conn.execute(
            "INSERT INTO task_caldav_sync (account_id, enabled, collection_url, project_id)
             VALUES (1, 1, 'https://h.example/t/', ?1)",
            [caldav_project],
        )?;
        Ok(())
    })
    .await
    .unwrap();
    let taken = db
        .write(move |conn| {
            configure(
                conn,
                1,
                PROVIDER_GOOGLE,
                Some(("g1", "G")),
                Some(caldav_project),
                ColumnSet::Simple,
            )
        })
        .await;
    assert!(taken.is_err());
}

#[tokio::test]
async fn deleting_the_project_stops_the_sync_with_a_message() {
    let (db, _dir, bus) = setup().await;
    let remote = FakeRemote::new();
    let state = connect(&db).await;
    let project = state.project_id.unwrap();
    db.write(move |conn| SqliteTaskStore::new(conn).delete_project(project))
        .await
        .unwrap();
    let error = sync(&db, &bus, &remote).await.unwrap_err();
    assert!(error.to_string().contains("project"));
    let states = db.read(|conn| list_states(conn)).await.unwrap();
    assert!(states[0].last_error.is_some());
}

#[tokio::test]
async fn accounts_with_unsent_changes_are_found_for_the_nudge() {
    let (db, _dir, bus) = setup().await;
    let remote = FakeRemote::new();
    let state = connect(&db).await;
    assert!(
        db.read(|conn| accounts_with_unsent_changes(conn))
            .await
            .unwrap()
            .is_empty()
    );
    new_task(&db, state.project_id.unwrap(), "Waiting to go").await;
    assert_eq!(
        db.read(|conn| accounts_with_unsent_changes(conn))
            .await
            .unwrap(),
        vec![1]
    );
    sync(&db, &bus, &remote).await.unwrap();
    assert!(
        db.read(|conn| accounts_with_unsent_changes(conn))
            .await
            .unwrap()
            .is_empty()
    );
}

#[test]
fn importance_and_priority_map_both_ways() {
    for priority in 0..=3 {
        let back = Importance::of_priority(priority).to_priority();
        assert_eq!(
            Importance::of_priority(back),
            Importance::of_priority(priority)
        );
    }
    assert_eq!(Importance::of_priority(3), Importance::High);
    assert_eq!(Importance::of_priority(1), Importance::Low);
    assert_eq!(Importance::of_priority(2), Importance::Normal);
    assert!(same_day(
        utc("2026-12-09T00:00:00"),
        utc("2026-12-09T23:59:59")
    ));
    assert!(!same_day(
        utc("2026-12-09T23:59:59"),
        utc("2026-12-10T00:00:00")
    ));
}
