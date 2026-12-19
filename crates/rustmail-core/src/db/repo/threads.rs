use crate::error::Result;
use crate::models::*;
use rusqlite::{Connection, OptionalExtension, Row, params};

use super::{parse_addrs, parse_json_column};

fn summary_from_row(row: &Row) -> rusqlite::Result<ThreadSummary> {
    Ok(ThreadSummary {
        id: row.get("id")?,
        account_id: row.get("account_id")?,
        account_email: row.get("account_email")?,
        account_addresses: parse_json_column(&row.get::<_, String>("account_addresses")?, 3)?,
        subject: row.get::<_, Option<String>>("subject")?.unwrap_or_default(),
        snippet: row.get("snippet")?,
        participants: parse_addrs(&row.get::<_, String>("participants_json")?, 6)?,
        last_message_at: row.get("last_message_at")?,
        message_count: row.get("message_count")?,
        unread_count: row.get("unread_count")?,
        is_starred: row.get::<_, i64>("starred_count")? > 0,
        has_attachments: row.get::<_, i64>("attachment_count")? > 0,
        has_replied: row.get::<_, i64>("has_replied")? > 0,
        is_important: row.get::<_, i64>("is_important")? > 0,
        snoozed_until: row.get("snoozed_until")?,
        labels: parse_id_list(
            &row.get::<_, Option<String>>("label_ids")?
                .unwrap_or_default(),
        ),
        server_missing: row.get::<_, i64>("server_missing")? > 0,
    })
}

/// Parse a SQLite `group_concat` result ("1,3,5") into a list of ids.
fn parse_id_list(csv: &str) -> Vec<i64> {
    csv.split(',')
        .filter_map(|s| s.trim().parse().ok())
        .collect()
}

const SUMMARY_SELECT: &str = "
    SELECT t.id, t.account_id, a.email AS account_email,
           COALESCE((SELECT json_group_array(si.email)
                     FROM sender_identities si
                     WHERE si.account_id=t.account_id
                       AND (si.is_primary=1 OR si.verification_status='accepted')), '[]')
             AS account_addresses,
           (SELECT COALESCE(m.local_subject_prefix, '') || m.subject
              FROM messages m WHERE m.thread_id = t.id ORDER BY m.date DESC LIMIT 1) AS subject,
           t.snippet, t.participants_json, t.last_message_at, t.message_count,
           t.unread_count, t.starred_count, t.attachment_count,
           EXISTS (
               SELECT 1 FROM messages reply
               JOIN message_refs mr ON mr.message_id = reply.id
               WHERE reply.thread_id = t.id
                 AND reply.is_outgoing = 1
                 AND reply.is_draft = 0
           ) AS has_replied,
           EXISTS (
               SELECT 1 FROM messages imp
               WHERE imp.thread_id = t.id AND imp.importance = 1 AND imp.is_draft = 0
           ) AS is_important,
           EXISTS (
               SELECT 1 FROM messages gone
               WHERE gone.thread_id = t.id AND gone.server_missing = 1
           ) AS server_missing,
           s.wake_at AS snoozed_until,
           (SELECT group_concat(DISTINCT ml.label_id) FROM message_labels ml
              JOIN messages ml_m ON ml_m.id = ml.message_id
              WHERE ml_m.thread_id = t.id) AS label_ids
    FROM threads t
    JOIN accounts a ON a.id = t.account_id
    LEFT JOIN snoozes s ON s.thread_id = t.id";

pub fn create(
    conn: &Connection,
    account_id: i64,
    gm_thrid: Option<&str>,
    subject_norm: &str,
) -> Result<i64> {
    conn.execute(
        "INSERT INTO threads (account_id, gm_thrid, subject_norm) VALUES (?1,?2,?3)",
        params![account_id, gm_thrid, subject_norm],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn by_gm_thrid(conn: &Connection, account_id: i64, gm_thrid: &str) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT id FROM threads WHERE account_id = ?1 AND gm_thrid = ?2 LIMIT 1",
            params![account_id, gm_thrid],
            |r| r.get(0),
        )
        .optional()?)
}

pub fn by_jmap_id(conn: &Connection, account_id: i64, jmap_id: &str) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT id FROM threads WHERE account_id = ?1 AND jmap_id = ?2 LIMIT 1",
            params![account_id, jmap_id],
            |row| row.get(0),
        )
        .optional()?)
}

