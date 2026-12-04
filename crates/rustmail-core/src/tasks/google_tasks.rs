//! Google Tasks (`tasks/v1`), the Gmail side of the optional task sync
//! (`remote_sync`).
//!
//! Reads ask for everything changed since the last pull (`updatedMin`, deleted
//! and hidden tasks included); a task is changed with `PATCH` and the etag in
//! `If-Match`. Google keeps only the date of a due date, has no importance
//! and no checklist (subtasks come as ordinary tasks and are never nested
//! again). Traffic goes to the Tasks API host only, bodies are bounded, the
//! account's proxy applies, tokens are never logged.
//!
//! Needs the `https://www.googleapis.com/auth/tasks` scope, which sign-in does
//! not ask for: a refusal is reported as [`CONSENT_NEEDED`], and
//! `Core::task_remote_grant_google` asks for it in the browser.

use super::remote_sync::{Pull, RemoteList, RemoteStatus, RemoteTask, RemoteTasks, Update};
use crate::error::{CoreError, Result};
use crate::exchange::client::AccessTokenSource;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reqwest::Method;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

pub const GOOGLE_TASKS_SCOPE: &str = "https://www.googleapis.com/auth/tasks";
pub const DEFAULT_BASE: &str = "https://tasks.googleapis.com/tasks/v1";
/// The message of the error that asks the user to allow Google Tasks.
pub const CONSENT_NEEDED: &str =
    "Google Tasks needs your permission. Choose “Allow Google Tasks” to grant it in your browser.";

const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_PAGES: usize = 500;
const MAX_ATTEMPTS: usize = 3;
const MAX_NOTES_CHARS: usize = 8_000;
const MAX_TITLE_CHARS: usize = 1_024;

pub struct GoogleTasks {
    http: reqwest::Client,
    base: url::Url,
    tokens: Arc<dyn AccessTokenSource>,
    retry_cap: Duration,
}

impl GoogleTasks {
    /// Build the client; inside `proxy_url::scoped` it goes through the
    /// account's proxy. `base` is the API root (tests pass a local server).
    pub fn new(base: &str, tokens: Arc<dyn AccessTokenSource>) -> Result<Self> {
        let base = url::Url::parse(base.trim_end_matches('/'))
            .map_err(|_| CoreError::Other("The Google Tasks URL is not valid.".into()))?;
        let builder = reqwest::Client::builder()
            .user_agent(concat!("Rustmail/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none());
        let builder = if crate::proxy_url::current().is_some() {
            crate::proxy_url::apply_scoped(builder)?
        } else {
            builder
        };
        let http = builder
            .build()
            .map_err(|error| CoreError::Network(format!("Google Tasks HTTP client: {error}")))?;
        Ok(Self {
            http,
            base,
            tokens,
            retry_cap: Duration::from_secs(30),
        })
    }

    pub fn with_retry_cap(mut self, cap: Duration) -> Self {
        self.retry_cap = cap;
        self
    }

    fn endpoint(&self, tail: &[&str]) -> url::Url {
        let mut url = self.base.clone();
        if let Ok(mut path) = url.path_segments_mut() {
            path.pop_if_empty();
            for segment in tail {
                path.push(segment);
            }
        }
        url
    }

    /// One request; `Ok` carries any status below 500 that is not a retry.
    async fn call(
        &self,
        method: Method,
        url: url::Url,
        body: Option<&Value>,
        if_match: Option<&str>,
    ) -> Result<(u16, Value)> {
        let mut refreshed = false;
        for attempt in 0..MAX_ATTEMPTS {
            let token = self.tokens.access_token().await?;
            let mut request = self
                .http
                .request(method.clone(), url.clone())
                .bearer_auth(&token);
            if let Some(etag) = if_match {
                request = request.header(reqwest::header::IF_MATCH, etag);
            }
            if let Some(body) = body {
                request = request
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(body.to_string());
            }
            let response = request.send().await.map_err(|error| {
                let error = error.without_url();
                if error.is_connect() || error.is_timeout() {
                    CoreError::Offline
                } else {
                    CoreError::Network(format!("Google Tasks request failed: {error}"))
                }
            })?;
            let status = response.status().as_u16();
            if status == 401 && !refreshed {
                refreshed = true;
                self.tokens.invalidate().await;
                continue;
            }
            if matches!(status, 429 | 500 | 502 | 503 | 504) && attempt + 1 < MAX_ATTEMPTS {
                let wait = response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.trim().parse::<u64>().ok())
                    .map_or_else(|| Duration::from_secs(1 << attempt), Duration::from_secs)
                    .min(self.retry_cap);
                tokio::time::sleep(wait).await;
                continue;
            }
            let bytes =
                crate::http_body::bytes(response, MAX_BODY_BYTES, "Google Tasks response").await?;
            let value = if bytes.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&bytes).unwrap_or(Value::Null)
            };
            return Ok((status, value));
        }
        Err(CoreError::NeedsReauth)
    }

    /// Like [`Self::call`], but any answer outside 2xx is an error.
    async fn ok(
        &self,
        method: Method,
        url: url::Url,
        body: Option<&Value>,
        if_match: Option<&str>,
    ) -> Result<Value> {
        let (status, value) = self.call(method, url, body, if_match).await?;
        if (200..300).contains(&status) {
            Ok(value)
        } else {
            Err(status_error(status, &value))
        }
    }
}

