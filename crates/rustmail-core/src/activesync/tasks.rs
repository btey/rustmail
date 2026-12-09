//! Optional task sync for ActiveSync accounts (EAS Tasks, code page 9),
//! as one more provider of `tasks::remote_sync`: off by default, each task
//! folder the user picks fills one project, pull first and then push, the
//! later change wins (`vtodo::resolve`).
//!
//! # Mapping
//! - `Subject` is the title, `AirSyncBase:Body` (plain text, 12.0 and later)
//!   the notes, `Complete` and `DateCompleted` the done state,
//!   `UtcDueDate` (else `DueDate`) the due date and `Importance` (0 low,
//!   1 normal, 2 high) the priority (1, none, 3).
//! - The protocol has no "in progress" state, no checklist and no change
//!   time; those stay as they are here. **Not synced:** reminders
//!   (`ReminderSet`, `ReminderTime`), categories, start dates and repeat
//!   rules. A **repeating** task is read like any task; a pull or a push
//!   never touches its `Recurrence`, so the series stays as the server has
//!   it, but completing it here sets `Complete` on the series (the server may
//!   end it instead of moving to the next date).
//! - A date of 4500 or later means "no date" (what Exchange stores).
//! - Both services keep a date and a time; a task made here carries midnight
//!   UTC for its due date.
//!
//! # Keys
//! The `Sync` key of a task folder is kept in `activesync_folders.sync_key`
//! as `"<base>|<current>"`. `base` is the key the sync engine saved after it
//! applied the last pull (the pull's `token`); `current` is the key after the
//! changes this computer sent since. The next pull uses `current` when `base`
//! is the engine's own token and the token otherwise, so a pull the engine did
//! not apply is read again (nothing is lost) and a push never leaves the
//! engine's token behind the server's.
//!
//! # Limits
//! No ETag exists: a `Change` the server answers with status 7 (conflict) is
//! not applied there; the task stays changed here and the next pull, which
//! settles it with the conflict rule, runs first on the next cycle. A task
//! created here whose answer was lost is created again (a duplicate).

use super::session::Session;
use super::store;
use super::wbxml::Node;
use crate::accounts::secrets::CredentialStoreHandle;
use crate::db::Db;
use crate::error::{CoreError, Result};
use crate::models::AccountConfig;
use crate::tasks::remote_sync::{
    Importance, Pull, RemoteList, RemoteStatus, RemoteTask, RemoteTasks, Update,
};
use async_trait::async_trait;
use chrono::{DateTime, Datelike, NaiveDate, NaiveDateTime, Utc};
use std::collections::HashMap;
use tokio::sync::Mutex;

/// Folder types of task folders: the default one and user-made ones.
const TASK_FOLDER_TYPES: [i64; 2] = [7, 15];
/// Tasks asked for in one window.
const WINDOW: usize = 100;
/// Most windows one pull reads, and so at most `WINDOW * MAX_PAGES` tasks.
const MAX_PAGES: usize = 200;

/// The provider name stored in `task_remote_sync`.
pub const PROVIDER: &str = crate::tasks::remote_sync::PROVIDER_ACTIVESYNC;

/// The task client of one account for one sync cycle.
pub struct EasTasks {
    account_id: i64,
    db: Db,
    inner: Mutex<Inner>,
}

struct Inner {
    session: Session,
    connected: bool,
    /// Per folder: the key the engine will save and the key now.
    keys: HashMap<String, (String, String)>,
}

impl EasTasks {
    pub async fn open(
        db: Db,
        credentials: &CredentialStoreHandle,
        config: &AccountConfig,
    ) -> Result<Self> {
        let params = super::sync::client_params(credentials, config).await?;
        let session = Session::open(db.clone(), config.id, params).await?;
        Ok(Self {
            account_id: config.id,
            db,
            inner: Mutex::new(Inner {
                session,
                connected: false,
                keys: HashMap::new(),
            }),
        })
    }
}

async fn connect(inner: &mut Inner) -> Result<()> {
    if !inner.connected {
        inner.session.connect().await?;
        inner.connected = true;
    }
    Ok(())
}