pub fn create_jmap(
    conn: &Connection,
    account_id: i64,
    jmap_id: &str,
    subject_norm: &str,
) -> Result<i64> {
    conn.execute(
        "INSERT INTO threads (account_id, jmap_id, subject_norm) VALUES (?1, ?2, ?3)",
        params![account_id, jmap_id, subject_norm],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Thread that contains a message whose RFC Message-ID is in `refs`.
pub fn by_references(conn: &Connection, account_id: i64, refs: &[String]) -> Result<Option<i64>> {
    for r in refs {
        let hit: Option<i64> = conn
            .query_row(
                "SELECT m.thread_id FROM messages m
                 WHERE m.account_id = ?1 AND m.message_id = ?2 AND m.thread_id IS NOT NULL
                 LIMIT 1",
                params![account_id, r],
                |row| row.get(0),
            )
            .optional()?;
        if hit.is_some() {
            return Ok(hit);
        }
        // Also match messages that themselves referenced r (sibling replies).
        let hit: Option<i64> = conn
            .query_row(
                "SELECT m.thread_id FROM message_refs mr
                 JOIN messages m ON m.id = mr.message_id
                 WHERE m.account_id = ?1 AND mr.ref_message_id = ?2 AND m.thread_id IS NOT NULL
                 LIMIT 1",
                params![account_id, r],
                |row| row.get(0),
            )
            .optional()?;
        if hit.is_some() {
            return Ok(hit);
        }
    }
    Ok(None)
}

/// Subject fallback: same normalized subject, activity within the window.
pub fn by_subject(
    conn: &Connection,
    account_id: i64,
    subject_norm: &str,
    since_ms: i64,
) -> Result<Option<i64>> {
    if subject_norm.is_empty() {
        return Ok(None);
    }
    Ok(conn
        .query_row(
            "SELECT id FROM threads
             WHERE account_id = ?1 AND subject_norm = ?2 AND last_message_at >= ?3
             ORDER BY last_message_at DESC LIMIT 1",
            params![account_id, subject_norm, since_ms],
            |r| r.get(0),
        )
        .optional()?)
}

/// Recompute a thread's denormalized aggregates from its messages.
pub fn recompute(conn: &Connection, thread_id: i64) -> Result<()> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get(0),
        )
        .optional()?;
    if exists.unwrap_or(0) == 0 {
        conn.execute("DELETE FROM threads WHERE id = ?1", params![thread_id])?;
        return Ok(());
    }
    conn.execute(
        "UPDATE threads SET
            last_message_at = (SELECT COALESCE(MAX(date),0) FROM messages WHERE thread_id = ?1),
            message_count   = (SELECT COUNT(*) FROM messages WHERE thread_id = ?1),
            unread_count    = (SELECT COUNT(*) FROM messages WHERE thread_id = ?1 AND is_read = 0 AND is_draft = 0),
            starred_count   = (SELECT COUNT(*) FROM messages WHERE thread_id = ?1 AND is_starred = 1),
            attachment_count= (SELECT COUNT(*) FROM messages WHERE thread_id = ?1 AND has_attachments = 1),
            snippet         = COALESCE((SELECT snippet FROM messages WHERE thread_id = ?1 ORDER BY date DESC LIMIT 1), '')
         WHERE id = ?1",
        params![thread_id],
    )?;
    // Participants: distinct senders, most recent first, capped at 5.
    let mut stmt = conn.prepare(
        "SELECT from_name, from_addr, MAX(date) FROM messages
         WHERE thread_id = ?1 AND from_addr IS NOT NULL
         GROUP BY LOWER(from_addr) ORDER BY MAX(date) DESC LIMIT 5",
    )?;
    let parts = stmt
        .query_map(params![thread_id], |r| {
            Ok(Address {
                name: r.get(0)?,
                email: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    conn.execute(
        "UPDATE threads SET participants_json = ?2 WHERE id = ?1",
        params![thread_id, serde_json::to_string(&parts)?],
    )?;
    Ok(())
}

pub fn get_summary(conn: &Connection, thread_id: i64) -> Result<Option<ThreadSummary>> {
    let sql = format!("{SUMMARY_SELECT} WHERE t.id = ?1");
    let mut stmt = conn.prepare_cached(&sql)?;
    Ok(stmt
        .query_row(params![thread_id], summary_from_row)
        .optional()?)
}

/// Summaries for many threads in one query, returned in `thread_ids` order.
/// Ids that no longer exist are silently skipped. Plain `prepare` (not
/// cached): the placeholder arity varies per call and would pollute the
/// statement cache.
pub fn get_summaries(conn: &Connection, thread_ids: &[i64]) -> Result<Vec<ThreadSummary>> {
    if thread_ids.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = thread_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let sql = format!("{SUMMARY_SELECT} WHERE t.id IN ({placeholders})");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(
            rusqlite::params_from_iter(thread_ids.iter()),
            summary_from_row,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut by_id: std::collections::HashMap<i64, ThreadSummary> =
        rows.into_iter().map(|t| (t.id, t)).collect();
    Ok(thread_ids
        .iter()
        .filter_map(|id| by_id.remove(id))
        .collect())
}

/// Which inbox tab to filter to. Overlay tabs (Split/AutoLabel) read the single
/// resolved `threads.routed_tab` so a thread appears in exactly one; the
/// Important/Other defaults catch everything still unrouted. Manual (user)
/// labels are a cross-cutting filter, not a routed tab.
pub enum TabFilter {
    Important,
    Other,
    Split(i64),
    AutoLabel(i64),
    ManualLabel(i64),
}

pub struct ListArgs {
    pub view: View,
    pub tab: Option<TabFilter>,
    pub account_id: Option<i64>,
    /// Restrict to threads with a message in this folder (user-folder view).
    pub folder_id: Option<i64>,
    pub cursor: Option<ThreadCursor>,
    pub limit: i64,
}

/// Important/Other follows the newest incoming message. Requiring every
/// historical message to have the same type made mixed threads match neither
/// tab (for example, an automated notification followed by a human reply).
const HUMAN_BUCKET: &str = "(SELECT m.is_automated FROM messages m
        WHERE m.thread_id = t.id AND m.is_draft = 0 AND m.is_outgoing = 0
        ORDER BY m.date DESC, m.id DESC LIMIT 1) = 0";

const AUTO_BUCKET: &str = "(SELECT m.is_automated FROM messages m
        WHERE m.thread_id = t.id AND m.is_draft = 0 AND m.is_outgoing = 0
        ORDER BY m.date DESC, m.id DESC LIMIT 1) = 1";

/// A conversation has an open task linked to one of its mail (through the
/// Message-ID, like the task engine does). `waiting` narrows it to a task in
/// Waiting for whose conversation has had no incoming message since the link.
pub(crate) fn task_link_exists(waiting: bool) -> String {
    let waiting_sql = if waiting {
        "JOIN task_columns tc ON tc.id = tk.column_id AND tc.kind = 'waiting'
         AND NOT EXISTS (SELECT 1 FROM messages x
                          WHERE x.thread_id = t.id AND x.is_outgoing = 0
                            AND x.date > l.created_at)"
    } else {
        ""
    };
    format!(
        "EXISTS (SELECT 1 FROM task_links l
                 JOIN tasks tk ON tk.id = l.task_id
                  AND tk.deleted_at IS NULL AND tk.completed_at IS NULL
                 {waiting_sql}
                 JOIN messages lm ON lm.message_id = l.message_id AND lm.thread_id = t.id
                 JOIN accounts la ON la.id = lm.account_id
                  AND (l.account_email IS NULL OR la.email = l.account_email)
                 WHERE l.deleted_at IS NULL AND l.kind IN ('mail_received', 'mail_sent'))"
    )
}

/// The WHERE clause for one mail-list scope. Conversations match when any of
/// their messages does; messages match on their own folders, flags and labels.
/// Snooze, tab routing and task links belong to the conversation in both
/// groupings, so a message list joins each message's thread as `t`.
fn build_filter(
    args: &ListArgs,
    grouping: MailGrouping,
    include_cursor: bool,
    ascending: bool,
) -> (String, Vec<Box<dyn rusqlite::types::ToSql>>) {
    let mut where_clauses: Vec<String> = Vec::new();
    let mut bind: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    let messages = grouping == MailGrouping::Messages;

    let role_exists = |role: &str, bind: &mut Vec<Box<dyn rusqlite::types::ToSql>>| {
        bind.push(Box::new(role.to_string()));
        if messages {
            return format!(
                "(EXISTS (SELECT 1 FROM folders f WHERE f.id = m.folder_id AND f.role = ?{0})
                  OR (a.provider = 'gmail' AND EXISTS (
                        SELECT 1 FROM message_folders mf
                        JOIN folders f ON f.id = mf.folder_id
                        WHERE mf.message_id = m.id AND f.role = ?{0}
                  )))",
                bind.len(),
            );
        }
        format!(
            "(EXISTS (SELECT 1 FROM messages m JOIN folders f ON f.id = m.folder_id
                      WHERE m.thread_id = t.id AND f.role = ?{0})
              OR EXISTS (
                    SELECT 1 FROM messages m
                    JOIN accounts ma ON ma.id = m.account_id AND ma.provider = 'gmail'
                    JOIN message_folders mf ON mf.message_id = m.id
                    JOIN folders f ON f.id = mf.folder_id
                    WHERE m.thread_id = t.id AND f.role = ?{0}
              ))",
            bind.len(),
        )
    };

    match args.view {
        View::Inbox => {
            let c = role_exists(roles::INBOX, &mut bind);
            where_clauses.push(c);
            where_clauses.push("s.thread_id IS NULL".into());
        }
        View::Starred if messages => where_clauses.push("m.is_starred = 1".into()),
        View::Starred => where_clauses.push("t.starred_count > 0".into()),
        View::Snoozed => where_clauses.push("s.thread_id IS NOT NULL".into()),
        View::Sent => {
            let c = role_exists(roles::SENT, &mut bind);
            where_clauses.push(c);
        }
        View::Drafts if messages => {
            bind.push(Box::new(roles::DRAFTS.to_string()));
            where_clauses.push(format!(
                "(m.is_draft = 1 AND (
                    EXISTS (SELECT 1 FROM folders f WHERE f.id = m.folder_id AND f.role = ?{0})
                    OR (a.provider = 'gmail' AND EXISTS (
                         SELECT 1 FROM message_folders mf
                         JOIN folders f ON f.id = mf.folder_id
                         WHERE mf.message_id = m.id AND f.role = ?{0}))))",
                bind.len()
            ));
        }
        View::Drafts => {
            bind.push(Box::new(roles::DRAFTS.to_string()));
            where_clauses.push(format!(
                "(EXISTS (SELECT 1 FROM messages m JOIN folders f ON f.id = m.folder_id
                          WHERE m.thread_id = t.id AND m.is_draft = 1 AND f.role = ?{0})
                  OR EXISTS (
                       SELECT 1 FROM messages m
                       JOIN accounts ma ON ma.id = m.account_id AND ma.provider = 'gmail'
                       JOIN message_folders mf ON mf.message_id = m.id
                       JOIN folders f ON f.id = mf.folder_id
                       WHERE m.thread_id = t.id AND m.is_draft = 1 AND f.role = ?{0}
                  ))",
                bind.len()
            ));
        }
        View::Done => {
            let c = role_exists(roles::ARCHIVE, &mut bind);
            let inbox = role_exists(roles::INBOX, &mut bind);
            where_clauses.push(c);
            where_clauses.push(format!("NOT {inbox}"));
        }
        View::Trash => {
            let c = role_exists(roles::TRASH, &mut bind);
            where_clauses.push(c);
        }
        View::Spam => {
            let c = role_exists(roles::SPAM, &mut bind);
            where_clauses.push(c);
        }
        View::All => {}
        View::WithTasks => where_clauses.push(task_link_exists(false)),
        View::WaitingOnReply => where_clauses.push(task_link_exists(true)),
    }

    let account_column = if messages {
        "m.account_id"
    } else {
        "t.account_id"
    };
    if let Some(acc) = args.account_id {
        bind.push(Box::new(acc));
        where_clauses.push(format!("{account_column} = ?{}", bind.len()));
    }
    match &args.tab {
        Some(TabFilter::Important) => where_clauses.push(format!(
            "(t.routed_tab = 'important'
              OR ((t.routed_tab IS NULL OR t.routed_tab = 'pending') AND ({HUMAN_BUCKET})))"
        )),
        Some(TabFilter::Other) => where_clauses.push(format!(
            "(t.routed_tab = 'other'
              OR ((t.routed_tab IS NULL OR t.routed_tab = 'pending') AND ({AUTO_BUCKET})))"
        )),
        Some(TabFilter::Split(id)) => {
            bind.push(Box::new(format!("split:{id}")));
            where_clauses.push(format!("t.routed_tab = ?{}", bind.len()));
        }
        Some(TabFilter::AutoLabel(id)) => {
            bind.push(Box::new(format!("label:{id}")));
            where_clauses.push(format!("t.routed_tab = ?{}", bind.len()));
        }
        Some(TabFilter::ManualLabel(id)) if messages => {
            bind.push(Box::new(*id));
            where_clauses.push(format!(
                "EXISTS (SELECT 1 FROM message_labels ml
                         WHERE ml.message_id = m.id AND ml.label_id = ?{})",
                bind.len()
            ));
        }
        Some(TabFilter::ManualLabel(id)) => {
            bind.push(Box::new(*id));
            where_clauses.push(format!(
                "EXISTS (SELECT 1 FROM message_labels ml JOIN messages m ON m.id = ml.message_id
                         WHERE m.thread_id = t.id AND ml.label_id = ?{})",
                bind.len()
            ));
        }
        None => {}
    }
    if let Some(folder_id) = args.folder_id
        && messages
    {
        bind.push(Box::new(folder_id));
        where_clauses.push(format!(
            "(m.folder_id = ?{0}
              OR (a.provider = 'gmail' AND EXISTS (
                    SELECT 1 FROM message_folders mf
                    WHERE mf.message_id = m.id AND mf.folder_id = ?{0}
              )))",
            bind.len()
        ));
    } else if let Some(folder_id) = args.folder_id {
        bind.push(Box::new(folder_id));
        where_clauses.push(format!(
            "EXISTS (SELECT 1 FROM messages m
                     WHERE m.thread_id = t.id AND (
                       m.folder_id = ?{0}
                       OR (
                         EXISTS (SELECT 1 FROM accounts ma
                                 WHERE ma.id = m.account_id AND ma.provider = 'gmail')
                         AND EXISTS (SELECT 1 FROM message_folders mf
                                     WHERE mf.message_id = m.id AND mf.folder_id = ?{0})
                       )
                     ))",
            bind.len()
        ));
    }
    if include_cursor
        && !messages
        && let Some(cur) = args.cursor
    {
        bind.push(Box::new(cur.last_message_at));
        let timestamp_parameter = bind.len();
        bind.push(Box::new(cur.thread_id));
        let id_parameter = bind.len();
        let direction = if ascending { ">" } else { "<" };
        where_clauses.push(format!(
            "(t.last_message_at, t.id) {direction} (?{timestamp_parameter}, ?{id_parameter})"
        ));
    }

    let where_sql = if where_clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", where_clauses.join(" AND "))
    };
    (where_sql, bind)
}