fn status_error(status: u16, body: &Value) -> CoreError {
    let reason = body
        .pointer("/error/errors/0/reason")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let message = body
        .pointer("/error/message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match status {
        401 => CoreError::NeedsReauth,
        403 if reason == "insufficientPermissions"
            || message.contains("insufficient authentication scopes")
            || message.contains("ACCESS_TOKEN_SCOPE_INSUFFICIENT") =>
        {
            CoreError::Auth(CONSENT_NEEDED.into())
        }
        403 if reason == "accessNotConfigured" || message.contains("has not been used") => {
            CoreError::Other(
                "The Google Tasks API is not enabled for this app's Google project.".into(),
            )
        }
        404 => CoreError::NotFound("Google task".into()),
        _ => CoreError::Network(format!(
            "Google Tasks returned {status}{}",
            if message.is_empty() {
                String::new()
            } else {
                format!(": {}", message.chars().take(200).collect::<String>())
            }
        )),
    }
}

fn parse_time(text: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(text.trim())
        .ok()
        .map(|at| at.timestamp_millis())
}

fn rfc3339(ms: i64) -> Option<String> {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .map(|at| at.format("%Y-%m-%dT%H:%M:%S.000Z").to_string())
}

/// Google's due date is a date: midnight UTC of the day.
fn due_text(ms: i64) -> Option<String> {
    let day = ms.div_euclid(86_400_000) * 86_400_000;
    rfc3339(day)
}

