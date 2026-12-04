//! Microsoft To Do over Microsoft Graph (`/me/todo/lists/{id}/tasks`), the
//! Microsoft 365 side of the optional task sync (`tasks::remote_sync`).
//!
//! Reads use the list's `tasks/delta` (an expired link starts over), checklist
//! items are separate requests, and a task is changed with `PATCH`. To Do has
//! no conditional update, so the sync pulls before it pushes. Traffic goes
//! through the account's [`GraphMail`] client: the configured Graph host only,
//! bounded bodies, the account's proxy, tokens never logged.
//!
//! Needs the `Tasks.ReadWrite` permission, which the default scopes do not
//! ask for: a refusal says so instead of failing silently.

use super::client::{GraphMail, status_error};
use crate::error::{CoreError, Result};
use crate::tasks::remote_sync::{
    Importance, Pull, RemoteList, RemoteStatus, RemoteTask, RemoteTasks, Update,
};
use async_trait::async_trait;
use chrono::{DateTime, NaiveDateTime, Utc};
use reqwest::Method;
use serde_json::{Value, json};

const MAX_PAGES: usize = 500;
/// Checklists read per pull; a bigger first pull leaves the rest for when
/// those tasks change.
const MAX_CHECKLIST_READS: usize = 300;
const MAX_CHECKLIST_ITEMS: usize = 100;
const MAX_TEXT_CHARS: usize = 500;

/// A refusal that means the sign-in lacks the To Do permission.
fn todo_error(error: CoreError) -> CoreError {
    match error {
        CoreError::Other(message) if message.contains("denied this request") => CoreError::Other(
            "Microsoft 365 did not allow access to To Do. The sign-in needs the Tasks.ReadWrite permission: add it to the scopes of the account (or to your app registration) and sign in again."
                .into(),
        ),
        other => other,
    }
}

fn parse_time(text: &str) -> Option<i64> {
    let text = text.trim();
    if let Ok(parsed) = DateTime::parse_from_rfc3339(text) {
        return Some(parsed.timestamp_millis());
    }
    // `2026-12-05T00:00:00.0000000` without a zone is UTC here.
    let head: String = text.chars().take(19).collect();
    NaiveDateTime::parse_from_str(&head, "%Y-%m-%dT%H:%M:%S")
        .ok()
        .map(|naive| naive.and_utc().timestamp_millis())
}

/// A Graph `dateTimeTimeZone`.
fn parse_zoned(value: &Value) -> Option<i64> {
    let text = value["dateTime"].as_str()?;
    let zone = value["timeZone"].as_str().unwrap_or("UTC").trim();
    let head: String = text.chars().take(19).collect();
    let naive = NaiveDateTime::parse_from_str(&head, "%Y-%m-%dT%H:%M:%S").ok()?;
    if zone.is_empty() || zone.eq_ignore_ascii_case("utc") || !super::zones::is_known(zone) {
        return Some(naive.and_utc().timestamp_millis());
    }
    super::zones::local_to_utc_ms(naive, zone).or_else(|| Some(naive.and_utc().timestamp_millis()))
}

fn zoned(ms: i64) -> Option<Value> {
    let at = DateTime::<Utc>::from_timestamp_millis(ms)?;
    Some(json!({
        "dateTime": at.format("%Y-%m-%dT%H:%M:%S.0000000").to_string(),
        "timeZone": "UTC",
    }))
}

