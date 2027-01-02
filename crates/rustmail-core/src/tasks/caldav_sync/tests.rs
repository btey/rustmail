use super::*;
use crate::caldav::DavResponse;
use crate::caldav::xml::xml_escape;
use crate::db::testutil;
use crate::tasks::{LinkKind, NewLink, NewTask, SqliteTaskStore, TaskPatch};
use chrono::{TimeZone, Utc};
use std::collections::BTreeMap;
use std::sync::Mutex;

const COLLECTION: &str = "https://dav.example.com/cal/me/tasks/";
const PATH: &str = "/cal/me/tasks/";

// ------------------------------------------------------------ fake server ----

struct Resource {
    body: String,
    etag: String,
}

#[derive(Clone, Debug)]
struct Seen {
    method: String,
    /// `sync-collection`, `multiget` or `query` for a REPORT.
    kind: &'static str,
    if_match: Option<String>,
    if_none_match: Option<String>,
}

#[derive(Default)]
struct Inner {
    resources: BTreeMap<String, Resource>,
    version: u64,
    /// (version, path, deleted)
    log: Vec<(u64, String, bool)>,
    etags: u64,
    seen: Vec<Seen>,
    offline: bool,
    /// Every `PUT` is answered with this status.
    fail_put: Option<u16>,
    /// A sync token is never accepted (the server has none to offer).
    no_sync_tokens: bool,
}

/// A small stateful CalDAV task collection: ctag, sync tokens, etags and the
/// conditional headers of `PUT` and `DELETE`.
struct FakeDav {
    inner: Mutex<Inner>,
}

impl FakeDav {
    fn new() -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
        }
    }

    fn store(inner: &mut Inner, path: &str, body: &str) -> String {
        inner.etags += 1;
        let etag = format!("\"e{}\"", inner.etags);
        inner.version += 1;
        let version = inner.version;
        inner.log.push((version, path.to_owned(), false));
        inner.resources.insert(
            path.to_owned(),
            Resource {
                body: body.to_owned(),
                etag: etag.clone(),
            },
        );
        etag
    }

    /// Another client writes a task.
    fn put_remote(&self, uid: &str, body: &str) -> String {
        let path = format!("{PATH}{uid}.ics");
        Self::store(&mut self.inner.lock().unwrap(), &path, body);
        path
    }

    fn delete_remote(&self, path: &str) {
        let mut inner = self.inner.lock().unwrap();
        if inner.resources.remove(path).is_some() {
            inner.version += 1;
            let version = inner.version;
            inner.log.push((version, path.to_owned(), true));
        }
    }

    fn body_of(&self, path: &str) -> Option<String> {
        self.inner
            .lock()
            .unwrap()
            .resources
            .get(path)
            .map(|r| r.body.clone())
    }

    fn paths(&self) -> Vec<String> {
        self.inner
            .lock()
            .unwrap()
            .resources
            .keys()
            .cloned()
            .collect()
    }

    fn seen(&self) -> Vec<Seen> {
        self.inner.lock().unwrap().seen.clone()
    }

    fn clear_seen(&self) {
        self.inner.lock().unwrap().seen.clear();
    }

    fn count(&self, method: &str) -> usize {
        self.seen().iter().filter(|s| s.method == method).count()
    }

    fn set_offline(&self, offline: bool) {
        self.inner.lock().unwrap().offline = offline;
    }

    fn fail_puts_with(&self, status: Option<u16>) {
        self.inner.lock().unwrap().fail_put = status;
    }

    fn without_sync_tokens(&self) {
        self.inner.lock().unwrap().no_sync_tokens = true;
    }
}

fn multistatus(body: String) -> DavResponse {
    DavResponse {
        status: 207,
        etag: None,
        body: format!(
            "<d:multistatus xmlns:d=\"DAV:\" xmlns:c=\"urn:ietf:params:xml:ns:caldav\" \
             xmlns:cs=\"http://calendarserver.org/ns/\">{body}</d:multistatus>"
        ),
    }
}

fn plain(status: u16) -> DavResponse {
    DavResponse {
        status,
        etag: None,
        body: String::new(),
    }
}