fn status_error(status: &str) -> CoreError {
    CoreError::Network(match status {
        "12" => "The server changed its folder list; the folders are read again next time.".into(),
        "5" | "16" => "The server could not sync the tasks now; it will try again.".into(),
        other => format!(
            "The server could not sync the tasks (Sync status {}).",
            if other.is_empty() { "?" } else { other }
        ),
    })
}

fn sync_request(
    version: &str,
    folder_id: &str,
    key: &str,
    pull: bool,
    commands: Option<Node>,
) -> Node {
    let mut collection = Node::el("AirSync", "Collection");
    if super::quirks::sync_needs_class(version) {
        collection.push(Node::text("AirSync", "Class", "Tasks"));
    }
    collection.push(Node::text("AirSync", "SyncKey", key));
    collection.push(Node::text("AirSync", "CollectionId", folder_id));
    if key != "0" {
        collection.push(Node::text(
            "AirSync",
            "GetChanges",
            if pull { "1" } else { "0" },
        ));
        if pull {
            collection.push(Node::text("AirSync", "WindowSize", WINDOW.to_string()));
            if super::quirks::supports_body_preference(version) {
                collection.push(
                    Node::el("AirSync", "Options").with(
                        Node::el("AirSyncBase", "BodyPreference")
                            .with(Node::text("AirSyncBase", "Type", "1"))
                            .with(Node::text("AirSyncBase", "TruncationSize", "65536")),
                    ),
                );
            }
        }
    }
    if let Some(commands) = commands {
        collection.push(commands);
    }
    Node::el("AirSync", "Sync").with(Node::el("AirSync", "Collections").with(collection))
}

struct Answer<'a> {
    status: String,
    key: Option<String>,
    more: bool,
    commands: Option<&'a Node>,
    responses: Option<&'a Node>,
}

fn read_answer(answer: Option<&Node>) -> Result<Answer<'_>> {
    let answer =
        answer.ok_or_else(|| CoreError::Network("The server sent an empty Sync answer.".into()))?;
    if !answer.is("AirSync", "Sync") {
        return Err(CoreError::Network(
            "The Sync answer is not a Sync document.".into(),
        ));
    }
    if let Some(status) = answer.child_text("AirSync", "Status")
        && status != "1"
    {
        return Err(CoreError::Network(format!(
            "The server refused the task sync (Sync status {status})."
        )));
    }
    let collection = answer
        .child("AirSync", "Collections")
        .and_then(|collections| collections.child("AirSync", "Collection"))
        .ok_or_else(|| CoreError::Network("The Sync answer names no collection.".into()))?;
    Ok(Answer {
        status: collection
            .child_text("AirSync", "Status")
            .unwrap_or("")
            .to_owned(),
        key: collection
            .child_text("AirSync", "SyncKey")
            .filter(|key| !key.is_empty())
            .map(str::to_owned),
        more: collection.child("AirSync", "MoreAvailable").is_some(),
        commands: collection.child("AirSync", "Commands"),
        responses: collection.child("AirSync", "Responses"),
    })
}

// ------------------------------------------------------------------ dates ---

/// A date as EAS sends it ("2026-12-04T00:00:00.000Z", or the compact
/// "20261204T000000Z"), in milliseconds; "no date" values give `None`.
pub fn parse_date(text: &str) -> Option<i64> {
    let text = text.trim().trim_end_matches('Z');
    let moment = ["%Y-%m-%dT%H:%M:%S%.f", "%Y%m%dT%H%M%S", "%Y-%m-%dT%H:%M:%S"]
        .iter()
        .find_map(|format| NaiveDateTime::parse_from_str(text, format).ok())
        .or_else(|| {
            NaiveDate::parse_from_str(text, "%Y-%m-%d")
                .ok()
                .and_then(|date| date.and_hms_opt(0, 0, 0))
        })?;
    // Exchange stores "no date" as the year 4501.
    if moment.and_utc().timestamp() < 0 || moment.date().year() >= 4500 {
        return None;
    }
    Some(moment.and_utc().timestamp_millis())
}

pub fn format_date(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .unwrap_or_default()
        .format("%Y-%m-%dT%H:%M:%S.000Z")
        .to_string()
}