/// The text of a task body; HTML is reduced to its text.
fn body_text(body: &Value) -> String {
    let content = body["content"].as_str().unwrap_or_default();
    if !body["contentType"]
        .as_str()
        .is_some_and(|kind| kind.eq_ignore_ascii_case("html"))
    {
        return content.trim().to_owned();
    }
    let mut out = String::new();
    let mut in_tag = false;
    let mut tag = String::new();
    for ch in content.chars() {
        match ch {
            '<' => {
                in_tag = true;
                tag.clear();
            }
            '>' if in_tag => {
                in_tag = false;
                let name = tag
                    .trim_start_matches('/')
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if matches!(name.as_str(), "br" | "p" | "div" | "li") && !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            _ if in_tag => tag.push(ch),
            _ => out.push(ch),
        }
    }
    out.replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
        .trim()
        .to_owned()
}

fn parse_task(value: &Value) -> Option<RemoteTask> {
    let id = value["id"].as_str()?.to_owned();
    if value.get("@removed").is_some() {
        return Some(RemoteTask {
            id,
            removed: true,
            ..RemoteTask::default()
        });
    }
    let status = match value["status"].as_str() {
        Some("completed") => RemoteStatus::Completed,
        Some("inProgress") => RemoteStatus::InProgress,
        _ => RemoteStatus::NotStarted,
    };
    let importance = Some(match value["importance"].as_str() {
        Some("high") => Importance::High,
        Some("low") => Importance::Low,
        _ => Importance::Normal,
    });
    Some(RemoteTask {
        id,
        etag: value["@odata.etag"].as_str().map(str::to_owned),
        title: value["title"].as_str().unwrap_or_default().to_owned(),
        notes: body_text(&value["body"]),
        status,
        due: parse_zoned(&value["dueDateTime"]),
        completed_at: parse_zoned(&value["completedDateTime"]),
        importance,
        updated_at: value["lastModifiedDateTime"].as_str().and_then(parse_time),
        checklist: None,
        removed: false,
    })
}

fn task_body(task: &RemoteTask, creating: bool) -> Value {
    let mut body = json!({
        "title": task.title,
        "body": { "content": task.notes, "contentType": "text" },
        "importance": match task.importance.unwrap_or_default() {
            Importance::High => "high",
            Importance::Low => "low",
            Importance::Normal => "normal",
        },
        "status": match task.status {
            RemoteStatus::Completed => "completed",
            RemoteStatus::InProgress => "inProgress",
            RemoteStatus::NotStarted => "notStarted",
        },
    });
    match task.due.and_then(zoned) {
        Some(due) => body["dueDateTime"] = due,
        // A cleared due date must be said; a new task simply has none.
        None if !creating => body["dueDateTime"] = Value::Null,
        None => {}
    }
    if task.status == RemoteStatus::Completed
        && let Some(done) = task.completed_at.and_then(zoned)
    {
        body["completedDateTime"] = done;
    }
    body
}

impl GraphMail {
    async fn todo_json(
        &self,
        method: Method,
        url: url::Url,
        body: Option<&Value>,
    ) -> Result<Value> {
        self.json(method, url, body, &[]).await.map_err(todo_error)
    }

    /// The checklist of one task: `(item id, text, checked)`.
    async fn todo_checklist(
        &self,
        list_id: &str,
        task_id: &str,
    ) -> Result<Vec<(String, String, bool)>> {
        let mut link =
            Some(self.endpoint(&["todo", "lists", list_id, "tasks", task_id, "checklistItems"]));
        let mut out = Vec::new();
        let mut pages = 0;
        while let Some(url) = link.take() {
            pages += 1;
            if pages > MAX_PAGES {
                return Err(CoreError::Network("too many checklist pages".into()));
            }
            let value = self.todo_json(Method::GET, url, None).await?;
            for item in value["value"].as_array().into_iter().flatten() {
                if let Some(id) = item["id"].as_str() {
                    out.push((
                        id.to_owned(),
                        item["displayName"].as_str().unwrap_or_default().to_owned(),
                        item["isChecked"].as_bool().unwrap_or(false),
                    ));
                }
            }
            if let Some(next) = value["@odata.nextLink"].as_str() {
                link = Some(self.trusted_link(next)?);
            }
            if out.len() > MAX_CHECKLIST_ITEMS * 4 {
                break;
            }
        }
        Ok(out)
    }

    /// Make the task's checklist equal to `items`: change, add and remove
    /// items in place.
    async fn todo_set_checklist(
        &self,
        list_id: &str,
        task_id: &str,
        items: &[(bool, String)],
    ) -> Result<()> {
        let existing = self.todo_checklist(list_id, task_id).await?;
        for (index, (checked, text)) in items.iter().enumerate() {
            let text: String = text.chars().take(MAX_TEXT_CHARS).collect();
            let body = json!({ "displayName": text, "isChecked": checked });
            match existing.get(index) {
                Some((_, old_text, old_checked)) if *old_text == text && old_checked == checked => {
                }
                Some((item_id, ..)) => {
                    let url = self.endpoint(&[
                        "todo",
                        "lists",
                        list_id,
                        "tasks",
                        task_id,
                        "checklistItems",
                        item_id,
                    ]);
                    self.todo_json(Method::PATCH, url, Some(&body)).await?;
                }
                None => {
                    let url = self.endpoint(&[
                        "todo",
                        "lists",
                        list_id,
                        "tasks",
                        task_id,
                        "checklistItems",
                    ]);
                    self.todo_json(Method::POST, url, Some(&body)).await?;
                }
            }
        }
        for (item_id, ..) in existing.iter().skip(items.len()) {
            let url = self.endpoint(&[
                "todo",
                "lists",
                list_id,
                "tasks",
                task_id,
                "checklistItems",
                item_id,
            ]);
            match self.todo_json(Method::DELETE, url, None).await {
                Ok(_) | Err(CoreError::NotFound(_)) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    async fn todo_delta_pages(
        &self,
        list_id: &str,
        link: Option<&str>,
    ) -> Result<Option<(Vec<Value>, String)>> {
        let mut url = match link {
            Some(link) => self.trusted_link(link)?,
            None => self.endpoint(&["todo", "lists", list_id, "tasks", "delta"]),
        };
        let mut tasks = Vec::new();
        for _ in 0..MAX_PAGES {
            let raw = self
                .send(
                    Method::GET,
                    url.clone(),
                    None,
                    &[("Prefer", "odata.maxpagesize=100")],
                    16 * 1024 * 1024,
                    false,
                )
                .await?;
            if raw.status == 410 && link.is_some() {
                return Ok(None);
            }
            if !(200..300).contains(&raw.status) {
                return Err(todo_error(status_error(raw.status, &raw.body)));
            }
            let value: Value = serde_json::from_slice(&raw.body).map_err(|error| {
                CoreError::Network(format!("Microsoft Graph reply was not JSON: {error}"))
            })?;
            tasks.extend(value["value"].as_array().cloned().unwrap_or_default());
            if let Some(next) = value["@odata.nextLink"].as_str() {
                url = self.trusted_link(next)?;
            } else if let Some(delta) = value["@odata.deltaLink"].as_str() {
                self.trusted_link(delta)?;
                return Ok(Some((tasks, delta.to_owned())));
            } else {
                return Err(CoreError::Network(
                    "Microsoft Graph ended the task list without a delta link".into(),
                ));
            }
        }
        Err(CoreError::Network("too many task pages".into()))
    }
}

#[async_trait]
impl RemoteTasks for GraphMail {
    async fn lists(&self) -> Result<Vec<RemoteList>> {
        let mut link = Some(self.endpoint(&["todo", "lists"]));
        let mut out = Vec::new();
        let mut pages = 0;
        while let Some(url) = link.take() {
            pages += 1;
            if pages > MAX_PAGES {
                return Err(CoreError::Network("too many task list pages".into()));
            }
            let value = self.todo_json(Method::GET, url, None).await?;
            for list in value["value"].as_array().into_iter().flatten() {
                if let Some(id) = list["id"].as_str() {
                    out.push(RemoteList {
                        id: id.to_owned(),
                        name: list["displayName"].as_str().unwrap_or("Tasks").to_owned(),
                    });
                }
            }
            if let Some(next) = value["@odata.nextLink"].as_str() {
                link = Some(self.trusted_link(next)?);
            }
        }
        Ok(out)
    }

    async fn pull(&self, list_id: &str, token: Option<&str>) -> Result<Pull> {
        let (values, delta, full) = match self.todo_delta_pages(list_id, token).await? {
            Some((values, delta)) => (values, delta, token.is_none()),
            None => {
                let (values, delta) = self
                    .todo_delta_pages(list_id, None)
                    .await?
                    .ok_or_else(|| CoreError::Network("task delta did not start".into()))?;
                (values, delta, true)
            }
        };
        let mut tasks: Vec<RemoteTask> = values.iter().filter_map(parse_task).collect();
        for (reads, task) in tasks.iter_mut().filter(|task| !task.removed).enumerate() {
            if reads >= MAX_CHECKLIST_READS {
                break;
            }
            let items = self.todo_checklist(list_id, &task.id).await?;
            task.checklist = Some(
                items
                    .into_iter()
                    .take(MAX_CHECKLIST_ITEMS)
                    .map(|(_, text, checked)| (checked, text))
                    .collect(),
            );
        }
        Ok(Pull {
            tasks,
            token: Some(delta),
            full,
        })
    }

    async fn get(&self, list_id: &str, id: &str) -> Result<Option<RemoteTask>> {
        let url = self.endpoint(&["todo", "lists", list_id, "tasks", id]);
        match self.todo_json(Method::GET, url, None).await {
            Ok(value) => {
                let mut task = parse_task(&value);
                if let Some(task) = task.as_mut() {
                    let items = self.todo_checklist(list_id, id).await?;
                    task.checklist = Some(
                        items
                            .into_iter()
                            .map(|(_, text, checked)| (checked, text))
                            .collect(),
                    );
                }
                Ok(task)
            }
            Err(CoreError::NotFound(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn create(&self, list_id: &str, task: &RemoteTask) -> Result<RemoteTask> {
        let url = self.endpoint(&["todo", "lists", list_id, "tasks"]);
        let value = self
            .todo_json(Method::POST, url, Some(&task_body(task, true)))
            .await?;
        let mut made = parse_task(&value).ok_or_else(|| {
            CoreError::Network("Microsoft Graph made a task without an id".into())
        })?;
        if let Some(items) = &task.checklist
            && !items.is_empty()
        {
            self.todo_set_checklist(list_id, &made.id, items).await?;
        }
        made.checklist = task.checklist.clone();
        Ok(made)
    }

    async fn update(
        &self,
        list_id: &str,
        id: &str,
        _etag: Option<&str>,
        task: &RemoteTask,
    ) -> Result<Update> {
        let url = self.endpoint(&["todo", "lists", list_id, "tasks", id]);
        let value = match self
            .todo_json(Method::PATCH, url, Some(&task_body(task, false)))
            .await
        {
            Ok(value) => value,
            Err(CoreError::NotFound(_)) => return Ok(Update::Gone),
            Err(error) => return Err(error),
        };
        let mut done = parse_task(&value)
            .ok_or_else(|| CoreError::Network("Microsoft Graph answered without a task".into()))?;
        if let Some(items) = &task.checklist {
            match self.todo_set_checklist(list_id, id, items).await {
                Ok(()) => {}
                Err(CoreError::NotFound(_)) => return Ok(Update::Gone),
                Err(error) => return Err(error),
            }
        }
        done.checklist = task.checklist.clone();
        Ok(Update::Done(done))
    }

    async fn delete(&self, list_id: &str, id: &str) -> Result<()> {
        let url = self.endpoint(&["todo", "lists", list_id, "tasks", id]);
        match self.todo_json(Method::DELETE, url, None).await {
            Ok(_) | Err(CoreError::NotFound(_)) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests;