#[async_trait::async_trait]
impl Transport for FakeDav {
    async fn request(
        &self,
        method: &str,
        url: &str,
        _depth: Option<&str>,
        extra: &[(&str, &str)],
        body: Option<String>,
    ) -> Result<DavResponse> {
        let path = url::Url::parse(url).unwrap().path().to_owned();
        let header = |name: &str| {
            extra
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| (*value).to_owned())
        };
        let text = body.clone().unwrap_or_default();
        let kind = match method {
            "REPORT" if text.contains("sync-collection") => "sync-collection",
            "REPORT" if text.contains("calendar-multiget") => "multiget",
            "REPORT" if text.contains("calendar-query") => "query",
            _ => "",
        };
        let mut inner = self.inner.lock().unwrap();
        inner.seen.push(Seen {
            method: method.to_owned(),
            kind,
            if_match: header("If-Match"),
            if_none_match: header("If-None-Match"),
        });
        if inner.offline {
            return Err(CoreError::Offline);
        }
        let version = inner.version;
        Ok(match (method, kind) {
            ("PROPFIND", _) => multistatus(format!(
                "<d:response><d:href>{PATH}</d:href><d:propstat><d:prop>\
                 <cs:getctag>c{version}</cs:getctag><d:sync-token>tok-{version}</d:sync-token>\
                 </d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"
            )),
            ("REPORT", "sync-collection") => {
                let token: Option<u64> = text
                    .split("<d:sync-token>")
                    .nth(1)
                    .and_then(|rest| rest.split("</d:sync-token>").next())
                    .and_then(|token| token.strip_prefix("tok-"))
                    .and_then(|number| number.parse().ok());
                match token {
                    Some(since) if !inner.no_sync_tokens && since <= version => {
                        let mut latest: BTreeMap<String, bool> = BTreeMap::new();
                        for (v, path, deleted) in &inner.log {
                            if *v > since {
                                latest.insert(path.clone(), *deleted);
                            }
                        }
                        let mut out = String::new();
                        for (path, deleted) in latest {
                            if deleted {
                                out.push_str(&format!(
                                    "<d:response><d:href>{path}</d:href>\
                                     <d:status>HTTP/1.1 404 Not Found</d:status></d:response>"
                                ));
                            } else if let Some(resource) = inner.resources.get(&path) {
                                out.push_str(&format!(
                                    "<d:response><d:href>{path}</d:href><d:propstat><d:prop>\
                                     <d:getetag>{}</d:getetag></d:prop>\
                                     <d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
                                    resource.etag
                                ));
                            }
                        }
                        out.push_str(&format!("<d:sync-token>tok-{version}</d:sync-token>"));
                        multistatus(out)
                    }
                    _ => DavResponse {
                        status: 409,
                        etag: None,
                        body: "<d:error xmlns:d=\"DAV:\"><d:valid-sync-token/></d:error>".into(),
                    },
                }
            }
            ("REPORT", "query") => {
                let mut out = String::new();
                for (path, resource) in &inner.resources {
                    out.push_str(&format!(
                        "<d:response><d:href>{path}</d:href><d:propstat><d:prop>\
                         <d:getetag>{}</d:getetag></d:prop>\
                         <d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
                        resource.etag
                    ));
                }
                multistatus(out)
            }
            ("REPORT", "multiget") => {
                let mut out = String::new();
                for href in text.split("<d:href>").skip(1) {
                    let href = href.split("</d:href>").next().unwrap_or_default();
                    match inner.resources.get(href) {
                        Some(resource) => out.push_str(&format!(
                            "<d:response><d:href>{href}</d:href><d:propstat><d:prop>\
                             <d:getetag>{}</d:getetag><c:calendar-data>{}</c:calendar-data>\
                             </d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
                            resource.etag,
                            xml_escape(&resource.body)
                        )),
                        None => out.push_str(&format!(
                            "<d:response><d:href>{href}</d:href>\
                             <d:status>HTTP/1.1 404 Not Found</d:status></d:response>"
                        )),
                    }
                }
                multistatus(out)
            }
            ("PUT", _) => {
                if let Some(status) = inner.fail_put {
                    return Ok(plain(status));
                }
                if text.contains("SUMMARY:BAD") {
                    return Ok(plain(403));
                }
                let existing = inner.resources.get(&path).map(|r| r.etag.clone());
                if let Some(wanted) = header("If-Match")
                    && existing.as_deref() != Some(wanted.as_str())
                {
                    return Ok(plain(412));
                }
                if header("If-None-Match").as_deref() == Some("*") && existing.is_some() {
                    return Ok(plain(412));
                }
                let etag = Self::store(&mut inner, &path, &text);
                DavResponse {
                    status: if existing.is_some() { 204 } else { 201 },
                    etag: Some(etag),
                    body: String::new(),
                }
            }
            ("DELETE", _) => {
                let Some(existing) = inner.resources.get(&path).map(|r| r.etag.clone()) else {
                    return Ok(plain(404));
                };
                if let Some(wanted) = header("If-Match")
                    && wanted != existing
                {
                    return Ok(plain(412));
                }
                inner.resources.remove(&path);
                inner.version += 1;
                let version = inner.version;
                inner.log.push((version, path, true));
                plain(204)
            }
            ("GET" | "HEAD", _) => match inner.resources.get(&path) {
                Some(resource) => DavResponse {
                    status: 200,
                    etag: Some(resource.etag.clone()),
                    body: if method == "GET" {
                        resource.body.clone()
                    } else {
                        String::new()
                    },
                },
                None => plain(404),
            },
            _ => plain(405),
        })
    }
}

// ----------------------------------------------------------------- helpers ----

fn stamp(ms: i64) -> String {
    Utc.timestamp_millis_opt(ms)
        .unwrap()
        .format("%Y%m%dT%H%M%SZ")
        .to_string()
}

/// A server task. `extra` is a block of header lines ending in `\r\n`.
fn todo_text(uid: &str, summary: &str, extra: &str, modified_ms: i64) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VTODO\r\nUID:{uid}\r\nSUMMARY:{summary}\r\n\
         LAST-MODIFIED:{}\r\n{extra}END:VTODO\r\nEND:VCALENDAR\r\n",
        stamp(modified_ms)
    )
}

fn utc(text: &str) -> i64 {
    chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S")
        .unwrap()
        .and_utc()
        .timestamp_millis()
}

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

async fn connect(db: &Db, url: &'static str, name: &'static str) -> TaskSyncState {
    db.write(move |conn| configure(conn, 1, Some((url, name)), None, ColumnSet::Simple))
        .await
        .unwrap()
}

async fn sync(db: &Db, bus: &EventBus, dav: &FakeDav) -> Result<TaskSyncReport> {
    sync_account_tasks(db, bus, dav, 1).await
}

#[derive(Debug, Clone)]
struct Row {
    id: i64,
    uid: String,
    title: String,
    kind: String,
    due: Option<i64>,
    completed: Option<i64>,
    state: String,
    href: Option<String>,
    etag: Option<String>,
    deleted: bool,
}

