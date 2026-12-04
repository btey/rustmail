//! `Core` entry points for the optional CalDAV task sync (see
//! [`super::caldav_sync`]): which accounts can sync tasks, which task lists a
//! server offers, turning the sync on or off, and the nudges that make a
//! change travel soon.

use super::ColumnSet;
use super::caldav_sync::{self, TaskSyncState};
use crate::caldav::{discovery, task::transport_for};
use crate::db::repo;
use crate::events::CoreEvent;
use crate::{Core, CoreError};

type Result<T> = crate::error::Result<T>;

/// A task list (VTODO collection) a CalDAV server offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskListChoice {
    pub url: String,
    pub name: String,
}

/// One CalDAV account as the Tasks settings show it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskSyncInfo {
    pub account_id: i64,
    pub email: String,
    pub enabled: bool,
    pub collection_name: String,
    pub collection_url: String,
    pub project_id: Option<i64>,
    pub last_synced_at: Option<i64>,
    pub last_error: Option<String>,
}

fn info(email: String, state: TaskSyncState) -> TaskSyncInfo {
    TaskSyncInfo {
        account_id: state.account_id,
        email,
        enabled: state.enabled,
        collection_name: state.collection_name,
        collection_url: state.collection_url,
        project_id: state.project_id,
        last_synced_at: state.last_synced_at,
        last_error: state.last_error,
    }
}

/// The last path segment of a collection URL, for a list the server did not
/// give a name.
fn fallback_name(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|parsed| {
            parsed
                .path_segments()
                .and_then(|mut segments| segments.rfind(|segment| !segment.is_empty()))
                .map(str::to_owned)
        })
        .unwrap_or_else(|| url.to_owned())
}

impl Core {
    /// The CalDAV accounts that can sync tasks: a connected, enabled account on
    /// a generic CalDAV server (Google's CalDAV has no tasks and Microsoft 365
    /// has its own protocol), with the state of its task sync: one entry for
    /// each list it syncs, or one without a list when it syncs none.
    pub async fn task_sync_accounts(&self) -> Result<Vec<TaskSyncInfo>> {
        let configs = self
            .calendar_db
            .read(|conn| repo::caldav::list_configs(conn))
            .await?;
        let states = self.db.read(|conn| caldav_sync::list_states(conn)).await?;
        let mut out = Vec::new();
        for config in configs
            .into_iter()
            .filter(|config| config.enabled && config.kind == "generic")
        {
            let account_id = config.account_id;
            let email = self
                .db
                .read(move |conn| Ok(repo::accounts::get(conn, account_id)?.map(|a| a.email)))
                .await?
                .unwrap_or_default();
            let mut mine: Vec<TaskSyncState> = states
                .iter()
                .filter(|state| state.account_id == account_id)
                .cloned()
                .collect();
            // A list that is switched off shows only when it is all there is.
            if mine.iter().any(|state| state.enabled) {
                mine.retain(|state| state.enabled);
            } else {
                mine.truncate(1);
            }
            if mine.is_empty() {
                mine.push(TaskSyncState {
                    account_id,
                    ..TaskSyncState::default()
                });
            }
            for state in mine {
                out.push(info(email.clone(), state));
            }
        }
        Ok(out)
    }

    /// Ask the account's server for the lists that accept tasks. This is a
    /// request to the account's own CalDAV server, nothing else.
    pub async fn task_sync_lists(&self, account_id: i64) -> Result<Vec<TaskListChoice>> {
        let config = self
            .calendar_db
            .read(move |conn| repo::caldav::get_config(conn, account_id))
            .await?
            .filter(|config| config.enabled && config.kind == "generic")
            .ok_or_else(|| CoreError::NotFound("a connected CalDAV account".into()))?;
        let transport = transport_for(
            &self.calendar_db,
            &self.db,
            &self.tokens,
            self.credentials.clone(),
            account_id,
        )
        .await?
        .ok_or_else(|| CoreError::NotFound("a connected CalDAV account".into()))?;
        let lists = discovery::discover_task_lists(
            &transport,
            &config.base_url,
            config.home_set_url.as_deref(),
        )
        .await?;
        Ok(lists
            .into_iter()
            .map(|list| TaskListChoice {
                name: list
                    .display_name
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or_else(|| fallback_name(&list.url)),
                url: list.url,
            })
            .collect())
    }

    /// Sync the account's tasks with `list`, or stop with `None`. A list that
    /// was not synced before becomes a new project (see `caldav_sync`).
    pub async fn task_sync_set(
        &self,
        account_id: i64,
        list: Option<TaskListChoice>,
    ) -> Result<TaskSyncInfo> {
        self.task_sync_set_in_project(account_id, list, None).await
    }