// -------------------------------------------------------------- the mapping ---

/// The task a `Add` / `Change` (or the `ApplicationData` inside it) holds.
pub fn task_from_data(id: &str, data: &Node) -> RemoteTask {
    let text = |name: &str| data.child_text("Tasks", name).unwrap_or("").trim();
    let notes = data
        .child("AirSyncBase", "Body")
        .and_then(|body| body.child_text("AirSyncBase", "Data"))
        .unwrap_or("")
        .to_owned();
    let completed = text("Complete") == "1";
    let due = [text("UtcDueDate"), text("DueDate")]
        .into_iter()
        .filter(|value| !value.is_empty())
        .find_map(parse_date);
    RemoteTask {
        id: id.to_owned(),
        etag: None,
        title: text("Subject").to_owned(),
        notes,
        status: if completed {
            RemoteStatus::Completed
        } else {
            RemoteStatus::NotStarted
        },
        due,
        completed_at: completed
            .then(|| parse_date(text("DateCompleted")))
            .flatten(),
        importance: match text("Importance") {
            "0" => Some(Importance::Low),
            "1" => Some(Importance::Normal),
            "2" => Some(Importance::High),
            _ => None,
        },
        updated_at: None,
        checklist: None,
        removed: false,
    }
}

/// `ApplicationData` for `task`. A `Change` also says what is empty, so a
/// cleared date or note is cleared on the server; an `Add` leaves it out.
pub fn application_data(task: &RemoteTask, version: &str, is_change: bool) -> Node {
    let mut data = Node::el("AirSync", "ApplicationData");
    data.push(Node::text("Tasks", "Subject", &task.title));
    data.push(Node::text(
        "Tasks",
        "Importance",
        match task.importance.unwrap_or_default() {
            Importance::Low => "0",
            Importance::Normal => "1",
            Importance::High => "2",
        },
    ));
    let done = task.status == RemoteStatus::Completed;
    data.push(Node::text(
        "Tasks",
        "Complete",
        if done { "1" } else { "0" },
    ));
    match (done, task.completed_at) {
        (true, Some(at)) => data.push(Node::text("Tasks", "DateCompleted", format_date(at))),
        _ if is_change => data.push(Node::el("Tasks", "DateCompleted")),
        _ => {}
    }
    match task.due {
        Some(due) => {
            data.push(Node::text("Tasks", "DueDate", format_date(due)));
            data.push(Node::text("Tasks", "UtcDueDate", format_date(due)));
        }
        None if is_change => {
            data.push(Node::el("Tasks", "DueDate"));
            data.push(Node::el("Tasks", "UtcDueDate"));
        }
        None => {}
    }
    if super::quirks::supports_body_preference(version) && (is_change || !task.notes.is_empty()) {
        data.push(
            Node::el("AirSyncBase", "Body")
                .with(Node::text("AirSyncBase", "Type", "1"))
                .with(Node::text(
                    "AirSyncBase",
                    "EstimatedDataSize",
                    task.notes.len().to_string(),
                ))
                .with(Node::text("AirSyncBase", "Data", &task.notes)),
        );
    }
    data
}

// ----------------------------------------------------------------- the keys ---

fn split_key(stored: &str) -> Option<(&str, &str)> {
    stored.split_once('|')
}

/// The key a pull starts from (see the module docs).
pub fn start_key(stored: &str, token: Option<&str>) -> String {
    let token = token.unwrap_or("0");
    match split_key(stored) {
        Some((base, current)) if base == token && !current.is_empty() => current.to_owned(),
        _ => token.to_owned(),
    }
}

impl EasTasks {
    async fn stored_key(&self, folder_id: &str) -> Result<String> {
        let (account_id, folder_id) = (self.account_id, folder_id.to_owned());
        self.db
            .read(move |conn| {
                Ok(store::folders(conn, account_id)?
                    .into_iter()
                    .find(|folder| folder.server_id == folder_id)
                    .map(|folder| folder.sync_key))
            })
            .await?
            .ok_or_else(|| CoreError::NotFound("this task folder (choose the list again)".into()))
    }