async fn rows(db: &Db) -> Vec<Row> {
    db.read(|conn| {
        let mut stmt = conn.prepare(
            "SELECT t.id, t.uid, t.title, c.kind, t.due_at, t.completed_at, t.sync_state,
                    t.remote_id, t.etag, t.deleted_at IS NOT NULL
             FROM tasks t JOIN task_columns c ON c.id = t.column_id ORDER BY t.id",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(Row {
                    id: r.get(0)?,
                    uid: r.get(1)?,
                    title: r.get(2)?,
                    kind: r.get(3)?,
                    due: r.get(4)?,
                    completed: r.get(5)?,
                    state: r.get(6)?,
                    href: r.get(7)?,
                    etag: r.get(8)?,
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

async fn rename(db: &Db, id: i64, title: &'static str) {
    db.write(move |conn| {
        SqliteTaskStore::new(conn)
            .update_task(
                id,
                TaskPatch {
                    title: Some(title.into()),
                    ..Default::default()
                },
            )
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

// ------------------------------------------------------------------- tests ----

#[test]
fn a_collection_path_always_ends_in_a_slash() {
    assert_eq!(
        collection_path("https://h.example/cal/tasks"),
        "/cal/tasks/"
    );
    assert_eq!(
        collection_path("https://h.example/cal/tasks/"),
        "/cal/tasks/"
    );
}

#[tokio::test]
async fn a_new_list_is_pulled_into_its_own_project_by_status() {
    let (db, _dir, bus) = setup().await;
    let mut events = bus.subscribe();
    let dav = FakeDav::new();
    let now = now_ms();
    dav.put_remote(
        "milk",
        &todo_text(
            "milk",
            "Milk",
            "STATUS:NEEDS-ACTION\r\nCATEGORIES:Home,Errands\r\nDUE;TZID=Europe/Madrid:20260715T120000\r\n",
            now,
        ),
    );
    dav.put_remote(
        "bread",
        &todo_text("bread", "Bread", "STATUS:IN-PROCESS\r\nPRIORITY:1\r\n", now),
    );
    dav.put_remote(
        "cheese",
        &todo_text(
            "cheese",
            "Cheese",
            "STATUS:COMPLETED\r\nCOMPLETED:20260101T100000Z\r\n",
            now,
        ),
    );

    let state = connect(&db, COLLECTION, "Shopping").await;
    let project = state.project_id.unwrap();
    let name: String = db
        .read(move |c| {
            Ok(c.query_row(
                "SELECT name FROM task_projects WHERE id = ?1",
                [project],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(name, "Shopping");

    let report = sync(&db, &bus, &dav).await.unwrap();
    assert_eq!(report.pulled_new, 3, "{report:?}");
    assert!(matches!(events.try_recv(), Ok(CoreEvent::TasksChanged)));

    let milk = row(&db, "Milk").await;
    assert_eq!(milk.kind, "inbox");
    // 12:00 in Madrid in July is 10:00 UTC.
    assert_eq!(milk.due, Some(utc("2026-07-15T10:00:00")));
    assert_eq!(milk.state, "synced");
    assert_eq!(milk.href.as_deref(), Some("/cal/me/tasks/milk.ics"));
    assert!(milk.etag.is_some());
    assert_eq!(row(&db, "Bread").await.kind, "next");
    let cheese = row(&db, "Cheese").await;
    assert_eq!(cheese.kind, "done");
    assert_eq!(cheese.completed, Some(utc("2026-01-01T10:00:00")));
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM task_label_links k JOIN task_labels l ON l.id = k.label_id
             WHERE l.name IN ('Home', 'Errands')"
        )
        .await,
        2
    );

    // Nothing changed on the server: one cheap request, no listing.
    dav.clear_seen();
    let report = sync(&db, &bus, &dav).await.unwrap();
    assert_eq!(report, TaskSyncReport::default());
    assert_eq!(dav.count("PROPFIND"), 1);
    assert_eq!(dav.count("REPORT"), 0);
    let state = db.read(|c| get_state(c, 1)).await.unwrap().unwrap();
    assert!(state.last_synced_at.is_some());
    assert!(state.last_error.is_none());
}

#[tokio::test]
async fn changes_and_deletions_on_the_server_reach_the_tasks() {
    let (db, _dir, bus) = setup().await;
    let dav = FakeDav::new();
    let now = now_ms();
    dav.put_remote("milk", &todo_text("milk", "Milk", "", now - 10_000));
    let bread = dav.put_remote("bread", &todo_text("bread", "Bread", "", now - 10_000));
    connect(&db, COLLECTION, "Shopping").await;
    sync(&db, &bus, &dav).await.unwrap();

    dav.put_remote(
        "milk",
        &todo_text("milk", "Oat milk", "STATUS:IN-PROCESS\r\n", now),
    );
    dav.delete_remote(&bread);
    dav.clear_seen();
    let report = sync(&db, &bus, &dav).await.unwrap();
    assert_eq!(
        (report.pulled_updated, report.pulled_removed),
        (1, 1),
        "{report:?}"
    );
    // The stored sync token was used: no full listing.
    assert!(dav.seen().iter().any(|s| s.kind == "sync-collection"));
    assert!(!dav.seen().iter().any(|s| s.kind == "query"));
    let milk = row(&db, "Oat milk").await;
    assert_eq!(milk.kind, "next");
    assert!(
        rows(&db)
            .await
            .iter()
            .any(|r| r.title == "Bread" && r.deleted)
    );
}

#[tokio::test]
async fn a_server_without_sync_tokens_is_listed_in_full() {
    let (db, _dir, bus) = setup().await;
    let dav = FakeDav::new();
    dav.without_sync_tokens();
    let now = now_ms();
    dav.put_remote("a", &todo_text("a", "Keep", "", now));
    let b = dav.put_remote("b", &todo_text("b", "Vanish", "", now));
    connect(&db, COLLECTION, "Shopping").await;
    sync(&db, &bus, &dav).await.unwrap();
    assert_eq!(rows(&db).await.len(), 2);

    dav.delete_remote(&b);
    dav.clear_seen();
    let report = sync(&db, &bus, &dav).await.unwrap();
    assert_eq!(report.pulled_removed, 1, "{report:?}");
    // The token was refused, so the whole list was read.
    assert!(dav.seen().iter().any(|s| s.kind == "query"));
    assert!(
        rows(&db)
            .await
            .iter()
            .any(|r| r.title == "Vanish" && r.deleted)
    );
    assert!(!row(&db, "Keep").await.deleted);
}

#[tokio::test]
async fn new_changed_completed_and_deleted_tasks_go_to_the_server() {
    let (db, _dir, bus) = setup().await;
    let dav = FakeDav::new();
    let project = connect(&db, COLLECTION, "Shopping")
        .await
        .project_id
        .unwrap();
    sync(&db, &bus, &dav).await.unwrap();

    // New.
    let id = new_task(&db, project, "Write report").await;
    let report = sync(&db, &bus, &dav).await.unwrap();
    assert_eq!(report.pushed, 1, "{report:?}");
    let created = row(&db, "Write report").await;
    let path = created.href.clone().unwrap();
    assert!(path.starts_with(PATH) && path.ends_with(".ics"), "{path}");
    let body = dav.body_of(&path).unwrap();
    assert!(body.contains("SUMMARY:Write report"), "{body}");
    assert!(body.contains("STATUS:NEEDS-ACTION"), "{body}");
    assert_eq!(created.state, "synced");
    let put = dav.seen().into_iter().find(|s| s.method == "PUT").unwrap();
    assert_eq!(put.if_none_match.as_deref(), Some("*"));
    assert!(put.if_match.is_none());

    // Changed: the PUT carries the etag we hold.
    rename(&db, id, "Write the report").await;
    dav.clear_seen();
    sync(&db, &bus, &dav).await.unwrap();
    let put = dav.seen().into_iter().find(|s| s.method == "PUT").unwrap();
    assert_eq!(put.if_match, created.etag);
    assert!(
        dav.body_of(&path)
            .unwrap()
            .contains("SUMMARY:Write the report")
    );

    // Completed.
    db.write(move |conn| SqliteTaskStore::new(conn).complete_task(id).map(|_| ()))
        .await
        .unwrap();
    sync(&db, &bus, &dav).await.unwrap();
    let body = dav.body_of(&path).unwrap();
    assert!(
        body.contains("STATUS:COMPLETED") && body.contains("COMPLETED:"),
        "{body}"
    );

    // Deleted.
    db.write(move |conn| SqliteTaskStore::new(conn).delete_task(id))
        .await
        .unwrap();
    dav.clear_seen();
    let report = sync(&db, &bus, &dav).await.unwrap();
    assert_eq!(report.deleted_remote, 1, "{report:?}");
    assert!(dav.paths().is_empty());
    let delete = dav
        .seen()
        .into_iter()
        .find(|s| s.method == "DELETE")
        .unwrap();
    assert!(delete.if_match.is_some());
    // Nothing is left waiting.
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM tasks WHERE sync_state = 'dirty'").await,
        0
    );
}

#[tokio::test]
async fn a_task_changed_on_both_sides_follows_the_later_change() {
    let (db, _dir, bus) = setup().await;
    let dav = FakeDav::new();
    let now = now_ms();
    dav.put_remote("plan", &todo_text("plan", "Plan", "", now - 600_000));
    connect(&db, COLLECTION, "Shopping").await;
    sync(&db, &bus, &dav).await.unwrap();
    let plan = row(&db, "Plan").await;

    // The local edit is newer than the server's: ours is kept and sent on top
    // of the server's current etag.
    rename(&db, plan.id, "Plan local").await;
    dav.put_remote("plan", &todo_text("plan", "Plan remote", "", now - 120_000));
    dav.clear_seen();
    let report = sync(&db, &bus, &dav).await.unwrap();
    assert_eq!(report.pushed, 1, "{report:?}");
    assert!(
        dav.body_of("/cal/me/tasks/plan.ics")
            .unwrap()
            .contains("SUMMARY:Plan local")
    );
    assert_eq!(dav.count("GET"), 1);
    assert_eq!(row(&db, "Plan local").await.state, "synced");

    // The server's change is newer than the local edit: the server's is kept.
    rename(&db, plan.id, "Plan edited").await;
    db.write(move |conn| {
        conn.execute(
            "UPDATE tasks SET updated_at = ?2 WHERE id = ?1",
            params![plan.id, now - 900_000],
        )?;
        Ok(())
    })
    .await
    .unwrap();
    dav.put_remote(
        "plan",
        &todo_text("plan", "Plan from server", "", now + 60_000),
    );
    let report = sync(&db, &bus, &dav).await.unwrap();
    assert_eq!(report.pulled_updated, 1, "{report:?}");
    let kept = row(&db, "Plan from server").await;
    assert_eq!(kept.state, "synced");
    assert!(
        dav.body_of("/cal/me/tasks/plan.ics")
            .unwrap()
            .contains("SUMMARY:Plan from server")
    );
}

#[tokio::test]
async fn a_server_delete_loses_to_a_later_local_edit_and_wins_otherwise() {
    let (db, _dir, bus) = setup().await;
    let dav = FakeDav::new();
    let now = now_ms();
    let a = dav.put_remote("a", &todo_text("a", "Keep me", "", now - 10_000));
    let b = dav.put_remote("b", &todo_text("b", "Drop me", "", now - 10_000));
    connect(&db, COLLECTION, "Shopping").await;
    sync(&db, &bus, &dav).await.unwrap();

    let keep = row(&db, "Keep me").await;
    rename(&db, keep.id, "Keep me edited").await;
    dav.delete_remote(&a);
    dav.delete_remote(&b);
    let report = sync(&db, &bus, &dav).await.unwrap();
    assert_eq!(report.pulled_removed, 1, "{report:?}");
    // The edited task was written to the server again.
    assert_eq!(dav.paths(), std::slice::from_ref(&a));
    assert!(dav.body_of(&a).unwrap().contains("SUMMARY:Keep me edited"));
    assert!(!row(&db, "Keep me edited").await.deleted);
    assert!(
        rows(&db)
            .await
            .iter()
            .any(|r| r.title == "Drop me" && r.deleted)
    );
}

#[tokio::test]
async fn an_edit_that_could_not_be_sent_still_beats_a_server_delete_later() {
    let (db, _dir, bus) = setup().await;
    let dav = FakeDav::new();
    let a = dav.put_remote("a", &todo_text("a", "Keep me", "", now_ms() - 10_000));
    connect(&db, COLLECTION, "Shopping").await;
    sync(&db, &bus, &dav).await.unwrap();
    let keep = row(&db, "Keep me").await;

    rename(&db, keep.id, "Edited offline").await;
    // The edit must be strictly newer than the last sync: on a fast machine
    // both can fall in the same millisecond, and a tie counts as not newer.
    db.write(move |conn| {
        conn.execute(
            "UPDATE tasks SET updated_at = ?2 WHERE id = ?1",
            params![keep.id, now_ms() + 5_000],
        )?;
        Ok(())
    })
    .await
    .unwrap();
    dav.fail_puts_with(Some(500));
    dav.delete_remote(&a);
    let report = sync(&db, &bus, &dav).await.unwrap();
    assert!(!report.failures.is_empty());
    assert!(report.kept_local >= 1, "{report:?}");
    // The task lost its server address and waits to be created again.
    let waiting = row(&db, "Edited offline").await;
    assert_eq!((waiting.state.as_str(), waiting.href), ("dirty", None));

    dav.fail_puts_with(None);
    sync(&db, &bus, &dav).await.unwrap();
    assert!(dav.body_of(&a).unwrap().contains("SUMMARY:Edited offline"));
    assert_eq!(row(&db, "Edited offline").await.state, "synced");
}

#[tokio::test]
async fn an_unreachable_server_leaves_changes_waiting_for_the_next_sync() {
    let (db, _dir, bus) = setup().await;
    let dav = FakeDav::new();
    let project = connect(&db, COLLECTION, "Shopping")
        .await
        .project_id
        .unwrap();
    for title in ["One", "Two", "Three"] {
        new_task(&db, project, title).await;
    }
    dav.set_offline(true);
    let result = sync(&db, &bus, &dav).await;
    assert!(matches!(result, Err(CoreError::Offline)), "{result:?}");
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM tasks WHERE sync_state = 'dirty'").await,
        3
    );
    let state = db.read(|c| get_state(c, 1)).await.unwrap().unwrap();
    assert!(state.last_error.is_some());

    dav.set_offline(false);
    let report = sync(&db, &bus, &dav).await.unwrap();
    assert_eq!(report.pushed, 3, "{report:?}");
    assert_eq!(dav.paths().len(), 3);
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM tasks WHERE sync_state = 'dirty'").await,
        0
    );
    let state = db.read(|c| get_state(c, 1)).await.unwrap().unwrap();
    assert!(state.last_error.is_none());
}

#[tokio::test]
async fn a_task_the_server_refuses_is_reported_and_the_others_still_go() {
    let (db, _dir, bus) = setup().await;
    let dav = FakeDav::new();
    let project = connect(&db, COLLECTION, "Shopping")
        .await
        .project_id
        .unwrap();
    let bad = new_task(&db, project, "BAD one").await;
    new_task(&db, project, "Good one").await;

    let report = sync(&db, &bus, &dav).await.unwrap();
    assert_eq!(report.pushed, 1, "{report:?}");
    assert_eq!(report.failures.len(), 1);
    assert!(
        report.failures[0].contains("BAD one"),
        "{:?}",
        report.failures
    );
    assert_eq!(row(&db, "BAD one").await.state, "dirty");
    assert_eq!(row(&db, "Good one").await.state, "synced");
    let state = db.read(|c| get_state(c, 1)).await.unwrap().unwrap();
    assert!(state.last_error.unwrap().contains("BAD one"));

    rename(&db, bad, "Fixed one").await;
    let report = sync(&db, &bus, &dav).await.unwrap();
    assert!(report.failures.is_empty(), "{report:?}");
    let state = db.read(|c| get_state(c, 1)).await.unwrap().unwrap();
    assert!(state.last_error.is_none());
}

#[tokio::test]
async fn checklist_and_mail_links_travel_but_a_foreign_copy_does_not_wipe_them() {
    let (db, _dir, bus) = setup().await;
    let dav = FakeDav::new();
    let project = connect(&db, COLLECTION, "Shopping")
        .await
        .project_id
        .unwrap();
    let id = new_task(&db, project, "Pack").await;
    db.write(move |conn| {
        let mut store = SqliteTaskStore::new(conn);
        let milk = store.add_checklist_item(id, "Milk")?;
        store.update_checklist_item(milk.id, None, Some(true))?;
        store.add_checklist_item(id, "Bread")?;
        store.add_link(
            id,
            NewLink {
                kind: LinkKind::MailReceived,
                account_email: Some("me@test.dev".into()),
                thread_id: None,
                message_id: Some("<m1@example.org>".into()),
                event_uid: None,
                other_task_uid: None,
            },
        )?;
        Ok(())
    })
    .await
    .unwrap();
    sync(&db, &bus, &dav).await.unwrap();
    let path = row(&db, "Pack").await.href.unwrap();
    let body = dav.body_of(&path).unwrap();
    assert!(body.contains("X-RUSTMAIL-CHECKLIST:[x] Milk"), "{body}");
    assert!(body.contains("X-RUSTMAIL-MAIL:<m1@example.org>"), "{body}");

    // Another profile reads it all back.
    let (other, _other_dir, other_bus) = setup().await;
    connect(&other, COLLECTION, "Shopping").await;
    sync(&other, &other_bus, &dav).await.unwrap();
    assert_eq!(
        count(
            &other,
            "SELECT COUNT(*) FROM task_checklist_items WHERE deleted_at IS NULL AND text IN ('Milk','Bread')"
        )
        .await,
        2
    );
    assert_eq!(
        count(
            &other,
            "SELECT COUNT(*) FROM task_links WHERE message_id = '<m1@example.org>'"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &other,
            "SELECT COUNT(*) FROM task_checklist_items WHERE done = 1"
        )
        .await,
        1
    );

    // A program that keeps none of our lines edits the task: the title follows,
    // the checklist and the link stay.
    let uid = row(&db, "Pack").await.uid;
    dav.put_remote(&uid, &todo_text(&uid, "Pack bags", "", now_ms() + 60_000));
    sync(&db, &bus, &dav).await.unwrap();
    assert_eq!(row(&db, "Pack bags").await.state, "synced");
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM task_checklist_items WHERE deleted_at IS NULL"
        )
        .await,
        2
    );
    assert_eq!(count(&db, "SELECT COUNT(*) FROM task_links").await, 1);
}

#[tokio::test]
async fn an_unreadable_object_or_a_task_of_another_project_is_skipped() {
    let (db, _dir, bus) = setup().await;
    let dav = FakeDav::new();
    // A local task in another project holds the id the server object uses.
    db.write(|conn| {
        let mut store = SqliteTaskStore::new(conn);
        store.ensure_default_project()?;
        let project = store.list_projects()?[0].id;
        store.create_task(NewTask {
            project_id: project,
            title: "Mine".into(),
            ..Default::default()
        })?;
        Ok(())
    })
    .await
    .unwrap();
    let uid = row(&db, "Mine").await.uid;
    dav.put_remote(&uid, &todo_text(&uid, "Taken", "", now_ms()));
    dav.put_remote("junk", "this is not a calendar");
    dav.put_remote("fine", &todo_text("fine", "Fine", "", now_ms()));
    connect(&db, COLLECTION, "Shopping").await;
    let report = sync(&db, &bus, &dav).await.unwrap();
    assert_eq!(report.pulled_new, 1, "{report:?}");
    assert_eq!(report.skipped, 2, "{report:?}");
    assert_eq!(row(&db, "Mine").await.state, "dirty");
}

#[tokio::test]
async fn choosing_lists_makes_projects_and_turning_it_off_keeps_the_tasks() {
    let (db, _dir, bus) = setup().await;
    let dav = FakeDav::new();
    dav.put_remote("a", &todo_text("a", "From server", "", now_ms()));
    let first = connect(&db, COLLECTION, "Shopping").await;
    sync(&db, &bus, &dav).await.unwrap();
    assert!(first.enabled);

    // Off: no request is made and the task stays.
    let off = db
        .write(|conn| configure(conn, 1, None, None, ColumnSet::Simple))
        .await
        .unwrap();
    assert!(!off.enabled);
    dav.clear_seen();
    assert_eq!(
        sync(&db, &bus, &dav).await.unwrap(),
        TaskSyncReport::default()
    );
    assert!(dav.seen().is_empty());
    assert!(!row(&db, "From server").await.deleted);

    // The same list again reuses its project and its pull state.
    let again = connect(&db, COLLECTION, "Shopping").await;
    assert_eq!(again.project_id, first.project_id);
    assert!(again.enabled);

    // Another list is a new project; the old tasks stay as local tasks.
    let other = connect(&db, "https://dav.example.com/cal/me/other/", "Other").await;
    assert_ne!(other.project_id, first.project_id);
    assert_eq!(other.ctag, None);
    let kept = row(&db, "From server").await;
    assert_eq!((kept.href, kept.etag), (None, None));
}

#[tokio::test]
async fn deleting_the_project_stops_the_sync_with_a_message() {
    let (db, _dir, bus) = setup().await;
    let dav = FakeDav::new();
    let project = connect(&db, COLLECTION, "Shopping")
        .await
        .project_id
        .unwrap();
    db.write(move |conn| SqliteTaskStore::new(conn).delete_project(project))
        .await
        .unwrap();
    let error = sync(&db, &bus, &dav).await.unwrap_err().to_string();
    assert!(error.contains("project"), "{error}");
    let state = db.read(|c| get_state(c, 1)).await.unwrap().unwrap();
    assert!(state.last_error.unwrap().contains("project"));
    assert!(dav.seen().is_empty());
}

#[tokio::test]
async fn accounts_with_unsent_changes_are_found_for_the_nudge() {
    let (db, _dir, _bus) = setup().await;
    let project = connect(&db, COLLECTION, "Shopping")
        .await
        .project_id
        .unwrap();
    assert!(
        db.read(|c| accounts_with_unsent_changes(c))
            .await
            .unwrap()
            .is_empty()
    );
    new_task(&db, project, "Waiting").await;
    assert_eq!(
        db.read(|c| accounts_with_unsent_changes(c)).await.unwrap(),
        [1]
    );
}

// ------------------------------------------------- merge, extras, mapping ----

const ALARM: &str = "LOCATION:Room 4\r\nURL:https://example.org/t\r\n\
    RELATED-TO;RELTYPE=PARENT:parent-1\r\nX-OTHER-APP:keep me\r\n\
    BEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT15M\r\nDESCRIPTION:Soon\r\nEND:VALARM\r\n";

#[tokio::test]
async fn an_edit_here_keeps_what_the_server_copy_has_besides_our_fields() {
    let (db, _dir, bus) = setup().await;
    let dav = FakeDav::new();
    let extra = format!("{ALARM}DUE;TZID=Europe/Madrid:20260715T120000\r\nPRIORITY:7\r\n");
    let path = dav.put_remote("a", &todo_text("a", "Call", &extra, now_ms() - 10_000));
    connect(&db, COLLECTION, "Shopping").await;
    sync(&db, &bus, &dav).await.unwrap();
    let task = row(&db, "Call").await;
    rename(&db, task.id, "Call back").await;
    sync(&db, &bus, &dav).await.unwrap();
    let body = dav.body_of(&path).unwrap();
    assert!(body.contains("SUMMARY:Call back"), "{body}");
    for kept in [
        "LOCATION:Room 4",
        "URL:https://example.org/t",
        "RELATED-TO;RELTYPE=PARENT:parent-1",
        "X-OTHER-APP:keep me",
        "BEGIN:VALARM",
        "TRIGGER:-PT15M",
        "END:VALARM",
        // An unchanged due time and priority keep their original lines.
        "DUE;TZID=Europe/Madrid:20260715T120000",
        "PRIORITY:7",
    ] {
        assert!(body.contains(kept), "lost {kept}: {body}");
    }
    assert_eq!(body.matches("BEGIN:VTODO").count(), 1);
    assert_eq!(body.matches("SUMMARY:").count(), 1);
    // The merged copy is what the next push merges into.
    rename(&db, task.id, "Call again").await;
    sync(&db, &bus, &dav).await.unwrap();
    let body = dav.body_of(&path).unwrap();
    assert!(
        body.contains("SUMMARY:Call again") && body.contains("BEGIN:VALARM"),
        "{body}"
    );
}

#[tokio::test]
async fn a_change_of_the_due_date_replaces_it_and_a_conflict_keeps_a_new_alarm() {
    let (db, _dir, bus) = setup().await;
    let dav = FakeDav::new();
    let path = dav.put_remote(
        "a",
        &todo_text(
            "a",
            "Pay",
            "DUE;VALUE=DATE:20260101\r\nDURATION:PT1H\r\n",
            now_ms() - 20_000,
        ),
    );
    connect(&db, COLLECTION, "Shopping").await;
    sync(&db, &bus, &dav).await.unwrap();
    let task = row(&db, "Pay").await;
    // A date-only due date was read as midnight UTC; unchanged, it stays a date.
    rename(&db, task.id, "Pay now").await;
    sync(&db, &bus, &dav).await.unwrap();
    let body = dav.body_of(&path).unwrap();
    assert!(body.contains("DUE;VALUE=DATE:20260101"), "{body}");

    // Another client adds an alarm while we edit: both survive the conflict.
    rename(&db, task.id, "Pay today").await;
    let theirs = todo_text(
        "a",
        "Pay",
        "BEGIN:VALARM\r\nTRIGGER:-PT5M\r\nEND:VALARM\r\n",
        now_ms() - 60_000,
    );
    dav.put_remote("a", &theirs);
    sync(&db, &bus, &dav).await.unwrap();
    let body = dav.body_of(&path).unwrap();
    assert!(
        body.contains("SUMMARY:Pay today") && body.contains("TRIGGER:-PT5M"),
        "{body}"
    );
}

#[tokio::test]
async fn a_repeating_task_is_imported_and_keeps_its_rule_through_an_edit() {
    let (db, _dir, bus) = setup().await;
    let dav = FakeDav::new();
    let path = dav.put_remote(
        "weekly",
        &todo_text(
            "weekly",
            "Water plants",
            "DTSTART:20260105T080000Z\r\nRRULE:FREQ=WEEKLY;BYDAY=MO\r\nEXDATE:20260112T080000Z\r\n",
            now_ms() - 10_000,
        ),
    );
    connect(&db, COLLECTION, "Shopping").await;
    let report = sync(&db, &bus, &dav).await.unwrap();
    assert_eq!((report.pulled_new, report.skipped), (1, 0), "{report:?}");
    let task = row(&db, "Water plants").await;
    rename(&db, task.id, "Water the plants").await;
    sync(&db, &bus, &dav).await.unwrap();
    let body = dav.body_of(&path).unwrap();
    assert!(body.contains("SUMMARY:Water the plants"), "{body}");
    assert!(body.contains("RRULE:FREQ=WEEKLY;BYDAY=MO"), "{body}");
    assert!(body.contains("EXDATE:20260112T080000Z"), "{body}");
}

async fn extras_of(
    db: &Db,
    title: &'static str,
) -> (Option<String>, Option<String>, Option<i64>, i64) {
    db.read(move |conn| {
        Ok(conn.query_row(
            "SELECT x.name, t.assignee_email, t.follow_up_at, t.move_back_on_reply
             FROM tasks t LEFT JOIN task_contexts x ON x.id = t.context_id
             WHERE t.title = ?1",
            [title],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?)
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn context_assignee_follow_up_and_dependencies_travel_both_ways() {
    let (db, _dir, bus) = setup().await;
    let dav = FakeDav::new();
    let follow = utc("2026-08-01T09:00:00");
    let extra = format!(
        "X-RUSTMAIL-CONTEXT:@phone\r\nX-RUSTMAIL-ASSIGNEE:ana@example.org\r\n\
         X-RUSTMAIL-ASSIGNEE-NAME:Ana\r\nX-RUSTMAIL-FOLLOWUP:{}\r\nX-RUSTMAIL-MOVE-BACK:1\r\n\
         RELATED-TO;RELTYPE=DEPENDS-ON:other-uid\r\nX-RUSTMAIL-BLOCKS:later-uid\r\n",
        stamp(follow)
    );
    let path = dav.put_remote("a", &todo_text("a", "Ring", &extra, now_ms() - 10_000));
    connect(&db, COLLECTION, "Shopping").await;
    sync(&db, &bus, &dav).await.unwrap();
    assert_eq!(
        extras_of(&db, "Ring").await,
        (
            Some("@phone".into()),
            Some("ana@example.org".into()),
            Some(follow),
            1
        )
    );
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM task_links WHERE kind = 'task_depends' AND other_task_uid = 'other-uid'").await,
        1
    );
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM task_links WHERE kind = 'task_blocks' AND other_task_uid = 'later-uid'").await,
        1
    );

    // A copy written by a program that drops our lines never clears them.
    dav.put_remote("a", &todo_text("a", "Ring", "", now_ms() + 5_000));
    sync(&db, &bus, &dav).await.unwrap();
    assert_eq!(extras_of(&db, "Ring").await.0, Some("@phone".into()));
    assert_eq!(
        extras_of(&db, "Ring").await.1,
        Some("ana@example.org".into())
    );
    assert_eq!(count(&db, "SELECT COUNT(*) FROM task_links").await, 2);

    // An edit here sends them (the server copy had lost them).
    let task = row(&db, "Ring").await;
    rename(&db, task.id, "Ring Ana").await;
    sync(&db, &bus, &dav).await.unwrap();
    let body = dav.body_of(&path).unwrap();
    for line in [
        "X-RUSTMAIL-CONTEXT:@phone",
        "X-RUSTMAIL-ASSIGNEE:ana@example.org",
        "X-RUSTMAIL-ASSIGNEE-NAME:Ana",
        "X-RUSTMAIL-MOVE-BACK:1",
        "RELATED-TO;RELTYPE=DEPENDS-ON:other-uid",
        "X-RUSTMAIL-BLOCKS:later-uid",
    ] {
        assert!(body.contains(line), "missing {line}: {body}");
    }
    assert!(
        body.contains(&format!("X-RUSTMAIL-FOLLOWUP:{}", stamp(follow))),
        "{body}"
    );
}

#[tokio::test]
async fn a_list_can_be_mapped_into_an_existing_project() {
    let (db, _dir, bus) = setup().await;
    let dav = FakeDav::new();
    dav.put_remote(
        "srv",
        &todo_text("srv", "From server", "", now_ms() - 10_000),
    );
    let project = db
        .write(|conn| {
            let mut store = SqliteTaskStore::new(conn);
            store.ensure_default_project()?;
            Ok(store.list_projects()?[0].id)
        })
        .await
        .unwrap();
    let local = new_task(&db, project, "Local only").await;
    db.write(move |conn| {
        conn.execute(
            "UPDATE tasks SET sync_state = 'local' WHERE id = ?1",
            [local],
        )?;
        Ok(())
    })
    .await
    .unwrap();
    let state = db
        .write(move |conn| {
            configure(
                conn,
                1,
                Some((COLLECTION, "Shopping")),
                Some(project),
                ColumnSet::Simple,
            )
        })
        .await
        .unwrap();
    assert_eq!(state.project_id, Some(project));
    let report = sync(&db, &bus, &dav).await.unwrap();
    assert_eq!((report.pushed, report.pulled_new), (1, 1), "{report:?}");
    // The server's task arrived in the existing project, ours went up.
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM task_projects WHERE deleted_at IS NULL"
        )
        .await,
        1
    );
    assert!(dav.paths().len() == 2, "{:?}", dav.paths());
    assert!(row(&db, "Local only").await.href.is_some());
    assert_eq!(row(&db, "From server").await.state, "synced");

    // A missing project is refused.
    let missing = db
        .write(|conn| {
            configure(
                conn,
                1,
                Some((COLLECTION, "X")),
                Some(9999),
                ColumnSet::Simple,
            )
        })
        .await;
    assert!(missing.is_err());
}

/// Sends every request to the fake server except those for a collection whose
/// URL contains "broken", which are refused as if offline.
struct Routed<'a>(&'a FakeDav);

#[async_trait::async_trait]
impl Transport for Routed<'_> {
    async fn request(
        &self,
        method: &str,
        url: &str,
        depth: Option<&str>,
        extra: &[(&str, &str)],
        body: Option<String>,
    ) -> Result<DavResponse> {
        if url.contains("broken") {
            return Err(CoreError::Offline);
        }
        self.0.request(method, url, depth, extra, body).await
    }
}

const BROKEN: &str = "https://dav.example.com/cal/me/broken/";

#[tokio::test]
async fn several_lists_of_one_account_sync_apart_and_one_can_be_turned_off() {
    let (db, _dir, bus) = setup().await;
    let dav = FakeDav::new();
    dav.put_remote("a", &todo_text("a", "From server", "", now_ms()));

    let first = db
        .write(|c| add_list(c, 1, COLLECTION, "Shopping", None, ColumnSet::Simple))
        .await
        .unwrap();
    let second = db
        .write(|c| add_list(c, 1, BROKEN, "Broken", None, ColumnSet::Simple))
        .await
        .unwrap();
    assert_ne!(first.project_id, second.project_id);
    assert_ne!(first.id, second.id);
    let all = db.read(|c| get_states(c, 1)).await.unwrap();
    assert_eq!(all.len(), 2);
    assert!(all.iter().all(|state| state.enabled));

    // The list that fails does not stop the other, and keeps its own error.
    let result = sync_account_tasks(&db, &bus, &Routed(&dav), 1).await;
    assert!(result.is_err());
    assert!(!row(&db, "From server").await.deleted);
    let all = db.read(|c| get_states(c, 1)).await.unwrap();
    let by_url = |url: &str| all.iter().find(|s| s.collection_url == url).unwrap();
    assert!(by_url(COLLECTION).last_error.is_none());
    assert!(by_url(COLLECTION).last_synced_at.is_some());
    assert!(by_url(BROKEN).last_error.is_some());

    // Turning the broken list off leaves the other one syncing without error.
    db.write(|c| remove_list(c, 1, BROKEN)).await.unwrap();
    sync_account_tasks(&db, &bus, &Routed(&dav), 1)
        .await
        .unwrap();
    let all = db.read(|c| get_states(c, 1)).await.unwrap();
    assert!(by_url_enabled(&all, COLLECTION));
    assert!(!by_url_enabled(&all, BROKEN));

    // The old single-list call still replaces: the other list is dropped.
    db.write(|c| configure(c, 1, Some((BROKEN, "Broken")), None, ColumnSet::Simple))
        .await
        .unwrap();
    let all = db.read(|c| get_states(c, 1)).await.unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].collection_url, BROKEN);
    assert!(all[0].enabled);
}