    /// Like [`Self::task_sync_set`], but with `project_id` the list is mapped
    /// into that existing project instead of a new one: its tasks that are not
    /// on the server yet are sent, the server's tasks arrive in it. A project
    /// serves one list of one account.
    pub async fn task_sync_set_in_project(
        &self,
        account_id: i64,
        list: Option<TaskListChoice>,
        project_id: Option<i64>,
    ) -> Result<TaskSyncInfo> {
        self.task_sync_change(account_id, list, project_id, false)
            .await
    }

    /// Sync one more list of the account (the lists it syncs already go on),
    /// into a new project or, with `project_id`, an existing one.
    pub async fn task_sync_add(
        &self,
        account_id: i64,
        list: TaskListChoice,
        project_id: Option<i64>,
    ) -> Result<TaskSyncInfo> {
        self.task_sync_change(account_id, Some(list), project_id, true)
            .await
    }

    /// Stop syncing one list of the account; its tasks stay here and the other
    /// lists go on.
    pub async fn task_sync_remove(&self, account_id: i64, collection_url: String) -> Result<()> {
        self.db
            .write(move |conn| caldav_sync::remove_list(conn, account_id, &collection_url))
            .await?;
        self.bus.emit(CoreEvent::TasksChanged);
        Ok(())
    }

    async fn task_sync_change(
        &self,
        account_id: i64,
        list: Option<TaskListChoice>,
        project_id: Option<i64>,
        additive: bool,
    ) -> Result<TaskSyncInfo> {
        let config = self
            .calendar_db
            .read(move |conn| repo::caldav::get_config(conn, account_id))
            .await?
            .filter(|config| config.kind == "generic")
            .ok_or_else(|| CoreError::NotFound("a connected CalDAV account".into()))?;
        if let Some(list) = &list {
            // The credentials are bound to the server's origin; a list on
            // another host could never be reached with them.
            let same_origin = matches!(
                (url::Url::parse(&config.base_url), url::Url::parse(&list.url)),
                (Ok(base), Ok(chosen)) if base.origin() == chosen.origin()
            );
            if !same_origin {
                return Err(CoreError::CalDav(
                    "the task list is not on this account's server".into(),
                ));
            }
        }
        let columns = ColumnSet::from_setting(&self.get_settings().await?.task_project_columns);
        let state = self
            .db
            .write(move |conn| match (&list, additive) {
                (Some(l), true) => {
                    caldav_sync::add_list(conn, account_id, &l.url, &l.name, project_id, columns)
                }
                _ => caldav_sync::configure(
                    conn,
                    account_id,
                    list.as_ref().map(|l| (l.url.as_str(), l.name.as_str())),
                    project_id,
                    columns,
                ),
            })
            .await?;
        let email = self
            .db
            .read(move |conn| Ok(repo::accounts::get(conn, account_id)?.map(|a| a.email)))
            .await?
            .unwrap_or_default();
        self.bus.emit(CoreEvent::TasksChanged);
        self.nudge_cal(Some(account_id)).await;
        Ok(info(email, state))
    }

    /// The projects a task list could be mapped into: live projects that no
    /// account syncs with yet, as `(id, name)`.
    pub async fn task_sync_projects(&self) -> Result<Vec<(i64, String)>> {
        self.db
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, name FROM task_projects
                     WHERE deleted_at IS NULL
                       AND id NOT IN (SELECT project_id FROM task_caldav_sync
                                      WHERE project_id IS NOT NULL)
                     ORDER BY position, id",
                )?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await
    }

    /// Read the task lists now (the Tasks view was opened, or the user asked).
    pub async fn task_sync_now(&self) {
        let states = self
            .db
            .read(|conn| caldav_sync::list_states(conn))
            .await
            .unwrap_or_default();
        let mut seen = std::collections::HashSet::new();
        for state in states.into_iter().filter(|state| state.enabled) {
            if seen.insert(state.account_id) {
                self.nudge_cal(Some(state.account_id)).await;
            }
        }
    }

    /// Long-lived loop: a few seconds after a task changes, wake the CalDAV
    /// task of every account whose task list has unsent changes.
    pub(crate) async fn task_sync_loop(&self) {
        use tokio::sync::broadcast::error::RecvError;
        let mut rx = self.bus.subscribe();
        loop {
            match rx.recv().await {
                Ok(CoreEvent::TasksChanged) => {
                    // Let a burst of edits settle into one cycle.
                    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    while rx.try_recv().is_ok() {}
                    let waiting = self
                        .db
                        .read(|conn| caldav_sync::accounts_with_unsent_changes(conn))
                        .await
                        .unwrap_or_default();
                    for account_id in waiting {
                        self.nudge_cal(Some(account_id)).await;
                    }
                }
                Ok(_) => {}
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unnamed_list_is_called_by_its_last_path_segment() {
        assert_eq!(
            fallback_name("https://h.example/cal/me/shopping/"),
            "shopping"
        );
        assert_eq!(fallback_name("https://h.example/"), "https://h.example/");
    }
}