    async fn save_key(&self, folder_id: &str, base: &str, current: &str) -> Result<()> {
        let (account_id, folder_id, value) = (
            self.account_id,
            folder_id.to_owned(),
            format!("{base}|{current}"),
        );
        self.db
            .write(move |conn| store::save_folder_key(conn, account_id, &folder_id, &value))
            .await
    }
}

// ------------------------------------------------------------- the provider ---

#[async_trait]
impl RemoteTasks for EasTasks {
    async fn lists(&self) -> Result<Vec<RemoteList>> {
        let mut inner = self.inner.lock().await;
        connect(&mut inner).await?;
        inner.session.folder_sync().await?;
        Ok(inner
            .session
            .folders()
            .await?
            .into_iter()
            .filter(|folder| TASK_FOLDER_TYPES.contains(&folder.folder_type))
            .map(|folder| RemoteList {
                id: folder.server_id,
                name: folder.display_name,
            })
            .collect())
    }

    async fn pull(&self, list_id: &str, token: Option<&str>) -> Result<Pull> {
        let stored = self.stored_key(list_id).await?;
        let mut inner = self.inner.lock().await;
        connect(&mut inner).await?;
        let mut key = start_key(&stored, token);
        let mut full = key == "0";
        let mut tasks: Vec<RemoteTask> = Vec::new();
        let mut resets = 0;
        let mut pages = 0;
        loop {
            let version = inner.session.client.version().to_owned();
            if key == "0" {
                // The first request only hands out a key; the tasks follow.
                let request = sync_request(&version, list_id, "0", false, None);
                let answer = inner.session.run("Sync", Some(&request)).await?;
                let page = read_answer(answer.as_ref())?;
                if page.status != "1" {
                    return Err(status_error(&page.status));
                }
                key = page
                    .key
                    .ok_or_else(|| CoreError::Network("The Sync answer has no sync key.".into()))?;
                full = true;
            }
            if pages >= MAX_PAGES {
                break;
            }
            pages += 1;
            let request = sync_request(&version, list_id, &key, true, None);
            let answer = inner.session.run("Sync", Some(&request)).await?;
            let page = read_answer(answer.as_ref())?;
            match page.status.as_str() {
                "1" => {}
                // The key is not known: start again, everything comes anew.
                "3" if resets == 0 => {
                    resets += 1;
                    key = "0".into();
                    tasks.clear();
                    pages = 0;
                    continue;
                }
                other => return Err(status_error(other)),
            }
            if let Some(commands) = page.commands {
                for command in &commands.children {
                    let id = command.child_text("AirSync", "ServerId").unwrap_or("");
                    if id.is_empty() {
                        continue;
                    }
                    if command.is("AirSync", "Add") || command.is("AirSync", "Change") {
                        if let Some(data) = command.child("AirSync", "ApplicationData") {
                            tasks.push(task_from_data(id, data));
                        }
                    } else if command.is("AirSync", "Delete") || command.is("AirSync", "SoftDelete")
                    {
                        tasks.push(RemoteTask {
                            id: id.to_owned(),
                            removed: true,
                            ..RemoteTask::default()
                        });
                    }
                }
            }
            if let Some(next) = page.key {
                key = next;
            }
            if !page.more {
                break;
            }
        }
        // Whatever the engine saves from here on starts at this key.
        inner
            .keys
            .insert(list_id.to_owned(), (key.clone(), key.clone()));
        Ok(Pull {
            tasks,
            token: Some(key),
            full: full && pages < MAX_PAGES,
        })
    }

    async fn get(&self, _list_id: &str, _id: &str) -> Result<Option<RemoteTask>> {
        // `Sync` cannot read one task, and `update` never reports a conflict
        // (see the module docs), so the engine never asks.
        Ok(None)
    }