fn by_url_enabled(all: &[TaskSyncState], url: &str) -> bool {
    all.iter()
        .find(|state| state.collection_url == url)
        .is_some_and(|state| state.enabled)
}

#[tokio::test]
async fn one_project_serves_one_list_only() {
    let (db, _dir, _bus) = setup().await;
    let project = db
        .write(|c| {
            let mut store = SqliteTaskStore::new(c);
            Ok(store.create_project_with("Mine", "", ColumnSet::Simple)?.id)
        })
        .await
        .unwrap();
    db.write(move |c| add_list(c, 1, COLLECTION, "One", Some(project), ColumnSet::Simple))
        .await
        .unwrap();
    let taken = db
        .write(move |c| add_list(c, 1, BROKEN, "Two", Some(project), ColumnSet::Simple))
        .await;
    assert!(taken.is_err());
    // The same list may be chosen again for the same project.
    db.write(move |c| add_list(c, 1, COLLECTION, "One", Some(project), ColumnSet::Simple))
        .await
        .unwrap();
}

/// Mark a task done as the board does, without the sync knowing yet.
async fn finish(db: &Db, id: i64) {
    db.write(move |conn| {
        conn.execute(
            "UPDATE tasks SET completed_at = 1, percent = 100, sync_state = 'dirty',
                 updated_at = updated_at + 1000,
                 column_id = (SELECT id FROM task_columns c WHERE c.project_id = tasks.project_id
                              AND c.kind = 'done')
             WHERE id = ?1",
            [id],
        )?;
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn finishing_a_repeating_task_moves_the_series_on_instead_of_ending_it() {
    let (db, _dir, bus) = setup().await;
    let dav = FakeDav::new();
    let path = dav.put_remote(
        "water",
        &todo_text(
            "water",
            "Water plants",
            "DTSTART:20260105T090000Z\r\nDUE:20260105T170000Z\r\nRRULE:FREQ=WEEKLY;COUNT=3\r\n\
             EXDATE:20260112T090000Z\r\n",
            utc("2026-01-01T00:00:00"),
        ),
    );
    connect(&db, COLLECTION, "Home").await;
    sync(&db, &bus, &dav).await.unwrap();

    finish(&db, row(&db, "Water plants").await.id).await;
    let report = sync(&db, &bus, &dav).await.unwrap();
    assert!(report.failures.is_empty(), "{report:?}");
    // The 12th is excluded, so the next round is the 19th.
    let body = dav.body_of(&path).unwrap();
    assert!(body.contains("DTSTART:20260119T090000Z"), "{body}");
    assert!(body.contains("DUE:20260119T170000Z"), "{body}");
    assert!(body.contains("RRULE:FREQ=WEEKLY;COUNT=1"), "{body}");
    assert!(body.contains("STATUS:NEEDS-ACTION"), "{body}");
    assert!(!body.contains("COMPLETED:"), "{body}");
    let task = row(&db, "Water plants").await;
    assert_eq!(task.completed, None);
    assert_eq!(task.due, Some(utc("2026-01-19T17:00:00")));
    assert_eq!(
        (task.kind.as_str(), task.state.as_str()),
        ("inbox", "synced")
    );

    // That was the last one: finishing it ends the series.
    finish(&db, task.id).await;
    sync(&db, &bus, &dav).await.unwrap();
    let body = dav.body_of(&path).unwrap();
    assert!(body.contains("STATUS:COMPLETED"), "{body}");
    assert!(row(&db, "Water plants").await.completed.is_some());
}