pub fn list(conn: &Connection, args: &ListArgs) -> Result<ThreadPage> {
    list_ordered(conn, args, false)
}

/// `list`, oldest conversation first when `oldest_first` is set (the cursor
/// then continues forward in time).
pub fn list_ordered(conn: &Connection, args: &ListArgs, oldest_first: bool) -> Result<ThreadPage> {
    let (sql, bind) = list_sql(args, oldest_first);

    let mut stmt = conn.prepare(&sql)?;
    let params_ref: Vec<&dyn rusqlite::types::ToSql> = bind.iter().map(|b| b.as_ref()).collect();
    let mut threads = stmt
        .query_map(params_ref.as_slice(), summary_from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let next_cursor = if threads.len() as i64 > args.limit {
        threads.truncate(args.limit as usize);
        threads.last().map(|thread| ThreadCursor {
            last_message_at: thread.last_message_at,
            thread_id: thread.id,
        })
    } else {
        None
    };
    Ok(ThreadPage {
        threads,
        next_cursor,
    })
}

fn list_sql(args: &ListArgs, oldest_first: bool) -> (String, Vec<Box<dyn rusqlite::types::ToSql>>) {
    let (where_sql, bind) = build_filter(args, MailGrouping::Conversations, true, oldest_first);
    let order = if oldest_first { "ASC" } else { "DESC" };
    (
        format!(
            "{SUMMARY_SELECT} {where_sql}
             ORDER BY t.last_message_at {order}, t.id {order} LIMIT {}",
            args.limit + 1
        ),
        bind,
    )
}

/// Query-plan details for the exact list shape, including its cursor/filter.
pub fn list_query_plan(conn: &Connection, args: &ListArgs) -> Result<Vec<String>> {
    let (sql, bind) = list_sql(args, false);
    let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
    let params_ref: Vec<&dyn rusqlite::types::ToSql> = bind.iter().map(|b| b.as_ref()).collect();
    Ok(stmt
        .query_map(params_ref.as_slice(), |row| row.get(3))?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Count the exact result set represented by `ListArgs` without materializing
/// thread summaries or walking cursor pages. Keeping this on the same filter
/// builder as `list` prevents sidebar totals from drifting from list contents.
pub fn count(conn: &Connection, args: &ListArgs) -> Result<usize> {
    let (where_sql, bind) = build_filter(args, MailGrouping::Conversations, false, false);
    let sql = format!(
        "SELECT COUNT(*)
         FROM threads t
         JOIN accounts a ON a.id = t.account_id
         LEFT JOIN snoozes s ON s.thread_id = t.id
         {where_sql}"
    );
    let params_ref: Vec<&dyn rusqlite::types::ToSql> =
        bind.iter().map(|value| value.as_ref()).collect();
    let count = conn.query_row(&sql, params_ref.as_slice(), |row| row.get::<_, i64>(0))?;
    Ok(count.max(0) as usize)
}

fn message_summary_from_row(row: &Row) -> rusqlite::Result<MessageSummary> {
    Ok(MessageSummary {
        id: row.get("id")?,
        thread_id: row.get("thread_id")?,
        account_id: row.get("account_id")?,
        account_email: row.get("account_email")?,
        account_addresses: parse_json_column(&row.get::<_, String>("account_addresses")?, 3)?,
        subject: row.get::<_, Option<String>>("subject")?.unwrap_or_default(),
        snippet: row.get("snippet")?,
        from: Address {
            name: row.get("from_name")?,
            email: row
                .get::<_, Option<String>>("from_addr")?
                .unwrap_or_default(),
        },
        to: parse_addrs(&row.get::<_, String>("to_json")?, 7)?,
        date: row.get("date")?,
        is_read: row.get::<_, i64>("is_read")? != 0,
        is_starred: row.get::<_, i64>("is_starred")? != 0,
        is_draft: row.get::<_, i64>("is_draft")? != 0,
        is_outgoing: row.get::<_, i64>("is_outgoing")? != 0,
        has_attachments: row.get::<_, i64>("has_attachments")? != 0,
        has_replied: row.get::<_, i64>("has_replied")? != 0,
        is_important: row.get::<_, i64>("importance")? == 1,
        snoozed_until: row.get("snoozed_until")?,
        labels: parse_id_list(
            &row.get::<_, Option<String>>("label_ids")?
                .unwrap_or_default(),
        ),
        server_missing: row.get::<_, i64>("server_missing")? != 0,
    })
}

/// A message as a list row, with its conversation joined as `t` for the
/// conversation-level filters `build_filter` shares between groupings.
const MESSAGE_SUMMARY_SELECT: &str = "
    SELECT m.id, m.thread_id, m.account_id, a.email AS account_email,
           COALESCE((SELECT json_group_array(si.email)
                     FROM sender_identities si
                     WHERE si.account_id = m.account_id
                       AND (si.is_primary = 1 OR si.verification_status = 'accepted')), '[]')
             AS account_addresses,
           COALESCE(m.local_subject_prefix, '') || m.subject AS subject,
           m.snippet, m.from_name, m.from_addr, m.to_json, m.date,
           m.is_read, m.is_starred, m.is_draft, m.is_outgoing, m.has_attachments, m.importance, m.server_missing,
           (m.message_id IS NOT NULL AND EXISTS (
               SELECT 1 FROM message_refs mr
               JOIN messages reply ON reply.id = mr.message_id
               WHERE mr.ref_message_id = m.message_id
                 AND reply.account_id = m.account_id
                 AND reply.is_outgoing = 1
                 AND reply.is_draft = 0
           )) AS has_replied,
           s.wake_at AS snoozed_until,
           (SELECT group_concat(ml.label_id) FROM message_labels ml
              WHERE ml.message_id = m.id) AS label_ids
    FROM messages m
    JOIN threads t ON t.id = m.thread_id
    JOIN accounts a ON a.id = m.account_id
    LEFT JOIN snoozes s ON s.thread_id = m.thread_id";

fn list_messages_sql(
    args: &ListArgs,
    cursor: Option<MessageCursor>,
    oldest_first: bool,
) -> (String, Vec<Box<dyn rusqlite::types::ToSql>>) {
    let (mut where_sql, mut bind) = build_filter(args, MailGrouping::Messages, false, false);
    if let Some(cursor) = cursor {
        bind.push(Box::new(cursor.date));
        let date_parameter = bind.len();
        bind.push(Box::new(cursor.message_id));
        let id_parameter = bind.len();
        let direction = if oldest_first { ">" } else { "<" };
        let clause = format!("(m.date, m.id) {direction} (?{date_parameter}, ?{id_parameter})");
        where_sql = if where_sql.is_empty() {
            format!("WHERE {clause}")
        } else {
            format!("{where_sql} AND {clause}")
        };
    }
    let order = if oldest_first { "ASC" } else { "DESC" };
    (
        format!(
            "{MESSAGE_SUMMARY_SELECT} {where_sql}
             ORDER BY m.date {order}, m.id {order} LIMIT {}",
            args.limit + 1
        ),
        bind,
    )
}

/// Summaries for many messages in one query, returned in `message_ids` order.
/// Ids that no longer exist, or have no conversation yet, are skipped.
pub fn get_message_summaries(
    conn: &Connection,
    message_ids: &[i64],
) -> Result<Vec<MessageSummary>> {
    if message_ids.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = message_ids
        .iter()
        .map(|_| "?")
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!("{MESSAGE_SUMMARY_SELECT} WHERE m.id IN ({placeholders})");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(
            rusqlite::params_from_iter(message_ids.iter()),
            message_summary_from_row,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut by_id: std::collections::HashMap<i64, MessageSummary> =
        rows.into_iter().map(|m| (m.id, m)).collect();
    Ok(message_ids
        .iter()
        .filter_map(|id| by_id.remove(id))
        .collect())
}

/// One page of the message timeline (newest first) for the scope in `args`.
/// `args.cursor` is ignored; messages page by `cursor`.
pub fn list_messages(
    conn: &Connection,
    args: &ListArgs,
    cursor: Option<MessageCursor>,
) -> Result<MessagePage> {
    list_messages_ordered(conn, args, cursor, false)
}

/// `list_messages`, oldest first when `oldest_first` is set.
pub fn list_messages_ordered(
    conn: &Connection,
    args: &ListArgs,
    cursor: Option<MessageCursor>,
    oldest_first: bool,
) -> Result<MessagePage> {
    let (sql, bind) = list_messages_sql(args, cursor, oldest_first);
    let mut stmt = conn.prepare(&sql)?;
    let params_ref: Vec<&dyn rusqlite::types::ToSql> = bind.iter().map(|b| b.as_ref()).collect();
    let mut messages = stmt
        .query_map(params_ref.as_slice(), message_summary_from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let next_cursor = if messages.len() as i64 > args.limit {
        messages.truncate(args.limit as usize);
        messages.last().map(|message| MessageCursor {
            date: message.date,
            message_id: message.id,
        })
    } else {
        None
    };
    Ok(MessagePage {
        messages,
        next_cursor,
    })
}

/// Exact number of messages a message list for `args` holds.
pub fn count_messages(conn: &Connection, args: &ListArgs) -> Result<usize> {
    let (where_sql, bind) = build_filter(args, MailGrouping::Messages, false, false);
    let sql = format!(
        "SELECT COUNT(*)
         FROM messages m
         JOIN threads t ON t.id = m.thread_id
         JOIN accounts a ON a.id = m.account_id
         LEFT JOIN snoozes s ON s.thread_id = m.thread_id
         {where_sql}"
    );
    let params_ref: Vec<&dyn rusqlite::types::ToSql> =
        bind.iter().map(|value| value.as_ref()).collect();
    let count = conn.query_row(&sql, params_ref.as_slice(), |row| row.get::<_, i64>(0))?;
    Ok(count.max(0) as usize)
}

/// Threads that still hold an unread message in `folder_id` (drafts do not
/// count), oldest first, for "mark all as read".
pub fn unread_thread_ids_in_folder(conn: &Connection, folder_id: i64) -> Result<Vec<i64>> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT thread_id FROM messages
         WHERE folder_id = ?1 AND is_read = 0 AND is_draft = 0 AND thread_id IS NOT NULL
         ORDER BY thread_id",
    )?;
    let ids = stmt
        .query_map(params![folder_id], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unread_threads_in_a_folder_skip_read_mail_drafts_and_other_folders() {
        let conn = crate::db::testutil::conn();
        crate::db::testutil::seed_account(&conn);
        let (unread, _) = crate::db::testutil::seed_message(&conn, "a@example.com", "One", false);
        let (read, read_message) =
            crate::db::testutil::seed_message(&conn, "b@example.com", "Two", false);
        conn.execute(
            "UPDATE messages SET is_read = 1 WHERE id = ?1",
            params![read_message],
        )
        .unwrap();
        let (draft, draft_message) =
            crate::db::testutil::seed_message(&conn, "c@example.com", "Three", false);
        conn.execute(
            "UPDATE messages SET is_draft = 1 WHERE id = ?1",
            params![draft_message],
        )
        .unwrap();
        let (elsewhere, elsewhere_message) =
            crate::db::testutil::seed_message(&conn, "d@example.com", "Four", false);
        conn.execute(
            "INSERT INTO folders (id, account_id, imap_name, role) VALUES (2,1,'Other','archive')",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE messages SET folder_id = 2 WHERE id = ?1",
            params![elsewhere_message],
        )
        .unwrap();

        let ids = unread_thread_ids_in_folder(&conn, 1).unwrap();
        assert!(ids.contains(&unread));
        assert!(!ids.contains(&read) && !ids.contains(&draft));
        assert!(!ids.contains(&elsewhere));
        assert_eq!(
            unread_thread_ids_in_folder(&conn, 2).unwrap(),
            vec![elsewhere]
        );
    }

    #[test]
    fn a_thread_is_important_when_a_received_message_is_high() {
        let conn = crate::db::testutil::conn();
        crate::db::testutil::seed_account(&conn);
        let (thread_id, message_id) =
            crate::db::testutil::seed_message(&conn, "sender@example.com", "Urgent", false);
        assert!(!get_summary(&conn, thread_id).unwrap().unwrap().is_important);
        conn.execute(
            "UPDATE messages SET importance = 2 WHERE id = ?1",
            params![message_id],
        )
        .unwrap();
        assert!(
            !get_summary(&conn, thread_id).unwrap().unwrap().is_important,
            "low is not shown"
        );
        conn.execute(
            "UPDATE messages SET importance = 1 WHERE id = ?1",
            params![message_id],
        )
        .unwrap();
        assert!(get_summary(&conn, thread_id).unwrap().unwrap().is_important);
        // A draft marked high by its own writer does not count.
        conn.execute(
            "UPDATE messages SET is_draft = 1 WHERE id = ?1",
            params![message_id],
        )
        .unwrap();
        assert!(!get_summary(&conn, thread_id).unwrap().unwrap().is_important);
    }

    #[test]
    fn importance_read_from_a_fetched_body_marks_the_thread() {
        let conn = crate::db::testutil::conn();
        crate::db::testutil::seed_account(&conn);
        let (thread_id, message_id) =
            crate::db::testutil::seed_message(&conn, "sender@example.com", "Older", false);
        assert!(!get_summary(&conn, thread_id).unwrap().unwrap().is_important);
        crate::db::repo::messages::set_importance(&conn, message_id, 1).unwrap();
        assert!(get_summary(&conn, thread_id).unwrap().unwrap().is_important);
        crate::db::repo::messages::set_importance(&conn, message_id, 0).unwrap();
        assert!(!get_summary(&conn, thread_id).unwrap().unwrap().is_important);
    }

    #[test]
    fn summary_reports_only_sent_replies_as_replied() {
        let conn = crate::db::testutil::conn();
        crate::db::testutil::seed_account(&conn);
        let (thread_id, _) =
            crate::db::testutil::seed_message(&conn, "sender@example.com", "Update", false);

        assert!(!get_summary(&conn, thread_id).unwrap().unwrap().has_replied);

        let insert_message = |uid: i64,
                              message_id: &str,
                              is_draft: bool,
                              is_outgoing: bool,
                              references_original: bool| {
            let from_addr = if is_outgoing {
                "me@test.dev"
            } else {
                "sender@example.com"
            };
            conn.execute(
                "INSERT INTO messages (thread_id, account_id, folder_id, uid, message_id, subject,
                 from_addr, date, is_read, is_draft, is_outgoing)
                 VALUES (?1, 1, 1, ?2, ?3, 'Re: Update', ?4, 1100, 1, ?5, ?6)",
                params![
                    thread_id,
                    uid,
                    message_id,
                    from_addr,
                    is_draft as i64,
                    is_outgoing as i64
                ],
            )
            .unwrap();
            if references_original {
                let reply_id = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO message_refs (message_id, ref_message_id) VALUES (?1, 'mid-1')",
                    params![reply_id],
                )
                .unwrap();
            }
        };

        insert_message(2, "incoming-reply-mid", false, false, true);
        assert!(!get_summary(&conn, thread_id).unwrap().unwrap().has_replied);

        insert_message(3, "draft-reply-mid", true, true, true);
        assert!(!get_summary(&conn, thread_id).unwrap().unwrap().has_replied);

        insert_message(4, "sent-new-message-mid", false, true, false);
        assert!(!get_summary(&conn, thread_id).unwrap().unwrap().has_replied);

        insert_message(5, "sent-reply-mid", false, true, true);
        recompute(&conn, thread_id).unwrap();

        assert!(get_summary(&conn, thread_id).unwrap().unwrap().has_replied);
    }

    #[test]
    fn scalar_count_matches_the_unpaginated_list_filter() {
        let conn = crate::db::testutil::conn();
        crate::db::testutil::seed_account(&conn);
        for subject in ["one", "two", "three"] {
            crate::db::testutil::seed_message(&conn, "sender@example.com", subject, false);
        }

        let args = ListArgs {
            view: View::Inbox,
            tab: None,
            account_id: Some(1),
            folder_id: Some(1),
            cursor: None,
            limit: 2,
        };
        let page = list(&conn, &args).unwrap();

        assert_eq!(page.threads.len(), 2);
        assert!(page.next_cursor.is_some());
        assert_eq!(count(&conn, &args).unwrap(), 3);
    }

    #[test]
    fn keyset_cursor_never_skips_threads_with_the_same_timestamp() {
        let conn = crate::db::testutil::conn();
        crate::db::testutil::seed_account(&conn);
        for subject in ["one", "two", "three"] {
            crate::db::testutil::seed_message(&conn, "sender@example.com", subject, false);
        }

        let first = list(
            &conn,
            &ListArgs {
                view: View::Inbox,
                tab: None,
                account_id: None,
                folder_id: None,
                cursor: None,
                limit: 2,
            },
        )
        .unwrap();
        let second = list(
            &conn,
            &ListArgs {
                view: View::Inbox,
                tab: None,
                account_id: None,
                folder_id: None,
                cursor: first.next_cursor,
                limit: 2,
            },
        )
        .unwrap();

        let ids = first
            .threads
            .iter()
            .chain(second.threads.iter())
            .map(|thread| thread.id)
            .collect::<Vec<_>>();
        assert_eq!(ids, vec![3, 2, 1]);
        assert!(second.next_cursor.is_none());
    }

    #[test]
    fn oldest_first_lists_pages_forward_without_skipping_or_repeating() {
        let conn = crate::db::testutil::conn();
        crate::db::testutil::seed_account(&conn);
        for subject in ["one", "two", "three"] {
            crate::db::testutil::seed_message(&conn, "sender@example.com", subject, false);
        }
        let args = |cursor| ListArgs {
            view: View::Inbox,
            tab: None,
            account_id: None,
            folder_id: None,
            cursor,
            limit: 2,
        };
        let first = list_ordered(&conn, &args(None), true).unwrap();
        let second = list_ordered(&conn, &args(first.next_cursor), true).unwrap();
        let ids = first
            .threads
            .iter()
            .chain(second.threads.iter())
            .map(|thread| thread.id)
            .collect::<Vec<_>>();
        assert_eq!(ids, vec![1, 2, 3]);
        assert!(second.next_cursor.is_none());
        let newest: Vec<i64> = list(&conn, &args(None))
            .unwrap()
            .threads
            .iter()
            .map(|thread| thread.id)
            .collect();
        assert_eq!(newest, vec![3, 2]);
    }

    #[test]
    fn account_keyset_cursor_seeks_the_recent_index() {
        let conn = crate::db::testutil::conn();
        crate::db::testutil::seed_account(&conn);
        for subject in ["one", "two", "three"] {
            crate::db::testutil::seed_message(&conn, "sender@example.com", subject, false);
        }
        let args = ListArgs {
            view: View::Inbox,
            tab: None,
            account_id: Some(1),
            folder_id: None,
            cursor: Some(ThreadCursor {
                last_message_at: i64::MAX,
                thread_id: i64::MAX,
            }),
            limit: 2,
        };
        let plan = list_query_plan(&conn, &args).unwrap();
        assert!(
            plan.iter().any(|line| {
                line.contains("idx_threads_recent") && line.contains("last_message_at<?")
            }),
            "keyset cursor must seek by account and timestamp: {plan:?}"
        );
    }
}