    async fn create(&self, list_id: &str, task: &RemoteTask) -> Result<RemoteTask> {
        let client_id = format!("rm{:016x}", rand::random::<u64>());
        let command = |version: &str| {
            Node::el("AirSync", "Commands").with(
                Node::el("AirSync", "Add")
                    .with(Node::text("AirSync", "ClientId", &client_id))
                    .with(application_data(task, version, false)),
            )
        };
        let response = self
            .push(list_id, command, |responses| {
                let add = responses.child("AirSync", "Add")?;
                Some((
                    add.child_text("AirSync", "Status").unwrap_or("").to_owned(),
                    add.child_text("AirSync", "ServerId").map(str::to_owned),
                ))
            })
            .await?;
        match response {
            (status, Some(id)) if status == "1" => Ok(RemoteTask { id, ..task.clone() }),
            (status, _) => Err(CoreError::Network(format!(
                "The server refused to create the task (Sync status {status})."
            ))),
        }
    }

    async fn update(
        &self,
        list_id: &str,
        id: &str,
        _etag: Option<&str>,
        task: &RemoteTask,
    ) -> Result<Update> {
        let command = |version: &str| {
            Node::el("AirSync", "Commands").with(
                Node::el("AirSync", "Change")
                    .with(Node::text("AirSync", "ServerId", id))
                    .with(application_data(task, version, true)),
            )
        };
        let (status, _) = self
            .push(list_id, command, |responses| {
                let change = responses.child("AirSync", "Change")?;
                Some((
                    change
                        .child_text("AirSync", "Status")
                        .unwrap_or("")
                        .to_owned(),
                    None,
                ))
            })
            .await?;
        match status.as_str() {
            // No `Responses` entry means the change was taken.
            "1" | "" => Ok(Update::Done(RemoteTask {
                id: id.to_owned(),
                ..task.clone()
            })),
            "8" => Ok(Update::Gone),
            "7" => Err(CoreError::Network(
                "The task changed on the server meanwhile (Sync status 7); it is merged on the \
                 next sync."
                    .into(),
            )),
            other => Err(CoreError::Network(format!(
                "The server refused the change (Sync status {other})."
            ))),
        }
    }

    async fn delete(&self, list_id: &str, id: &str) -> Result<()> {
        let command = |_: &str| {
            Node::el("AirSync", "Commands")
                .with(Node::el("AirSync", "Delete").with(Node::text("AirSync", "ServerId", id)))
        };
        let (status, _) = self
            .push(list_id, command, |responses| {
                let delete = responses.child("AirSync", "Delete")?;
                Some((
                    delete
                        .child_text("AirSync", "Status")
                        .unwrap_or("")
                        .to_owned(),
                    None,
                ))
            })
            .await?;
        match status.as_str() {
            // 8: it is gone already.
            "1" | "8" | "" => Ok(()),
            other => Err(CoreError::Network(format!(
                "The server refused to delete the task (Sync status {other})."
            ))),
        }
    }
}

