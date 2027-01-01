//! `Core` entry points for tasks. Each call runs the matching [`TaskStore`]
//! method on the mail database; mutations emit [`CoreEvent::TasksChanged`].

use super::*;
use crate::events::CoreEvent;
use crate::models::now_ms;
use crate::{Core, CoreError};

const TOMBSTONE_RETENTION_MS: i64 = 90 * 24 * 60 * 60 * 1000;

/// Escape `%`, `_` and `\` so text can sit inside `LIKE '%...%' ESCAPE '\'`.
fn like_escape(text: &str) -> String {
    text.trim()
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

macro_rules! reads {
    ($($name:ident($($arg:ident: $ty:ty),*) -> $ret:ty, |$s:ident| $body:expr;)*) => {$(
        pub async fn $name(&self, $($arg: $ty),*) -> Result<$ret> {
            self.db
                .read(move |conn| {
                    let mut $s = SqliteTaskStore::new(conn);
                    $body
                })
                .await
        }
    )*};
}

macro_rules! writes {
    ($($name:ident($($arg:ident: $ty:ty),*) -> $ret:ty, |$s:ident| $body:expr;)*) => {$(
        pub async fn $name(&self, $($arg: $ty),*) -> Result<$ret> {
            let out = self
                .db
                .write(move |conn| {
                    let mut $s = SqliteTaskStore::new(conn);
                    $body
                })
                .await?;
            self.bus.emit(CoreEvent::TasksChanged);
            Ok(out)
        }
    )*};
}

/// What was chosen for a task when its mail was queued.
#[derive(serde::Serialize, serde::Deserialize)]
struct PendingSend {
    draft_id: i64,
    after: AfterSend,
    follow_up_days: Option<u32>,
    follow_up_event: Option<(i64, Option<i64>)>,
    tick_item: Option<i64>,
}

impl Core {
    /// Seed the default project on first use and purge old tombstones.
    pub async fn tasks_open(&self) -> Result<()> {
        self.db
            .write(|conn| {
                let mut s = SqliteTaskStore::new(conn);
                s.ensure_default_project()?;
                s.purge_tombstones(now_ms() - TOMBSTONE_RETENTION_MS)?;
                Ok(())
            })
            .await?;
        // No event here: the UI calls this on every reload, so announcing it
        // would make each refresh trigger the next one.
        Ok(())
    }

    /// Create a task from a mail thread (Phase 8). The caller archives the
    /// mail or books calendar time afterwards through their own modules.
    pub async fn task_create_from_thread(&self, thread_id: i64, draft: TaskDraft) -> Result<Task> {
        let task = self
            .db
            .write(move |conn| SqliteTaskStore::new(conn).create_from_thread(thread_id, draft))
            .await?;
        self.bus.emit(CoreEvent::TasksChanged);
        Ok(task)
    }

    /// Create a project with the starting columns the user chose in the Tasks
    /// settings (`Settings.task_project_columns`).
    pub async fn task_project_create_default(&self, name: String) -> Result<TaskProject> {
        let settings = self.get_settings().await?;
        let columns = ColumnSet::from_setting(&settings.task_project_columns);
        let project = self
            .task_project_create_with(name, String::new(), columns)
            .await?;
        // The task limit chosen in the Tasks settings goes on Next actions.
        if matches!(settings.task_default_wip_limit, 3 | 5 | 10)
            && let Some(next) = self
                .task_columns(project.id)
                .await?
                .into_iter()
                .find(|c| c.kind == ColumnKind::Next)
        {
            self.task_column_update(
                next.id,
                ColumnPatch {
                    wip_limit: Some(Some(settings.task_default_wip_limit)),
                    ..ColumnPatch::default()
                },
            )
            .await?;
        }
        Ok(project)
    }

    /// A task's email was sent (Phase 9): link it, move the task, set the
    /// follow-up time. See `SqliteTaskStore::record_sent`.
    pub async fn task_record_sent(
        &self,
        task_id: i64,
        sent: SentMail,
        after: AfterSend,
        follow_up_at: Option<i64>,
    ) -> Result<Task> {
        let task = self
            .db
            .write(move |conn| {
                SqliteTaskStore::new(conn).record_sent(task_id, sent, after, follow_up_at)
            })
            .await?;
        self.bus.emit(CoreEvent::TasksChanged);
        Ok(task)
    }

    /// Send a draft for a task (Phase 9): queue it through the normal send
    /// path, and once delivery is confirmed link the sent message to the task
    /// (`task_record_sent`). `follow_up_days` sets the follow-up time from the
    /// moment of sending; `follow_up_event` (account id, calendar id) also
    /// books it on the calendar. The link is made by a background waiter, so it is
    /// lost if the app quits between queueing and delivery; a failed or
    /// cancelled send changes nothing.
    pub async fn task_send_and_link(
        &self,
        args: crate::models::QueueSendArgs,
        task_id: i64,
        after: AfterSend,
        follow_up_days: Option<u32>,
        follow_up_event: Option<(i64, Option<i64>)>,
    ) -> Result<crate::models::QueueSendResult> {
        self.db
            .read(move |conn| SqliteTaskStore::new(conn).get_task(task_id).map(|_| ()))
            .await?;
        let queued = self.queue_send(args).await?;
        self.task_link_after_send(
            &queued,
            task_id,
            after,
            follow_up_days,
            follow_up_event,
            None,
        );
        Ok(queued)
    }

    /// The waiter half of `task_send_and_link`, for a send queued elsewhere
    /// (the compose window queues its own): once delivery of `queued` is
    /// confirmed, link it to the task and book the follow-up.
    pub fn task_link_after_send(
        &self,
        queued: &crate::models::QueueSendResult,
        task_id: i64,
        after: AfterSend,
        follow_up_days: Option<u32>,
        follow_up_event: Option<(i64, Option<i64>)>,
        tick_item: Option<i64>,
    ) {
        let core = self.clone();
        let action_id = queued.action_id;
        let pending = PendingSend {
            draft_id: queued.draft_id,
            after,
            follow_up_days,
            follow_up_event,
            tick_item,
        };
        tokio::spawn(async move {
            // Written down first: the app may be closed before delivery.
            if let Err(e) = core.keep_pending_send(action_id, task_id, &pending).await {
                tracing::warn!(task_id, "the send is not remembered: {e}");
            }
            if core.wait_for_send(action_id).await.is_err() {
                core.drop_pending_send(action_id).await;
                return;
            }
            core.finish_task_send(action_id, task_id, pending).await;
        });
    }

    async fn keep_pending_send(
        &self,
        action_id: i64,
        task_id: i64,
        pending: &PendingSend,
    ) -> Result<()> {
        let details = serde_json::to_string(pending)?;
        self.db
            .write(move |conn| {
                conn.execute(
                    "INSERT OR REPLACE INTO pending_task_sends (action_id, task_id, details)
                     VALUES (?1, ?2, ?3)",
                    rusqlite::params![action_id, task_id, details],
                )?;
                Ok(())
            })
            .await
    }

    async fn drop_pending_send(&self, action_id: i64) {
        let dropped = self
            .db
            .write(move |conn| {
                conn.execute(
                    "DELETE FROM pending_task_sends WHERE action_id = ?1",
                    [action_id],
                )?;
                Ok(())
            })
            .await;
        if let Err(e) = dropped {
            tracing::warn!("forgetting a task's send failed: {e}");
        }
    }

    /// Wait again for the task mails that were not delivered when the app was
    /// closed. Only watches: a send is never cancelled from here.
    pub(crate) async fn resume_task_sends(&self) {
        let rows = self
            .db
            .read(|conn| {
                Ok(conn
                    .prepare("SELECT action_id, task_id, details FROM pending_task_sends")?
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await
            .unwrap_or_default();
        for (action_id, task_id, details) in rows {
            let Ok(pending) = serde_json::from_str::<PendingSend>(&details) else {
                self.drop_pending_send(action_id).await;
                continue;
            };
            let core = self.clone();
            tokio::spawn(async move {
                loop {
                    let state = core
                        .db
                        .read(move |conn| {
                            use rusqlite::OptionalExtension;
                            Ok(conn
                                .query_row(
                                    "SELECT state FROM pending_actions
                                     WHERE id = ?1 AND kind = 'send'",
                                    [action_id],
                                    |row| row.get::<_, String>(0),
                                )
                                .optional()?)
                        })
                        .await;
                    match state {
                        Ok(Some(state)) if state == "pending" || state == "inflight" => {
                            tokio::time::sleep(crate::SEND_STATUS_POLL_INTERVAL).await;
                        }
                        Ok(Some(state)) if state == "done" => {
                            core.finish_task_send(action_id, task_id, pending).await;
                            return;
                        }
                        Ok(_) => {
                            core.drop_pending_send(action_id).await;
                            return;
                        }
                        // The database is closing; try at the next start.
                        Err(_) => return,
                    }
                }
            });
        }
    }

    /// Link a delivered mail to its task and do what was chosen with it.
    async fn finish_task_send(&self, action_id: i64, task_id: i64, pending: PendingSend) {
        // Forgotten first, so a task is never linked twice.
        self.drop_pending_send(action_id).await;
        let PendingSend {
            draft_id,
            after,
            follow_up_days,
            follow_up_event,
            tick_item,
        } = pending;
        let task = match self
            .task_link_sent_draft(task_id, draft_id, after, follow_up_days)
            .await
        {
            Ok(task) => task,
            Err(e) => {
                tracing::warn!(task_id, draft_id, "linking the sent mail failed: {e}");
                return;
            }
        };
        // The checklist step the user chose is ticked off once the mail is out.
        if let Some(item) = tick_item
            && let Err(e) = self.task_checklist_update(item, None, Some(true)).await
        {
            tracing::warn!(task_id, item, "ticking the checklist step failed: {e}");
        }
        let mut event_booked = false;
        if let (Some((account_id, calendar_id)), Some(_)) = (follow_up_event, follow_up_days) {
            match self
                .task_create_follow_up_event(task_id, account_id, calendar_id)
                .await
            {
                Ok(_) => event_booked = true,
                Err(e) => tracing::warn!(task_id, "booking the follow-up event failed: {e}"),
            }
        }
        self.bus.emit(CoreEvent::TaskMailSent {
            title: task.title,
            after,
            follow_up_days,
            event_booked,
        });
    }

    pub(super) async fn task_link_sent_draft(
        &self,
        task_id: i64,
        draft_id: i64,
        after: AfterSend,
        follow_up_days: Option<u32>,
    ) -> Result<Task> {
        let sent = self
            .db
            .read(move |conn| {
                let row = crate::db::repo::messages::get_row(conn, draft_id)?
                    .ok_or_else(|| CoreError::NotFound("sent message".into()))?;
                let account_email: String = conn.query_row(
                    "SELECT email FROM accounts WHERE id = ?1",
                    [row.account_id],
                    |r| r.get(0),
                )?;
                Ok(SentMail {
                    account_email,
                    thread_id: row
                        .thread_id
                        .ok_or_else(|| CoreError::NotFound("thread of the sent message".into()))?,
                    message_id: row.message_id.unwrap_or_default(),
                })
            })
            .await?;
        let follow_up_at = follow_up_days.map(|d| now_ms() + i64::from(d) * 24 * 60 * 60 * 1000);
        self.task_record_sent(task_id, sent, after, follow_up_at)
            .await
    }

    /// Link the newest mail whose subject contains `text` to a task as a
    /// received mail (the drawer's "Mail" link). `NotFound` when nothing
    /// matches.
    pub async fn task_link_mail_by_subject(&self, task_id: i64, text: String) -> Result<TaskLink> {
        let link = self
            .db
            .write(move |conn| {
                use rusqlite::OptionalExtension;
                let found: Option<(String, String, i64)> = conn
                    .query_row(
                        "SELECT a.email, m.message_id, m.thread_id
                         FROM messages m JOIN accounts a ON a.id = m.account_id
                         WHERE m.subject LIKE '%' || ?1 || '%' ESCAPE '\\'
                           AND m.message_id IS NOT NULL AND m.message_id <> ''
                         ORDER BY m.date DESC, m.id DESC LIMIT 1",
                        [like_escape(&text)],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()?;
                let (email, message_id, thread_id) =
                    found.ok_or_else(|| CoreError::NotFound("a mail with that subject".into()))?;
                SqliteTaskStore::new(conn).add_link(
                    task_id,
                    NewLink {
                        kind: LinkKind::MailReceived,
                        account_email: Some(email),
                        thread_id: Some(thread_id),
                        message_id: Some(message_id),
                        event_uid: None,
                        other_task_uid: None,
                    },
                )
            })
            .await?;
        self.bus.emit(CoreEvent::TasksChanged);
        Ok(link)
    }

    /// Collapse every column of a project that holds no task (completed ones
    /// count). Returns how many were collapsed.
    pub async fn task_collapse_empty(&self, project_id: i64) -> Result<usize> {
        let columns = self.task_columns(project_id).await?;
        let tasks = self
            .task_list(TaskFilter {
                project_id: Some(project_id),
                include_done: true,
                ..Default::default()
            })
            .await?;
        let mut collapsed = 0;
        for column in columns {
            if !column.collapsed && !tasks.iter().any(|t| t.column_id == column.id) {
                self.task_column_collapse(column.id, true).await?;
                collapsed += 1;
            }
        }
        Ok(collapsed)
    }

    /// The iCalendar UID of the calendar event whose title contains `text`
    /// (case-insensitive); the one starting nearest to now wins. `None` when
    /// nothing matches.
    pub async fn task_find_event(&self, text: String) -> Result<Option<String>> {
        let now = now_ms();
        self.calendar_db
            .read(move |conn| {
                use rusqlite::OptionalExtension;
                let escaped = like_escape(&text);
                Ok(conn
                    .query_row(
                        "SELECT ical_uid FROM calendar_events
                         WHERE summary LIKE '%' || ?1 || '%' ESCAPE '\\'
                         ORDER BY ABS(starts_at - ?2) LIMIT 1",
                        rusqlite::params![escaped, now],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?)
            })
            .await
    }

    /// When the calendar event with this iCalendar UID starts (Unix ms);
    /// `None` when it is not in the calendar.
    pub async fn task_event_start(&self, uid: String) -> Result<Option<i64>> {
        self.calendar_db
            .read(move |conn| {
                use rusqlite::OptionalExtension;
                Ok(conn
                    .query_row(
                        "SELECT starts_at FROM calendar_events WHERE ical_uid = ?1 LIMIT 1",
                        [uid],
                        |r| r.get::<_, i64>(0),
                    )
                    .optional()?)
            })
            .await
    }

    /// Where a linked event is: its calendar row id, start (Unix ms) and
    /// whether it was created in Rustmail (the only kind the editor opens).
    pub async fn task_event_ref(&self, uid: String) -> Result<Option<(i64, i64, bool)>> {
        self.calendar_db
            .read(move |conn| {
                use rusqlite::OptionalExtension;
                Ok(conn
                    .query_row(
                        "SELECT id, starts_at, is_local FROM calendar_events
                         WHERE ical_uid = ?1 LIMIT 1",
                        [uid],
                        |r| {
                            Ok((
                                r.get::<_, i64>(0)?,
                                r.get::<_, i64>(1)?,
                                r.get::<_, bool>(2)?,
                            ))
                        },
                    )
                    .optional()?)
            })
            .await
    }

    /// The title of the calendar event a task link points at, by its iCalendar
    /// UID; `None` when the event is not (or no longer) in the calendar.
    pub async fn task_event_title(&self, uid: String) -> Result<Option<String>> {
        self.calendar_db
            .read(move |conn| {
                use rusqlite::OptionalExtension;
                Ok(conn
                    .query_row(
                        "SELECT summary FROM calendar_events WHERE ical_uid = ?1 LIMIT 1",
                        [uid],
                        |r| r.get::<_, Option<String>>(0),
                    )
                    .optional()?
                    .flatten()
                    .filter(|s| !s.trim().is_empty()))
            })
            .await
    }

    /// Book the task's follow-up as a calendar event (Phase 9): a 30 minute
    /// event "Follow up: <title>" at `follow_up_at`, linked to the task. Needs
    /// a follow-up time on the task; `account_id` 0 keeps the event local.
    pub async fn task_create_follow_up_event(
        &self,
        task_id: i64,
        account_id: i64,
        calendar_id: Option<i64>,
    ) -> Result<Task> {
        let task = self
            .db
            .read(move |conn| SqliteTaskStore::new(conn).get_task(task_id))
            .await?;
        let starts_at = task
            .follow_up_at
            .ok_or_else(|| CoreError::Other("this task has no follow-up time".into()))?;
        self.task_book_event(
            task_id,
            account_id,
            calendar_id,
            format!("Follow up: {}", task.title),
            starts_at,
            starts_at + 30 * 60 * 1000,
        )
        .await?;
        self.task_get(task_id).await
    }

    /// "Block time in Calendar" of the mail-to-task dialog: an event titled
    /// like the task between `starts_at` and `ends_at` (ms), linked to it.
    /// `account_id` 0 keeps the event local. Returns the calendar event id so
    /// the caller can remove it again (undo).
    pub async fn task_block_time(
        &self,
        task_id: i64,
        account_id: i64,
        calendar_id: Option<i64>,
        starts_at: i64,
        ends_at: i64,
    ) -> Result<i64> {
        if ends_at <= starts_at {
            return Err(CoreError::Other(
                "the event must end after it starts".into(),
            ));
        }
        let task = self
            .db
            .read(move |conn| SqliteTaskStore::new(conn).get_task(task_id))
            .await?;
        self.task_book_event(
            task_id,
            account_id,
            calendar_id,
            task.title,
            starts_at,
            ends_at,
        )
        .await
    }

    async fn task_book_event(
        &self,
        task_id: i64,
        account_id: i64,
        calendar_id: Option<i64>,
        summary: String,
        starts_at: i64,
        ends_at: i64,
    ) -> Result<i64> {
        let event = self
            .create_event(crate::models::CreateEventArgs {
                account_id,
                calendar_id,
                summary,
                description: None,
                location: None,
                join_url: None,
                starts_at,
                ends_at,
                all_day: false,
                attendees: Vec::new(),
            })
            .await?;
        let event_id = event.id;
        let uid: String = self
            .calendar_db
            .read(move |conn| {
                Ok(conn.query_row(
                    "SELECT ical_uid FROM calendar_events WHERE id = ?1",
                    [event_id],
                    |r| r.get(0),
                )?)
            })
            .await?;
        self.task_link_add(
            task_id,
            NewLink {
                kind: LinkKind::Event,
                account_email: None,
                thread_id: None,
                message_id: None,
                event_uid: Some(uid),
                other_task_uid: None,
            },
        )
        .await?;
        Ok(event_id)
    }

    /// Create a task from a calendar event ("Create task from event"): titled
    /// like the event, due when it starts, linked to it, in the Inbox of the
    /// default project of the Tasks settings (the first project when that is
    /// unset or gone).
    pub async fn task_create_from_event(&self, event_id: i64) -> Result<Task> {
        let (uid, summary, starts_at): (String, Option<String>, i64) = self
            .calendar_db
            .read(move |conn| {
                Ok(conn.query_row(
                    "SELECT ical_uid, summary, starts_at FROM calendar_events WHERE id = ?1",
                    [event_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?)
            })
            .await?;
        let wanted = self.get_settings().await?.task_default_project;
        let projects = self.task_projects().await?;
        let project = projects
            .iter()
            .find(|p| p.name == wanted)
            .or(projects.first())
            .ok_or_else(|| CoreError::Other("there is no task project".into()))?
            .id;
        let title = summary.filter(|t| !t.trim().is_empty());
        let task = self
            .task_create(NewTask {
                project_id: project,
                column_id: None,
                title: title.unwrap_or_else(|| "Event".into()),
                description: String::new(),
                due_at: Some(starts_at),
                start_at: None,
                priority: 0,
                context_id: None,
                assignee_email: None,
                assignee_name: None,
                label_ids: Vec::new(),
                from_mail: false,
                quick_capture: false,
            })
            .await?;
        self.task_link_add(
            task.id,
            NewLink {
                kind: LinkKind::Event,
                account_email: None,
                thread_id: None,
                message_id: None,
                event_uid: Some(uid),
                other_task_uid: None,
            },
        )
        .await?;
        self.task_get(task.id).await
    }

    /// Like `task_create_from_thread`, but does nothing when the thread
    /// already has a task. The check and the insert share one database write,
    /// so two filter passes cannot both create one.
    pub async fn task_create_from_thread_once(
        &self,
        thread_id: i64,
        draft: TaskDraft,
    ) -> Result<Option<Task>> {
        let task = self
            .db
            .write(move |conn| {
                let mut store = SqliteTaskStore::new(conn);
                if !store.threads_with_tasks(Some(&[thread_id]))?.is_empty() {
                    return Ok(None);
                }
                store.create_from_thread(thread_id, draft).map(Some)
            })
            .await?;
        if task.is_some() {
            self.bus.emit(CoreEvent::TasksChanged);
        }
        Ok(task)
    }

    /// New mail arrived in these threads (see `SqliteTaskStore::note_replies`).
    pub async fn task_note_replies(&self, thread_ids: Vec<i64>) -> Result<Vec<i64>> {
        let replies = self
            .db
            .write(move |conn| SqliteTaskStore::new(conn).note_replies_detailed(&thread_ids))
            .await?;
        if !replies.is_empty() {
            self.bus.emit(CoreEvent::TasksChanged);
        }
        let mut touched = Vec::with_capacity(replies.len());
        for reply in replies {
            touched.push(reply.task_id);
            self.bus.emit(CoreEvent::TaskReplyReceived {
                task_id: reply.task_id,
                title: reply.title,
                subject: reply.subject,
                moved_back: reply.moved_back,
            });
        }
        Ok(touched)
    }

    /// Long-lived loop: record replies on linked tasks whenever mail arrives.
    pub(crate) async fn task_reply_loop(&self) {
        use tokio::sync::broadcast::error::RecvError;
        let mut rx = self.bus.subscribe();
        loop {
            match rx.recv().await {
                Ok(CoreEvent::MailNew { thread_ids, .. }) => {
                    if let Err(error) = self.task_note_replies(thread_ids).await {
                        tracing::warn!("task reply tracking failed: {error}");
                    }
                }
                Ok(_) => {}
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            }
        }
    }

    /// Announce follow-ups that came due since the last check.
    pub async fn task_check_follow_ups(&self) -> Result<Vec<i64>> {
        let now = crate::models::now_ms();
        let due = self
            .db
            .write(move |conn| SqliteTaskStore::new(conn).note_follow_ups_due(now))
            .await?;
        if !due.is_empty() {
            self.bus.emit(CoreEvent::TasksChanged);
        }
        let mut ids = Vec::with_capacity(due.len());
        for item in due {
            ids.push(item.task_id);
            self.bus.emit(CoreEvent::TaskFollowUpDue {
                task_id: item.task_id,
                title: item.title,
                days: item.days,
            });
        }
        Ok(ids)
    }

    /// Announce the tasks listed under Today, once for each local day.
    pub async fn task_check_due_today(&self) -> Result<Option<i64>> {
        use chrono::{Duration, Local, TimeZone};
        let now = Local::now();
        let day_key = now.format("%Y-%m-%d").to_string();
        let tomorrow = (now.date_naive() + Duration::days(1))
            .and_hms_opt(0, 0, 0)
            .and_then(|midnight| Local.from_local_datetime(&midnight).earliest())
            .map(|midnight| midnight.timestamp_millis())
            .unwrap_or_else(|| now.timestamp_millis() + 24 * 60 * 60 * 1000);
        let due = self
            .db
            .write(move |conn| SqliteTaskStore::new(conn).note_due_today(tomorrow, &day_key))
            .await?;
        if let Some(count) = due {
            self.bus.emit(CoreEvent::TaskDueToday { count });
        }
        Ok(due)
    }

    /// Long-lived loop: check once a minute whether a follow-up came due.
    pub(crate) async fn task_follow_up_loop(&self) {
        // The first check waits a full period so start-up keeps its database
        // connections for the foreground reads.
        let period = std::time::Duration::from_secs(60);
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        loop {
            tick.tick().await;
            if let Err(error) = self.task_check_follow_ups().await {
                tracing::warn!("task follow-up check failed: {error}");
            }
            if let Err(error) = self.task_check_due_today().await {
                tracing::warn!("task due-today check failed: {error}");
            }
        }
    }

    /// All tasks as a JSON document (see `tasks::transfer`).
    pub async fn task_export_json(&self) -> Result<String> {
        let now = now_ms();
        let export = self
            .db
            .read(move |conn| SqliteTaskStore::new(conn).export_all(now))
            .await?;
        serde_json::to_string_pretty(&export)
            .map_err(|error| CoreError::Other(format!("task export failed: {error}")))
    }

    /// The tasks linked to mail of one account, as the same JSON export (used by
    /// the local-account backup).
    pub async fn task_export_json_for_account(&self, email: String) -> Result<String> {
        let now = now_ms();
        let export = self
            .db
            .read(move |conn| SqliteTaskStore::new(conn).export_for_account(now, &email))
            .await?;
        serde_json::to_string_pretty(&export)
            .map_err(|error| CoreError::Other(format!("task export failed: {error}")))
    }

    /// Add the tasks of a JSON export to the database; existing tasks with
    /// the same project, title and description are skipped.
    pub async fn task_import_json(&self, json: &str) -> Result<transfer::ImportReport> {
        if json.len() > transfer::MAX_IMPORT_BYTES {
            return Err(CoreError::Other("the task file is too large".into()));
        }
        let export: transfer::TaskExport = serde_json::from_str(json)
            .map_err(|error| CoreError::Other(format!("not a task export: {error}")))?;
        let report = self
            .db
            .write(move |conn| SqliteTaskStore::new(conn).import_all(&export))
            .await?;
        if report.tasks_created > 0 || report.projects_created > 0 {
            self.bus.emit(CoreEvent::TasksChanged);
        }
        Ok(report)
    }

    /// Tasks linked to the given mail threads (all linked threads for `None`).
    pub async fn task_threads(&self, only: Option<Vec<i64>>) -> Result<Vec<ThreadTask>> {
        self.db
            .read(move |conn| SqliteTaskStore::new(conn).threads_with_tasks(only.as_deref()))
            .await
    }

    reads! {
        task_projects() -> Vec<TaskProject>, |s| s.list_projects();
        task_columns(project_id: i64) -> Vec<TaskColumn>, |s| s.list_columns(project_id);
        task_no_reply_days(now_ms: i64) -> Vec<(i64, i64)>, |s| s.no_reply_days(now_ms);
        task_replied() -> Vec<i64>, |s| s.replied_tasks();
        task_get(id: i64) -> Task, |s| s.get_task(id);
        task_list(filter: TaskFilter) -> Vec<Task>, |s| s.list_tasks(&filter);
        task_counts(today_end_ms: i64) -> TaskCounts, |s| s.counts(today_end_ms);
        task_activity(task_id: i64) -> Vec<TaskActivity>, |s| s.list_activity(task_id);
        task_contexts() -> Vec<TaskContext>, |s| s.list_contexts();
        task_labels() -> Vec<TaskLabel>, |s| s.list_labels();
        task_checklist(task_id: i64) -> Vec<ChecklistItem>, |s| s.list_checklist(task_id);
        task_links(task_id: i64) -> Vec<ResolvedLink>, |s| s.list_links(task_id);
        task_dependencies(project_id: i64) -> Vec<(i64, i64)>, |s| s.list_dependencies(project_id);
        task_co_assignees() -> Vec<(i64, String, Option<String>)>, |s| s.list_co_assignees();
    }

    writes! {
        task_project_create(name: String, colour: String) -> TaskProject,
            |s| s.create_project(&name, &colour);
        task_project_create_with(name: String, colour: String, columns: ColumnSet) -> TaskProject,
            |s| s.create_project_with(&name, &colour, columns);
        task_project_update(id: i64, name: String, colour: String) -> (),
            |s| s.update_project(id, &name, &colour);
        task_project_delete(id: i64) -> (), |s| s.delete_project(id);
        task_column_create(project_id: i64, name: String) -> TaskColumn,
            |s| s.create_column(project_id, &name);
        task_column_update(id: i64, patch: ColumnPatch) -> (), |s| s.update_column(id, patch);
        task_column_reorder(id: i64, after: Option<i64>) -> (), |s| s.reorder_column(id, after);
        task_column_collapse(id: i64, collapsed: bool) -> (),
            |s| s.set_column_collapsed(id, collapsed);
        task_column_delete(id: i64, move_to: i64) -> (), |s| s.delete_column(id, move_to);
        task_create(new: NewTask) -> Task, |s| s.create_task(new);
        task_update(id: i64, patch: TaskPatch) -> Task, |s| s.update_task(id, patch);
        task_delete(id: i64) -> (), |s| s.delete_task(id);
        task_move(id: i64, column_id: i64, after: Option<i64>) -> MoveOutcome,
            |s| s.move_task(id, column_id, after);
        task_move_to_project(id: i64, project_id: i64) -> MoveOutcome,
            |s| s.move_task_to_project(id, project_id);
        task_complete(id: i64) -> Task, |s| s.complete_task(id);
        task_reopen(id: i64) -> Task, |s| s.reopen_task(id);
        task_set_labels(id: i64, label_ids: Vec<i64>) -> (), |s| s.set_task_labels(id, &label_ids);
        task_context_create(name: String) -> TaskContext, |s| s.create_context(&name);
        task_context_rename(id: i64, name: String) -> (), |s| s.rename_context(id, &name);
        task_context_delete(id: i64) -> (), |s| s.delete_context(id);
        task_label_create(name: String, colour: String) -> TaskLabel,
            |s| s.create_label(&name, &colour);
        task_label_update(id: i64, name: String, colour: String) -> (),
            |s| s.update_label(id, &name, &colour);
        task_label_delete(id: i64) -> (), |s| s.delete_label(id);
        task_checklist_add(task_id: i64, text: String) -> ChecklistItem,
            |s| s.add_checklist_item(task_id, &text);
        task_checklist_update(id: i64, text: Option<String>, done: Option<bool>) -> (),
            |s| s.update_checklist_item(id, text.as_deref(), done);
        task_checklist_delete(id: i64) -> (), |s| s.delete_checklist_item(id);
        task_link_add(task_id: i64, link: NewLink) -> TaskLink, |s| s.add_link(task_id, link);
        task_link_remove(id: i64) -> (), |s| s.remove_link(id);
        task_co_assignee_add(task_id: i64, email: String, name: Option<String>) -> (),
            |s| s.add_co_assignee(task_id, &email, name.as_deref());
        task_co_assignee_remove(task_id: i64, email: String) -> (),
            |s| s.remove_co_assignee(task_id, &email);
    }
}
