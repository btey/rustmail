//! Local-first task engine (GTD kanban). Tasks live in the mail database,
//! behind the [`TaskStore`] trait so callers never touch SQL.
//!
//! # Sync readiness (the CalDAV task sync in `caldav_sync.rs` is optional and off by default)
//! Every synced entity has a stable `uid`, UTC millisecond `created_at` /
//! `updated_at`, a `deleted_at` tombstone, and `sync_state` / `remote_id` /
//! `etag` columns. All mutations go through one change path that stamps
//! `updated_at`, sets `sync_state = 'dirty'` and appends to `task_changes`.
//! Tombstones are purged by [`TaskStore::purge_tombstones`] after a retention
//! period. The user-visible `task_activity` history is separate.
//!
//! # Conflict policy (decided; the whole-task form is in [`vtodo::resolve`])
//! Last writer wins by `updated_at` / `LAST-MODIFIED`; a delete loses to a later edit
//! of the same entity.
//!
//! # iCalendar VTODO mapping
//! title→SUMMARY, description→DESCRIPTION, due→DUE, start→DTSTART,
//! priority→PRIORITY, percent→PERCENT-COMPLETE, completed_at→COMPLETED, labels→CATEGORIES,
//! task_blocks/task_depends→RELATED-TO (RELTYPE), checklist→sub-VTODOs
//! (RELATED-TO PARENT) or `X-RUSTMAIL-CHECKLIST`, column→STATUS plus
//! `X-RUSTMAIL-COLUMN`. No standard mapping (would need `X-` properties or a
//! Rustmail-only sidecar): WIP limit, column colour/icon/collapsed, context,
//! assignee display-name snapshot, and mail/event links.

mod api;
mod caldav_api;
pub mod caldav_sync;
pub mod google_tasks;
pub mod position;
mod remote_api;
pub mod remote_sync;
mod store;
pub mod transfer;
pub mod vtodo;

pub use caldav_api::{TaskListChoice, TaskSyncInfo};
pub use remote_api::RemoteSyncInfo;
pub use store::SqliteTaskStore;

use crate::error::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnKind {
    Inbox,
    Next,
    Waiting,
    Scheduled,
    Done,
    Someday,
    Custom,
}

/// The columns a new project starts with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColumnSet {
    /// Inbox, Next actions, Waiting for, Scheduled, Done, Someday / Maybe.
    #[default]
    Full,
    /// Inbox, Next actions, Waiting for, Done.
    Simple,
}

impl ColumnSet {
    /// The stored setting; anything unknown is the full set.
    pub fn from_setting(value: &str) -> Self {
        match value {
            "simple" => ColumnSet::Simple,
            _ => ColumnSet::Full,
        }
    }

    fn includes(self, kind: ColumnKind) -> bool {
        match self {
            ColumnSet::Full => true,
            ColumnSet::Simple => matches!(
                kind,
                ColumnKind::Inbox | ColumnKind::Next | ColumnKind::Waiting | ColumnKind::Done
            ),
        }
    }
}