impl EasTasks {
    /// Send one command with the folder's current key, keep the new key and
    /// read the answer for it with `pick` (`None` there means "no entry",
    /// reported as an empty status).
    async fn push(
        &self,
        list_id: &str,
        commands: impl Fn(&str) -> Node,
        pick: impl Fn(&Node) -> Option<(String, Option<String>)>,
    ) -> Result<(String, Option<String>)> {
        let mut inner = self.inner.lock().await;
        connect(&mut inner).await?;
        let (base, current) = inner.keys.get(list_id).cloned().ok_or_else(|| {
            CoreError::Other("the task folder was not read before it was changed".into())
        })?;
        let version = inner.session.client.version().to_owned();
        let request = sync_request(&version, list_id, &current, false, Some(commands(&version)));
        let answer = inner.session.run("Sync", Some(&request)).await?;
        let page = read_answer(answer.as_ref())?;
        match page.status.as_str() {
            "1" => {}
            "3" => {
                // Forget the key: the next pull starts again.
                inner.keys.remove(list_id);
                self.save_key(list_id, "0", "0").await?;
                return Err(status_error("3"));
            }
            other => return Err(status_error(other)),
        }
        let new_key = page
            .key
            .ok_or_else(|| CoreError::Network("The Sync answer has no sync key.".into()))?;
        inner
            .keys
            .insert(list_id.to_owned(), (base.clone(), new_key.clone()));
        self.save_key(list_id, &base, &new_key).await?;
        Ok(page
            .responses
            .and_then(pick)
            .unwrap_or((String::new(), None)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn dates_are_read_in_both_forms_and_no_date_is_none() {
        let expected = Utc
            .with_ymd_and_hms(2026, 12, 4, 0, 0, 0)
            .unwrap()
            .timestamp_millis();
        assert_eq!(parse_date("2026-12-04T00:00:00.000Z"), Some(expected));
        assert_eq!(parse_date("20261204T000000Z"), Some(expected));
        assert_eq!(parse_date("2026-12-04"), Some(expected));
        assert_eq!(parse_date("4501-01-01T00:00:00.000Z"), None);
        assert_eq!(parse_date("4500-09-01T00:00:00.000Z"), None);
        assert_eq!(parse_date(""), None);
        assert_eq!(parse_date("tomorrow"), None);
        assert_eq!(format_date(expected), "2026-12-04T00:00:00.000Z");
    }

    #[test]
    fn a_task_is_read_from_its_application_data() {
        let data = Node::el("AirSync", "ApplicationData")
            .with(Node::text("Tasks", "Subject", "Pay rent"))
            .with(Node::text("Tasks", "Importance", "2"))
            .with(Node::text("Tasks", "Complete", "1"))
            .with(Node::text(
                "Tasks",
                "DateCompleted",
                "2026-12-02T10:00:00.000Z",
            ))
            .with(Node::text(
                "Tasks",
                "UtcDueDate",
                "2026-12-03T00:00:00.000Z",
            ))
            .with(
                Node::el("AirSyncBase", "Body")
                    .with(Node::text("AirSyncBase", "Type", "1"))
                    .with(Node::text("AirSyncBase", "Data", "By bank transfer")),
            );
        let task = task_from_data("7", &data);
        assert_eq!(task.title, "Pay rent");
        assert_eq!(task.notes, "By bank transfer");
        assert_eq!(task.status, RemoteStatus::Completed);
        assert_eq!(task.importance, Some(Importance::High));
        assert_eq!(task.due, parse_date("2026-12-03T00:00:00.000Z"));
        assert_eq!(task.completed_at, parse_date("2026-12-02T10:00:00.000Z"));
        assert!(!task.removed && task.checklist.is_none() && task.updated_at.is_none());
    }

    #[test]
    fn a_change_clears_what_is_empty_and_an_add_leaves_it_out() {
        let task = RemoteTask {
            title: "x".into(),
            ..RemoteTask::default()
        };
        let add = application_data(&task, "14.1", false);
        assert!(add.child("Tasks", "DueDate").is_none());
        assert!(add.child("AirSyncBase", "Body").is_none());
        let change = application_data(&task, "14.1", true);
        assert!(change.child("Tasks", "DueDate").is_some());
        assert!(change.child("Tasks", "UtcDueDate").is_some());
        assert!(change.child("Tasks", "DateCompleted").is_some());
        assert!(change.child("AirSyncBase", "Body").is_some());
        // Nothing about reminders, categories or repeating is ever sent.
        for name in ["ReminderSet", "Categories", "Recurrence"] {
            assert!(change.child("Tasks", name).is_none());
        }
    }

    #[test]
    fn the_pull_key_follows_the_engine_token() {
        // The engine applied the pull that ended at "k5"; we pushed since.
        assert_eq!(start_key("k5|k7", Some("k5")), "k7");
        // The engine did not save "k5" (the pull was not applied): read again.
        assert_eq!(start_key("k5|k7", Some("k3")), "k3");
        assert_eq!(start_key("k5|k7", None), "0");
        assert_eq!(start_key("0", Some("k3")), "k3");
        assert_eq!(start_key("", None), "0");
        assert_eq!(start_key("0|0", Some("0")), "0");
    }

    #[test]
    fn the_class_element_is_sent_for_version_12_only() {
        let twelve = sync_request("12.1", "5", "k1", true, None);
        let fourteen = sync_request("14.1", "5", "k1", true, None);
        let has_class = |request: &Node| {
            request
                .child("AirSync", "Collections")
                .and_then(|c| c.child("AirSync", "Collection"))
                .and_then(|c| c.child("AirSync", "Class"))
                .is_some()
        };
        assert!(has_class(&twelve));
        assert!(!has_class(&fourteen));
    }
}