fn parse_task(value: &Value) -> Option<RemoteTask> {
    let id = value["id"].as_str()?.to_owned();
    if value["deleted"].as_bool().unwrap_or(false) {
        return Some(RemoteTask {
            id,
            removed: true,
            updated_at: value["updated"].as_str().and_then(parse_time),
            ..RemoteTask::default()
        });
    }
    let done = value["status"].as_str() == Some("completed");
    Some(RemoteTask {
        id,
        etag: value["etag"].as_str().map(str::to_owned),
        title: value["title"].as_str().unwrap_or_default().to_owned(),
        notes: value["notes"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_owned(),
        status: if done {
            RemoteStatus::Completed
        } else {
            RemoteStatus::NotStarted
        },
        due: value["due"].as_str().and_then(parse_time),
        completed_at: value["completed"].as_str().and_then(parse_time),
        importance: None,
        updated_at: value["updated"].as_str().and_then(parse_time),
        checklist: None,
        removed: false,
    })
}

fn task_body(task: &RemoteTask) -> Value {
    let done = task.status == RemoteStatus::Completed;
    json!({
        "title": task.title.chars().take(MAX_TITLE_CHARS).collect::<String>(),
        "notes": task.notes.chars().take(MAX_NOTES_CHARS).collect::<String>(),
        "status": if done { "completed" } else { "needsAction" },
        "due": task.due.and_then(due_text),
        "completed": if done { task.completed_at.and_then(rfc3339) } else { None },
    })
}

#[async_trait]
impl RemoteTasks for GoogleTasks {
    async fn lists(&self) -> Result<Vec<RemoteList>> {
        let mut page: Option<String> = None;
        let mut out = Vec::new();
        for _ in 0..MAX_PAGES {
            let mut url = self.endpoint(&["users", "@me", "lists"]);
            url.query_pairs_mut().append_pair("maxResults", "100");
            if let Some(token) = &page {
                url.query_pairs_mut().append_pair("pageToken", token);
            }
            let value = self.ok(Method::GET, url, None, None).await?;
            for list in value["items"].as_array().into_iter().flatten() {
                if let Some(id) = list["id"].as_str() {
                    out.push(RemoteList {
                        id: id.to_owned(),
                        name: list["title"].as_str().unwrap_or("Tasks").to_owned(),
                    });
                }
            }
            match value["nextPageToken"].as_str() {
                Some(next) if next.len() <= 16 * 1024 => page = Some(next.to_owned()),
                _ => return Ok(out),
            }
        }
        Err(CoreError::Network("too many task list pages".into()))
    }

    async fn pull(&self, list_id: &str, token: Option<&str>) -> Result<Pull> {
        let started = Utc::now();
        let mut page: Option<String> = None;
        let mut tasks = Vec::new();
        let mut newest: Option<(i64, String)> = None;
        for _ in 0..MAX_PAGES {
            let mut url = self.endpoint(&["lists", list_id, "tasks"]);
            {
                let mut query = url.query_pairs_mut();
                query
                    .append_pair("maxResults", "100")
                    .append_pair("showCompleted", "true")
                    .append_pair("showHidden", "true");
                if let Some(since) = token {
                    query
                        .append_pair("showDeleted", "true")
                        .append_pair("updatedMin", since);
                }
                if let Some(next) = &page {
                    query.append_pair("pageToken", next);
                }
            }
            let (status, value) = self.call(Method::GET, url, None, None).await?;
            if status == 400 && token.is_some() {
                // The saved time was refused: read everything again.
                return Box::pin(self.pull(list_id, None)).await;
            }
            if !(200..300).contains(&status) {
                return Err(status_error(status, &value));
            }
            for item in value["items"].as_array().into_iter().flatten() {
                if let Some(at) = item["updated"]
                    .as_str()
                    .and_then(|text| parse_time(text).map(|ms| (ms, text.to_owned())))
                    && newest.as_ref().is_none_or(|(best, _)| at.0 > *best)
                {
                    newest = Some(at);
                }
                if let Some(task) = parse_task(item) {
                    tasks.push(task);
                }
            }
            match value["nextPageToken"].as_str() {
                Some(next) if next.len() <= 16 * 1024 => page = Some(next.to_owned()),
                _ => {
                    // The next pull starts at the newest change seen (the
                    // task itself is skipped by its etag), or, for an empty
                    // list, a minute before this pull began.
                    let next = newest.map(|(_, text)| text).unwrap_or_else(|| {
                        (started - chrono::Duration::seconds(60))
                            .format("%Y-%m-%dT%H:%M:%S.000Z")
                            .to_string()
                    });
                    return Ok(Pull {
                        tasks,
                        token: Some(next),
                        full: token.is_none(),
                    });
                }
            }
        }
        Err(CoreError::Network("too many task pages".into()))
    }

    async fn get(&self, list_id: &str, id: &str) -> Result<Option<RemoteTask>> {
        let url = self.endpoint(&["lists", list_id, "tasks", id]);
        match self.ok(Method::GET, url, None, None).await {
            Ok(value) => Ok(parse_task(&value).filter(|task| !task.removed)),
            Err(CoreError::NotFound(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn create(&self, list_id: &str, task: &RemoteTask) -> Result<RemoteTask> {
        let url = self.endpoint(&["lists", list_id, "tasks"]);
        let value = self
            .ok(Method::POST, url, Some(&task_body(task)), None)
            .await?;
        parse_task(&value)
            .ok_or_else(|| CoreError::Network("Google Tasks made a task without an id".into()))
    }

    async fn update(
        &self,
        list_id: &str,
        id: &str,
        etag: Option<&str>,
        task: &RemoteTask,
    ) -> Result<Update> {
        let url = self.endpoint(&["lists", list_id, "tasks", id]);
        let (status, value) = self
            .call(Method::PATCH, url, Some(&task_body(task)), etag)
            .await?;
        match status {
            200..=299 => parse_task(&value)
                .filter(|task| !task.removed)
                .map(Update::Done)
                .ok_or_else(|| CoreError::Network("Google Tasks answered without a task".into())),
            412 => Ok(Update::Conflict),
            404 | 410 => Ok(Update::Gone),
            _ => Err(status_error(status, &value)),
        }
    }

    async fn delete(&self, list_id: &str, id: &str) -> Result<()> {
        let url = self.endpoint(&["lists", list_id, "tasks", id]);
        let (status, value) = self.call(Method::DELETE, url, None, None).await?;
        match status {
            200..=299 | 404 | 410 => Ok(()),
            _ => Err(status_error(status, &value)),
        }
    }
}

#[cfg(test)]
mod tests;