impl ColumnKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ColumnKind::Inbox => "inbox",
            ColumnKind::Next => "next",
            ColumnKind::Waiting => "waiting",
            ColumnKind::Scheduled => "scheduled",
            ColumnKind::Done => "done",
            ColumnKind::Someday => "someday",
            ColumnKind::Custom => "custom",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "inbox" => ColumnKind::Inbox,
            "next" => ColumnKind::Next,
            "waiting" => ColumnKind::Waiting,
            "scheduled" => ColumnKind::Scheduled,
            "done" => ColumnKind::Done,
            "someday" => ColumnKind::Someday,
            "custom" => ColumnKind::Custom,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskSource {
    Manual,
    Mail,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkKind {
    MailReceived,
    MailSent,
    Event,
    TaskBlocks,
    TaskDepends,
}

impl LinkKind {
    pub fn as_str(self) -> &'static str {
        match self {
            LinkKind::MailReceived => "mail_received",
            LinkKind::MailSent => "mail_sent",
            LinkKind::Event => "event",
            LinkKind::TaskBlocks => "task_blocks",
            LinkKind::TaskDepends => "task_depends",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "mail_received" => LinkKind::MailReceived,
            "mail_sent" => LinkKind::MailSent,
            "event" => LinkKind::Event,
            "task_blocks" => LinkKind::TaskBlocks,
            "task_depends" => LinkKind::TaskDepends,
            _ => return None,
        })
    }

    pub fn is_mail(self) -> bool {
        matches!(self, LinkKind::MailReceived | LinkKind::MailSent)
    }

    pub fn is_task(self) -> bool {
        matches!(self, LinkKind::TaskBlocks | LinkKind::TaskDepends)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskProject {
    pub id: i64,
    pub uid: String,
    pub name: String,
    pub colour: String,
    pub position: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskColumn {
    pub id: i64,
    pub uid: String,
    pub project_id: i64,
    pub name: String,
    pub icon: String,
    pub colour: String,
    pub wip_limit: Option<i64>,
    pub position: String,
    pub collapsed: bool,
    pub kind: ColumnKind,
    /// Open tasks currently in the column.
    pub task_count: i64,
    /// `task_count` exceeds `wip_limit`. Advisory: moves are never refused.
    pub over_wip: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskContext {
    pub id: i64,
    pub uid: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskLabel {
    pub id: i64,
    pub uid: String,
    pub name: String,
    pub colour: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChecklistItem {
    pub id: i64,
    pub uid: String,
    pub task_id: i64,
    pub text: String,
    pub done: bool,
    pub position: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: i64,
    pub uid: String,
    pub project_id: i64,
    pub column_id: i64,
    pub title: String,
    pub description: String,
    pub due_at: Option<i64>,
    pub start_at: Option<i64>,
    /// 0 none .. 3 highest.
    pub priority: i64,
    pub context_id: Option<i64>,
    pub assignee_email: Option<String>,
    pub assignee_name: Option<String>,
    pub position: String,
    pub completed_at: Option<i64>,
    pub source: TaskSource,
    pub created_at: i64,
    pub updated_at: i64,
    pub label_ids: Vec<i64>,
    pub checklist_total: i64,
    pub checklist_done: i64,
    pub link_count: i64,
    /// In Waiting for: move to Next actions when a reply arrives.
    pub move_back_on_reply: bool,
    /// Follow up by this time (UTC ms) when no reply has come to a sent mail.
    pub follow_up_at: Option<i64>,
    /// Typed straight into the board and not yet moved out of the Inbox.
    #[serde(default)]
    pub quick_capture: bool,
    /// Percentage complete set by hand (0-100); `None` = from the checklist.
    #[serde(default)]
    pub percent: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskLink {
    pub id: i64,
    pub uid: String,
    pub task_id: i64,
    pub kind: LinkKind,
    pub account_email: Option<String>,
    /// Cache hint only; resolution falls back to `message_id`.
    pub thread_id: Option<i64>,
    pub message_id: Option<String>,
    pub event_uid: Option<String>,
    pub other_task_uid: Option<String>,
    pub created_at: i64,
}

/// What a link points at now.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum LinkTarget {
    Mail {
        account_id: i64,
        thread_id: i64,
        subject: String,
        /// Sender's name, or address when there is no name.
        from: String,
        /// Date of the message (Unix ms).
        date: i64,
        /// First recipient (name, else address), with " +N" for more; empty
        /// when the message has none recorded.
        #[serde(default)]
        to: String,
    },
    /// The mail is gone (deleted, or never synced here); the link is kept.
    MailNotFound,
    Event,
    Task {
        task_id: i64,
        title: String,
    },
    TaskNotFound,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedLink {
    pub link: TaskLink,
    pub target: LinkTarget,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskActivity {
    pub id: i64,
    pub task_id: i64,
    pub kind: String,
    pub text: String,
    pub at: i64,
}

pub const ACTIVITY_GROUP_MINUTES: [u32; 7] = [0, 1, 5, 10, 15, 30, 60];

/// Groups a newest-first history into fixed windows anchored at each group's
/// newest entry. The stored records are never merged or discarded.
pub fn group_activity(activity: Vec<TaskActivity>, minutes: u32) -> Vec<Vec<TaskActivity>> {
    let window = i64::from(minutes) * 60_000;
    let mut groups: Vec<Vec<TaskActivity>> = Vec::new();
    for entry in activity {
        if minutes > 0
            && let Some(group) = groups.last_mut()
            && group[0]
                .at
                .checked_sub(entry.at)
                .is_some_and(|age| (0..=window).contains(&age))
        {
            group.push(entry);
        } else {
            groups.push(vec![entry]);
        }
    }
    groups
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NewTask {
    pub project_id: i64,
    /// `None` = the project's Inbox column.
    pub column_id: Option<i64>,
    pub title: String,
    pub description: String,
    pub due_at: Option<i64>,
    pub start_at: Option<i64>,
    pub priority: i64,
    pub context_id: Option<i64>,
    pub assignee_email: Option<String>,
    pub assignee_name: Option<String>,
    pub label_ids: Vec<i64>,
    pub from_mail: bool,
    /// Mark it as a quick capture (see `Task::quick_capture`).
    pub quick_capture: bool,
}

/// Partial update; an outer `None` leaves the field alone, an inner `None`
/// clears it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TaskPatch {
    pub title: Option<String>,
    pub description: Option<String>,
    pub due_at: Option<Option<i64>>,
    pub start_at: Option<Option<i64>>,
    pub priority: Option<i64>,
    pub context_id: Option<Option<i64>>,
    /// `(email, display-name snapshot)`.
    pub assignee: Option<Option<(String, String)>>,
    pub move_back_on_reply: Option<bool>,
    pub follow_up_at: Option<Option<i64>>,
    /// Hand-set percentage complete, 0-100; an inner `None` goes back to the
    /// checklist.
    pub percent: Option<Option<i64>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ColumnPatch {
    pub name: Option<String>,
    pub icon: Option<String>,
    pub colour: Option<String>,
    pub wip_limit: Option<Option<i64>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskFocus {
    Inbox,
    /// Open, due on or before the end of today (includes overdue).
    Today,
    /// Open, due after today.
    Upcoming,
    WaitingFor,
    FromEmail,
    Someday,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TaskFilter {
    pub project_id: Option<i64>,
    pub focus: Option<TaskFocus>,
    pub context_id: Option<i64>,
    pub label_id: Option<i64>,
    /// Only tasks with a link of this kind.
    pub linked_to: Option<LinkedTo>,
    /// Matches title, description and the subjects of linked mail.
    pub text: Option<String>,
    pub include_done: bool,
    /// End of "today" in UTC ms, computed by the UI from the user's zone.
    pub today_end_ms: i64,
}

/// What a task must be linked to for the "Linked to" filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkedTo {
    /// A mail received or sent.
    Mail,
    Event,
    /// Another task (blocks or depends on).
    Task,
}

impl LinkedTo {
    pub fn token(self) -> &'static str {
        match self {
            LinkedTo::Mail => "mail",
            LinkedTo::Event => "event",
            LinkedTo::Task => "task",
        }
    }

    pub fn parse(token: &str) -> Option<Self> {
        [LinkedTo::Mail, LinkedTo::Event, LinkedTo::Task]
            .into_iter()
            .find(|l| l.token() == token)
    }

    /// The link kinds that count, as stored.
    pub fn kinds(self) -> &'static [&'static str] {
        match self {
            LinkedTo::Mail => &["mail_received", "mail_sent"],
            LinkedTo::Event => &["event"],
            LinkedTo::Task => &["task_blocks", "task_depends"],
        }
    }
}

/// How the UI groups a task list. Grouping itself is done by the board view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskGroupBy {
    Status,
    Project,
    Context,
    Label,
    Due,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TaskCounts {
    pub inbox: i64,
    pub today: i64,
    pub upcoming: i64,
    pub waiting_for: i64,
    pub from_email: i64,
    pub someday: i64,
    /// Open tasks per project: `(project_id, count)`.
    pub per_project: Vec<(i64, i64)>,
    pub per_context: Vec<(i64, i64)>,
    pub per_label: Vec<(i64, i64)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveOutcome {
    pub task: Task,
    /// The target column now holds more open tasks than its WIP limit.
    pub wip_exceeded: bool,
}

pub trait TaskStore {
    // Projects and columns.
    fn ensure_default_project(&mut self) -> Result<()>;
    fn list_projects(&mut self) -> Result<Vec<TaskProject>>;
    fn create_project(&mut self, name: &str, colour: &str) -> Result<TaskProject>;
    /// Like `create_project`, with the chosen starting columns.
    fn create_project_with(
        &mut self,
        name: &str,
        colour: &str,
        columns: ColumnSet,
    ) -> Result<TaskProject>;
    fn update_project(&mut self, id: i64, name: &str, colour: &str) -> Result<()>;
    fn delete_project(&mut self, id: i64) -> Result<()>;
    fn list_columns(&mut self, project_id: i64) -> Result<Vec<TaskColumn>>;
    fn create_column(&mut self, project_id: i64, name: &str) -> Result<TaskColumn>;
    fn update_column(&mut self, id: i64, patch: ColumnPatch) -> Result<()>;
    /// Place the column after `after` (`None` = first).
    fn reorder_column(&mut self, id: i64, after: Option<i64>) -> Result<()>;
    fn set_column_collapsed(&mut self, id: i64, collapsed: bool) -> Result<()>;
    /// Tasks move to `move_to`, which must be another column of the project.
    fn delete_column(&mut self, id: i64, move_to: i64) -> Result<()>;

    // Tasks.
    fn create_task(&mut self, new: NewTask) -> Result<Task>;
    fn get_task(&mut self, id: i64) -> Result<Task>;
    fn update_task(&mut self, id: i64, patch: TaskPatch) -> Result<Task>;
    fn delete_task(&mut self, id: i64) -> Result<()>;
    /// Move to `column_id`, after task `after` (`None` = top of the column).
    fn move_task(&mut self, id: i64, column_id: i64, after: Option<i64>) -> Result<MoveOutcome>;
    /// Move a task to another project: it lands at the top of that project's
    /// Inbox column (or its first column when there is none) and is reopened.
    fn move_task_to_project(&mut self, id: i64, project_id: i64) -> Result<MoveOutcome>;
    fn complete_task(&mut self, id: i64) -> Result<Task>;
    fn reopen_task(&mut self, id: i64) -> Result<Task>;
    fn set_task_labels(&mut self, id: i64, label_ids: &[i64]) -> Result<()>;
    fn list_tasks(&mut self, filter: &TaskFilter) -> Result<Vec<Task>>;
    fn counts(&mut self, today_end_ms: i64) -> Result<TaskCounts>;
    fn list_activity(&mut self, task_id: i64) -> Result<Vec<TaskActivity>>;

    // Contexts and labels.
    fn list_contexts(&mut self) -> Result<Vec<TaskContext>>;
    fn create_context(&mut self, name: &str) -> Result<TaskContext>;
    fn rename_context(&mut self, id: i64, name: &str) -> Result<()>;
    fn delete_context(&mut self, id: i64) -> Result<()>;
    fn list_labels(&mut self) -> Result<Vec<TaskLabel>>;
    fn create_label(&mut self, name: &str, colour: &str) -> Result<TaskLabel>;
    fn update_label(&mut self, id: i64, name: &str, colour: &str) -> Result<()>;
    fn delete_label(&mut self, id: i64) -> Result<()>;

    // Checklist.
    fn list_checklist(&mut self, task_id: i64) -> Result<Vec<ChecklistItem>>;
    fn add_checklist_item(&mut self, task_id: i64, text: &str) -> Result<ChecklistItem>;
    fn update_checklist_item(
        &mut self,
        id: i64,
        text: Option<&str>,
        done: Option<bool>,
    ) -> Result<()>;
    fn delete_checklist_item(&mut self, id: i64) -> Result<()>;

    // Links.
    fn add_link(&mut self, task_id: i64, link: NewLink) -> Result<TaskLink>;
    fn remove_link(&mut self, id: i64) -> Result<()>;
    fn list_links(&mut self, task_id: i64) -> Result<Vec<ResolvedLink>>;
    /// Dependencies inside a project as (prerequisite id, dependent id).
    fn list_dependencies(&mut self, project_id: i64) -> Result<Vec<(i64, i64)>>;

    // More people on a task besides its first assignee.
    /// Add a person (address, optional name); the first assignee and people
    /// already added are refused quietly.
    fn add_co_assignee(&mut self, task_id: i64, email: &str, name: Option<&str>) -> Result<()>;
    fn remove_co_assignee(&mut self, task_id: i64, email: &str) -> Result<()>;
    /// Everyone added to any task, as (task id, address, name), oldest first.
    fn list_co_assignees(&mut self) -> Result<Vec<(i64, String, Option<String>)>>;

    // Maintenance.
    /// Hard-delete tombstones older than `older_than_ms`; returns rows purged.
    fn purge_tombstones(&mut self, older_than_ms: i64) -> Result<usize>;
}

/// A reply that `SqliteTaskStore::note_replies_detailed` recorded on a task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepliedTask {
    pub task_id: i64,
    pub title: String,
    /// Subject of the incoming mail.
    pub subject: String,
    /// The task left Waiting for because of this reply.
    pub moved_back: bool,
}

/// A task whose follow-up time passed with no reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FollowUpDue {
    pub task_id: i64,
    pub title: String,
    /// Whole days since the mail was sent.
    pub days: i64,
}

/// The task a mail thread is linked to, for the message list and the mail
/// sidebar's smart folders.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadTask {
    pub thread_id: i64,
    pub task_id: i64,
    pub title: String,
    /// Name of the task's column ("Inbox", "Next actions", "Done" ...).
    pub status: String,
    pub status_kind: ColumnKind,
    pub due_at: Option<i64>,
    /// In a Waiting for column and nothing has come in since the link.
    pub waiting_on_reply: bool,
}

/// What happens to a task once its email has been sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AfterSend {
    /// Move it to Waiting for.
    Waiting,
    /// Leave it where it is.
    Keep,
    /// Mark it done.
    Done,
}

/// The message that was just sent for a task.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SentMail {
    pub account_email: String,
    pub thread_id: i64,
    pub message_id: String,
}

/// What the user chose in the "New task from email" dialog.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskDraft {
    /// `None` = the thread's subject.
    pub title: Option<String>,
    /// `None` = the first project.
    pub project_id: Option<i64>,
    /// The column kind to land in; a project without it uses its Inbox.
    pub status: ColumnKind,
    pub due_at: Option<i64>,
    pub context_id: Option<i64>,
    pub label_ids: Vec<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewLink {
    pub kind: LinkKind,
    pub account_email: Option<String>,
    pub thread_id: Option<i64>,
    pub message_id: Option<String>,
    pub event_uid: Option<String>,
    pub other_task_uid: Option<String>,
}

#[cfg(test)]
mod tests;
