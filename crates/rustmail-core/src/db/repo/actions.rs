use crate::error::Result;
use crate::models::now_ms;
use rusqlite::{Connection, OptionalExtension, Row, params};

use super::parse_json_column;

#[derive(Debug, Clone)]
pub struct PendingAction {
    pub id: i64,
    pub account_id: i64,
    pub kind: String,
    pub message_id: Option<i64>,
    pub thread_id: Option<i64>,
    pub payload: serde_json::Value,
    pub state: String,
    pub attempts: i64,
    pub not_before: Option<i64>,
    pub created_at: i64,
}

fn from_row(row: &Row) -> rusqlite::Result<PendingAction> {
    let payload_json = row.get::<_, String>("payload")?;
    let payload = parse_json_column(&payload_json, 5)?;
    Ok(PendingAction {
        id: row.get("id")?,
        account_id: row.get("account_id")?,
        kind: row.get("kind")?,
        message_id: row.get("message_id")?,
        thread_id: row.get("thread_id")?,
        payload,
        state: row.get("state")?,
        attempts: row.get("attempts")?,
        not_before: row.get("not_before")?,
        created_at: row.get("created_at")?,
    })
}

pub fn enqueue(
    conn: &Connection,
    account_id: i64,
    kind: &str,
    message_id: Option<i64>,
    thread_id: Option<i64>,
    payload: &serde_json::Value,
    not_before: Option<i64>,
) -> Result<i64> {
    // A message only kept here (the server no longer has it) has nothing to
    // act on at the server: the change stays local, and a permanent delete
    // removes the copy at once. `0` stands for "no action was queued".
    if let Some(id) = message_id
        && kind != "send"
        && super::messages::is_server_missing(conn, id)?
    {
        if kind == "delete_permanently" {
            super::messages::delete(conn, id)?;
        }
        return Ok(0);
    }
    conn.execute(
        "INSERT INTO pending_actions (account_id, kind, message_id, thread_id, payload, not_before, created_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7)",
        params![
            account_id,
            kind,
            message_id,
            thread_id,
            serde_json::to_string(payload)?,
            not_before,
            now_ms()
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Due actions for one account, oldest first.
pub fn due(conn: &Connection, account_id: i64, now: i64, limit: i64) -> Result<Vec<PendingAction>> {
    // cal_% actions belong to the CalDAV task, not the IMAP executor.
    let mut stmt = conn.prepare(
        "SELECT id, account_id, kind, message_id, thread_id, payload, state,
                attempts, not_before, created_at
         FROM pending_actions
         WHERE account_id = ?1 AND state = 'pending' AND (not_before IS NULL OR not_before <= ?2)
           AND kind NOT LIKE 'cal!_%' ESCAPE '!'
         ORDER BY created_at ASC, id ASC LIMIT ?3",
    )?;
    let rows = stmt
        .query_map(params![account_id, now, limit], from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Due IMAP/local actions for one account. SMTP submission has a dedicated
/// worker so an Inbox sync can never hold an interactive send in the queue.
pub fn due_except_send(
    conn: &Connection,
    account_id: i64,
    now: i64,
    limit: i64,
) -> Result<Vec<PendingAction>> {
    let mut stmt = conn.prepare(
        "SELECT id, account_id, kind, message_id, thread_id, payload, state,
                attempts, not_before, created_at
         FROM pending_actions
         WHERE account_id = ?1 AND state = 'pending' AND (not_before IS NULL OR not_before <= ?2)
           AND kind NOT LIKE 'cal!_%' ESCAPE '!' AND kind <> 'send'
         ORDER BY created_at ASC, id ASC LIMIT ?3",
    )?;
    let rows = stmt
        .query_map(params![account_id, now, limit], from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Due SMTP submissions for one account, oldest first. Only the dedicated
/// outbound worker calls this query.
pub fn due_sends(
    conn: &Connection,
    account_id: i64,
    now: i64,
    limit: i64,
) -> Result<Vec<PendingAction>> {
    let mut stmt = conn.prepare(
        "SELECT id, account_id, kind, message_id, thread_id, payload, state,
                attempts, not_before, created_at
         FROM pending_actions
         WHERE account_id = ?1 AND state = 'pending' AND kind = 'send'
           AND (not_before IS NULL OR not_before <= ?2)
         ORDER BY created_at ASC, id ASC LIMIT ?3",
    )?;
    let rows = stmt
        .query_map(params![account_id, now, limit], from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Whether one account has more IMAP/SMTP actions ready to execute now.
/// CalDAV actions are owned by the calendar task and intentionally excluded.
pub fn has_due(conn: &Connection, account_id: i64, now: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM pending_actions
             WHERE account_id = ?1 AND state = 'pending'
               AND (not_before IS NULL OR not_before <= ?2)
               AND kind NOT LIKE 'cal!_%' ESCAPE '!'
         )",
        params![account_id, now],
        |row| row.get(0),
    )?)
}

pub fn has_due_except_send(conn: &Connection, account_id: i64, now: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM pending_actions
             WHERE account_id = ?1 AND state = 'pending'
               AND (not_before IS NULL OR not_before <= ?2)
               AND kind NOT LIKE 'cal!_%' ESCAPE '!' AND kind <> 'send'
         )",
        params![account_id, now],
        |row| row.get(0),
    )?)
}

pub fn has_due_sends(conn: &Connection, account_id: i64, now: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM pending_actions
             WHERE account_id = ?1 AND state = 'pending' AND kind = 'send'
               AND (not_before IS NULL OR not_before <= ?2)
         )",
        params![account_id, now],
        |row| row.get(0),
    )?)
}

/// Earliest future not_before across pending actions (for the scheduler).
/// Due CalDAV write actions (the calendar task's slice of the queue).
pub fn due_calendar(
    conn: &Connection,
    account_id: i64,
    now: i64,
    limit: i64,
) -> Result<Vec<PendingAction>> {
    let mut stmt = conn.prepare(
        "SELECT id, account_id, kind, message_id, thread_id, payload, state,
                attempts, not_before, created_at
         FROM pending_actions
         WHERE account_id = ?1 AND state = 'pending' AND (not_before IS NULL OR not_before <= ?2)
           AND kind LIKE 'cal!_%' ESCAPE '!'
         ORDER BY created_at ASC LIMIT ?3",
    )?;
    let rows = stmt
        .query_map(params![account_id, now, limit], from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub fn next_due_at(conn: &Connection) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT MIN(not_before) FROM pending_actions
             WHERE state = 'pending' AND not_before IS NOT NULL",
            [],
            |r| r.get::<_, Option<i64>>(0),
        )
        .optional()?
        .flatten())
}

pub fn next_mail_due_at(conn: &Connection) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT MIN(not_before) FROM pending_actions
             WHERE state = 'pending' AND not_before IS NOT NULL
               AND kind NOT LIKE 'cal!_%' ESCAPE '!'",
            [],
            |r| r.get::<_, Option<i64>>(0),
        )
        .optional()?
        .flatten())
}

pub fn next_send_due_at(conn: &Connection, account_id: i64) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT MIN(COALESCE(not_before, created_at)) FROM pending_actions
             WHERE account_id = ?1 AND state = 'pending' AND kind = 'send'",
            params![account_id],
            |r| r.get::<_, Option<i64>>(0),
        )
        .optional()?
        .flatten())
}

pub fn get(conn: &Connection, id: i64) -> Result<Option<PendingAction>> {
    let mut stmt = conn.prepare(
        "SELECT id, account_id, kind, message_id, thread_id, payload, state,
                attempts, not_before, created_at
         FROM pending_actions WHERE id = ?1",
    )?;
    Ok(stmt.query_row(params![id], from_row).optional()?)
}

pub fn set_state(conn: &Connection, id: i64, state: &str, error: Option<&str>) -> Result<()> {
    conn.execute(
        "UPDATE pending_actions SET state = ?2, last_error = ?3,
                finished_at = CASE WHEN ?2 IN ('done','failed','cancelled') THEN ?4 ELSE finished_at END
         WHERE id = ?1",
        params![id, state, error, now_ms()],
    )?;
    // An upload that was already running when encryption was chosen has just
    // linked the draft to a readable server copy.
    if matches!(state, "done" | "failed") {
        let uploaded: Option<i64> = conn
            .query_row(
                "SELECT message_id FROM pending_actions WHERE id = ?1 AND kind = 'save_draft'",
                params![id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        if let Some(draft_id) = uploaded
            && crate::compose_security::stored(conn, draft_id)?.is_some_and(|s| s.encrypt)
        {
            crate::compose_security::withdraw_server_draft(conn, draft_id)?;
        }
    }
    Ok(())
}

pub fn set_payload(conn: &Connection, id: i64, payload: &serde_json::Value) -> Result<()> {
    conn.execute(
        "UPDATE pending_actions SET payload=?2 WHERE id=?1",
        params![id, serde_json::to_string(payload)?],
    )?;
    Ok(())
}

/// Atomically claim a pending action for execution. Returns false if it was
/// cancelled (or otherwise transitioned) since being read - the executor must
/// skip it in that case.
pub fn try_claim(conn: &Connection, id: i64) -> Result<bool> {
    let n = conn.execute(
        "UPDATE pending_actions SET state = 'inflight' WHERE id = ?1 AND state = 'pending'",
        params![id],
    )?;
    Ok(n > 0)
}

/// Reset actions abandoned mid-flight (the app was killed/crashed while one was
/// executing) back to pending so they get retried. An `inflight` row can only be
/// orphaned at startup because no actor is running yet; left as-is it would be
/// invisible to `due()` and stick forever (e.g. a send stuck on "Sending…").
/// Returns how many were recovered.
pub fn recover_inflight(conn: &Connection) -> Result<usize> {
    let n = conn.execute(
        "UPDATE pending_actions SET state = 'pending', not_before = ?1
         WHERE state = 'inflight'",
        params![now_ms()],
    )?;
    Ok(n)
}

/// Make a still-pending action due immediately ("send now" / skip the undo
/// window). Returns the action's account_id so the caller can nudge that actor,
/// or None if it was already claimed/cancelled/sent.
pub fn expedite(conn: &Connection, id: i64) -> Result<Option<i64>> {
    let n = conn.execute(
        "UPDATE pending_actions SET not_before = ?2 WHERE id = ?1 AND state = 'pending'",
        params![id, now_ms()],
    )?;
    if n == 0 {
        return Ok(None);
    }
    Ok(conn
        .query_row(
            "SELECT account_id FROM pending_actions WHERE id = ?1",
            params![id],
            |r| r.get::<_, i64>(0),
        )
        .optional()?)
}

/// Transition pending -> cancelled; returns false if it was no longer pending.
/// A send held for a later time: the queue action, its draft and the time (ms).
pub fn scheduled_sends(conn: &Connection, after_ms: i64) -> Result<Vec<(i64, i64, i64)>> {
    let mut stmt = conn.prepare(
        "SELECT id, message_id, not_before FROM pending_actions
         WHERE kind = 'send' AND state = 'pending' AND message_id IS NOT NULL
           AND not_before IS NOT NULL AND not_before > ?1
         ORDER BY not_before, id",
    )?;
    let rows = stmt.query_map(params![after_ms], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

pub fn try_cancel(conn: &Connection, id: i64) -> Result<bool> {
    let n = conn.execute(
        "UPDATE pending_actions SET state = 'cancelled', finished_at = ?2
         WHERE id = ?1 AND state = 'pending'",
        params![id, now_ms()],
    )?;
    Ok(n > 0)
}

/// An action that was already carried out and has now been undone is not
/// offered to "undo" again.
pub fn mark_undone(conn: &Connection, id: i64) -> Result<()> {
    conn.execute(
        "UPDATE pending_actions SET state = 'cancelled', finished_at = ?2
         WHERE id = ?1 AND state IN ('done', 'inflight')",
        params![id, now_ms()],
    )?;
    Ok(())
}

pub fn bump_attempt(conn: &Connection, id: i64, retry_at: i64, error: &str) -> Result<()> {
    conn.execute(
        "UPDATE pending_actions SET attempts = attempts + 1, state = 'pending',
                not_before = ?2, last_error = ?3
         WHERE id = ?1",
        params![id, retry_at, error],
    )?;
    Ok(())
}

/// Return an action to the pending queue without consuming its retry budget.
///
/// A connection failure says nothing about whether the action itself is
/// valid. Keeping transport availability separate from delivery attempts lets
/// offline-first actions wait indefinitely for the network to return.
pub fn defer_offline(conn: &Connection, id: i64, retry_at: i64, error: &str) -> Result<()> {
    conn.execute(
        "UPDATE pending_actions SET state = 'pending', not_before = ?2, last_error = ?3
         WHERE id = ?1",
        params![id, retry_at, error],
    )?;
    Ok(())
}

/// Whether an optimistic move is still in flight from this folder. Header sync
/// uses this to avoid re-linking the old server copy to a row already moved
/// locally while the queued IMAP command is waiting to run.
pub fn has_active_move_from(conn: &Connection, message_id: i64, folder_id: i64) -> Result<bool> {
    let mut stmt = conn.prepare(
        "SELECT payload FROM pending_actions
         WHERE message_id = ?1
           AND kind IN ('archive','unarchive','trash','spam','not_spam','move')
           AND state IN ('pending','inflight')",
    )?;
    let payloads = stmt.query_map(params![message_id], |row| row.get::<_, String>(0))?;
    for payload in payloads {
        let payload: serde_json::Value = serde_json::from_str(&payload?)?;
        if payload["srcFolderId"].as_i64() == Some(folder_id) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Most recent undoable action (pending or just done, within the window).
pub fn last_undoable(conn: &Connection, since_ms: i64) -> Result<Option<PendingAction>> {
    let mut stmt = conn.prepare(
        "SELECT id, account_id, kind, message_id, thread_id, payload, state,
                attempts, not_before, created_at
         FROM pending_actions
         WHERE created_at >= ?1 AND state IN ('pending','inflight','done')
           AND kind IN ('archive','trash','spam','mark_read','mark_unread','star','unstar','snooze','send','move','add_label','remove_label')
         ORDER BY created_at DESC LIMIT 1",
    )?;
    Ok(stmt.query_row(params![since_ms], from_row).optional()?)
}

/// Is there any pending action referencing this message (local intent wins over remote flags)?
pub fn has_pending_for_message(conn: &Connection, message_id: i64) -> Result<bool> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pending_actions
         WHERE message_id = ?1 AND state IN ('pending','inflight')",
        params![message_id],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

/// Whether local intent may recreate or submit an Email that disappeared
/// remotely. Ordinary flag/move actions cannot resurrect a destroyed Email and
/// therefore must not keep a stale local row alive.
pub fn has_pending_remote_creation(conn: &Connection, message_id: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(
           SELECT 1 FROM pending_actions
           WHERE message_id=?1 AND state IN ('pending','inflight')
             AND kind IN ('save_draft','send','append_sent')
         )",
        params![message_id],
        |row| row.get(0),
    )?)
}

/// Fields whose optimistic JMAP values must win while the corresponding
/// remote mutation is active. Keeping these guards separate prevents a star
/// action from accidentally suppressing an unrelated remote mailbox move.
pub fn jmap_reconciliation_guards(conn: &Connection, message_id: i64) -> Result<(bool, bool)> {
    Ok(conn.query_row(
        "SELECT
           EXISTS(SELECT 1 FROM pending_actions
                  WHERE message_id=?1 AND state IN ('pending','inflight')
                    AND kind IN ('mark_read','mark_unread','star','unstar','add_label','remove_label')),
           EXISTS(SELECT 1 FROM pending_actions
                  WHERE message_id=?1 AND state IN ('pending','inflight')
                    AND kind IN ('archive','unarchive','trash','spam','not_spam','move'))",
        params![message_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

/// Failed mail changes the user can still act on, for one account or all.
/// Sends stay out (a send that failed or was uncertain must be checked in the
/// Sent folder, never replayed blindly) and so do calendar actions (the
/// calendar task shows its own errors).
const FAILED_CHANGES: &str =
    "state = 'failed' AND kind <> 'send' AND kind NOT LIKE 'cal!_%' ESCAPE '!'
     AND (?1 IS NULL OR account_id = ?1)";

pub fn failed_count(conn: &Connection, account_id: Option<i64>) -> Result<i64> {
    Ok(conn.query_row(
        &format!("SELECT COUNT(*) FROM pending_actions WHERE {FAILED_CHANGES}"),
        params![account_id],
        |row| row.get(0),
    )?)
}

/// The reason the most recent failed change gave (the server's own words, one
/// line, cut to 160 characters), so the failed-changes line can say why.
pub fn failed_reason(conn: &Connection, account_id: Option<i64>) -> Result<Option<String>> {
    let reason: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            &format!(
                "SELECT last_error,
                        (SELECT email FROM accounts WHERE id = pending_actions.account_id)
                 FROM pending_actions
                 WHERE {FAILED_CHANGES} AND last_error IS NOT NULL AND last_error <> ''
                 ORDER BY COALESCE(finished_at, 0) DESC, id DESC LIMIT 1"
            ),
            params![account_id],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))
            },
        )
        .optional()?;
    // The line is shown above every account's list, so it names the account.
    Ok(reason.and_then(|(error, email)| {
        error.map(|text| {
            let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
            let line = match email {
                Some(email) if account_id.is_none() => format!("{email}: {line}"),
                _ => line,
            };
            line.chars().take(160).collect()
        })
    }))
}

/// Queue every failed change again with a fresh retry budget. Returns how many.
pub fn retry_failed(conn: &Connection, account_id: Option<i64>) -> Result<usize> {
    Ok(conn.execute(
        &format!(
            "UPDATE pending_actions SET state = 'pending', attempts = 0, not_before = NULL,
                    last_error = NULL, finished_at = NULL
             WHERE {FAILED_CHANGES}"
        ),
        params![account_id],
    )?)
}

/// Give up on every failed change (kept as `cancelled` until garbage
/// collection). Returns how many.
pub fn discard_failed(conn: &Connection, account_id: Option<i64>) -> Result<usize> {
    // Simple flag and move changes are undone locally first (see
    // `discard_failed_one_reverting`).
    let ids: Vec<i64> = {
        let mut statement = conn.prepare(&format!(
            "SELECT id FROM pending_actions WHERE {FAILED_CHANGES}"
        ))?;
        statement
            .query_map(params![account_id], |row| row.get(0))?
            .collect::<std::result::Result<_, _>>()?
    };
    for id in ids {
        let _ = revert_local_effect(conn, id);
    }
    Ok(conn.execute(
        &format!(
            "UPDATE pending_actions SET state = 'cancelled', finished_at = ?2
             WHERE {FAILED_CHANGES}"
        ),
        params![account_id, now_ms()],
    )?)
}

/// One failed mail change, for the list that lets a person decide each one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedChange {
    pub id: i64,
    /// The action kind (`move`, `archive`, ...), for the host to name.
    pub kind: String,
    /// Subject of the message it was for, when that message is still known.
    pub subject: String,
    /// The server's own words, one line, cut to 160 characters.
    pub reason: String,
}

/// The newest failed changes first, at most `limit`.
pub fn failed_list(
    conn: &Connection,
    account_id: Option<i64>,
    limit: usize,
) -> Result<Vec<FailedChange>> {
    let mut statement = conn.prepare(&format!(
        "SELECT id, kind,
                COALESCE((SELECT m.subject FROM messages m
                           WHERE m.id = pending_actions.message_id),
                         json_extract(payload, '$.subject'), ''),
                COALESCE((SELECT email FROM accounts WHERE id = pending_actions.account_id), '')
                    || ': ' || COALESCE(last_error, '')
         FROM pending_actions
         WHERE {FAILED_CHANGES} ORDER BY COALESCE(finished_at, 0) DESC, id DESC LIMIT ?2"
    ))?;
    let rows = statement.query_map(
        params![account_id, i64::try_from(limit).unwrap_or(i64::MAX)],
        |row| {
            let reason: String = row.get(3)?;
            Ok(FailedChange {
                id: row.get(0)?,
                kind: row.get(1)?,
                subject: row.get(2)?,
                reason: reason
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(160)
                    .collect(),
            })
        },
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Queue one failed change again with a fresh retry budget. False when it is
/// not a failed change any more (already retried, discarded or sent).
pub fn retry_failed_one(conn: &Connection, id: i64) -> Result<bool> {
    Ok(conn.execute(
        &format!(
            "UPDATE pending_actions SET state = 'pending', attempts = 0, not_before = NULL,
                    last_error = NULL, finished_at = NULL
             WHERE id = ?2 AND {FAILED_CHANGES}"
        ),
        params![Option::<i64>::None, id],
    )? > 0)
}

/// Give up on one failed change. False when it is not a failed change.
pub fn discard_failed_one(conn: &Connection, id: i64) -> Result<bool> {
    Ok(discard_failed_one_reverting(conn, id)?.is_some())
}

/// Give up on one failed change and, when it is a simple flag or move, undo
/// what it had already done in the local database so the message shows what the
/// server has. `None` when it is not a failed change, `Some(true)` when the
/// local change was undone, `Some(false)` when it was left (labels, snoozes and
/// other changes, or a message that was changed again since).
pub fn discard_failed_one_reverting(conn: &Connection, id: i64) -> Result<Option<bool>> {
    let failed: bool = conn.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM pending_actions WHERE id = ?2 AND {FAILED_CHANGES})"),
        params![Option::<i64>::None, id],
        |row| row.get(0),
    )?;
    if !failed {
        return Ok(None);
    }
    let reverted = revert_local_effect(conn, id).unwrap_or(false);
    conn.execute(
        "UPDATE pending_actions SET state = 'cancelled', finished_at = ?2 WHERE id = ?1",
        params![id, now_ms()],
    )?;
    Ok(Some(reverted))
}

/// Undo the local effect of a failed flag or move, only while the message still
/// shows the result of that change.
fn revert_local_effect(conn: &Connection, id: i64) -> Result<bool> {
    let row: Option<(String, Option<i64>, Option<i64>, String)> = conn
        .query_row(
            "SELECT kind, message_id, thread_id, payload FROM pending_actions WHERE id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((kind, Some(message_id), thread_id, payload)) = row else {
        return Ok(false);
    };
    let payload: serde_json::Value = serde_json::from_str(&payload).unwrap_or_default();
    let flags: Option<(bool, bool)> = conn
        .query_row(
            "SELECT is_read, is_starred FROM messages WHERE id = ?1",
            params![message_id],
            |row| Ok((row.get::<_, i64>(0)? != 0, row.get::<_, i64>(1)? != 0)),
        )
        .optional()?;
    let Some((is_read, is_starred)) = flags else {
        return Ok(false);
    };
    let reverted = match kind.as_str() {
        "mark_read" if is_read => {
            super::messages::set_read(conn, message_id, false)?;
            true
        }
        "mark_unread" if !is_read => {
            super::messages::set_read(conn, message_id, true)?;
            true
        }
        "star" if is_starred => {
            super::messages::set_starred(conn, message_id, false)?;
            true
        }
        "unstar" if !is_starred => {
            super::messages::set_starred(conn, message_id, true)?;
            true
        }
        "move" | "archive" | "trash" | "spam" | "unarchive" | "not_spam" => {
            let source = payload.get("srcFolderId").and_then(|v| v.as_i64());
            let target = payload.get("targetFolderId").and_then(|v| v.as_i64());
            let uid = payload.get("srcUid").and_then(|v| v.as_i64());
            let here: Option<i64> = conn
                .query_row(
                    "SELECT folder_id FROM messages WHERE id = ?1",
                    params![message_id],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            match (source, target) {
                (Some(source), Some(target)) if here == Some(target) && source != target => {
                    super::messages::set_uid_and_folder(conn, message_id, source, uid)?;
                    // Gmail-style accounts also list a message under each label.
                    let listed: bool = conn.query_row(
                        "SELECT EXISTS(SELECT 1 FROM message_folders WHERE message_id = ?1)",
                        params![message_id],
                        |row| row.get(0),
                    )?;
                    if listed {
                        conn.execute(
                            "DELETE FROM message_folders WHERE message_id = ?1 AND folder_id = ?2",
                            params![message_id, target],
                        )?;
                        conn.execute(
                            "INSERT OR IGNORE INTO message_folders (message_id, folder_id)
                             VALUES (?1, ?2)",
                            params![message_id, source],
                        )?;
                    }
                    true
                }
                _ => false,
            }
        }
        _ => false,
    };
    if reverted && let Some(thread_id) = thread_id {
        super::threads::recompute(conn, thread_id)?;
    }
    Ok(reverted)
}

pub fn gc(conn: &Connection, older_than_ms: i64) -> Result<()> {
    conn.execute(
        "DELETE FROM pending_actions
         WHERE state IN ('done','cancelled') AND finished_at < ?1",
        params![older_than_ms],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::testutil;

    #[test]
    fn scheduled_sends_lists_only_pending_sends_held_for_later() {
        let conn = testutil::conn();
        testutil::seed_account(&conn);
        let payload = serde_json::json!({});
        let draft = |name: &str| testutil::seed_message(&conn, "me@example.org", name, false).1;
        let (d1, d2, d3, d4, d5) = (draft("a"), draft("b"), draft("c"), draft("d"), draft("e"));
        let now = 1_000_000;
        let hour = 3_600_000;
        let later = enqueue(&conn, 1, "send", Some(d1), None, &payload, Some(now + hour)).unwrap();
        let _soon = enqueue(
            &conn,
            1,
            "send",
            Some(d2),
            None,
            &payload,
            Some(now + 10_000),
        )
        .unwrap();
        let _star = enqueue(&conn, 1, "star", Some(d3), None, &payload, Some(now + hour)).unwrap();
        let _now = enqueue(&conn, 1, "send", Some(d4), None, &payload, None).unwrap();
        let cancelled = enqueue(
            &conn,
            1,
            "send",
            Some(d5),
            None,
            &payload,
            Some(now + 2 * hour),
        )
        .unwrap();
        assert!(try_cancel(&conn, cancelled).unwrap());
        // The undo window (a few seconds) is not "scheduled".
        let held = scheduled_sends(&conn, now + 60_000).unwrap();
        assert_eq!(held, vec![(later, d1, now + hour)]);
        assert_eq!(scheduled_sends(&conn, now).unwrap().len(), 2);
    }

    #[test]
    fn a_claimed_send_is_taken_once_and_comes_back_only_after_a_restart() {
        let conn = testutil::conn();
        testutil::seed_account(&conn);
        let draft = testutil::seed_message(&conn, "me@example.org", "a", false).1;
        let send = enqueue(
            &conn,
            1,
            "send",
            Some(draft),
            None,
            &serde_json::json!({}),
            None,
        )
        .unwrap();

        // Two workers racing for the same send: only one gets it.
        assert!(try_claim(&conn, send).unwrap());
        assert!(!try_claim(&conn, send).unwrap());
        // While it is in flight it is neither due nor cancellable.
        assert!(!try_cancel(&conn, send).unwrap());
        assert!(
            due(&conn, 1, now_ms() + 1_000, 10)
                .unwrap()
                .iter()
                .all(|a| a.id != send)
        );

        // A crash leaves it in flight; the next start makes it retryable once.
        assert_eq!(recover_inflight(&conn).unwrap(), 1);
        assert_eq!(recover_inflight(&conn).unwrap(), 0);
        assert!(try_claim(&conn, send).unwrap());

        // A finished send is never recovered or claimed again.
        set_state(&conn, send, "done", None).unwrap();
        assert_eq!(recover_inflight(&conn).unwrap(), 0);
        assert!(!try_claim(&conn, send).unwrap());
    }

    #[test]
    fn due_is_stable_and_has_due_ignores_future_and_calendar_actions() {
        let conn = testutil::conn();
        testutil::seed_account(&conn);

        let later = enqueue(&conn, 1, "star", None, None, &serde_json::json!({}), None).unwrap();
        let first = enqueue(
            &conn,
            1,
            "archive",
            None,
            None,
            &serde_json::json!({}),
            None,
        )
        .unwrap();
        let future = enqueue(
            &conn,
            1,
            "trash",
            None,
            None,
            &serde_json::json!({}),
            Some(20_000),
        )
        .unwrap();
        let calendar = enqueue(
            &conn,
            1,
            "cal_create",
            None,
            None,
            &serde_json::json!({}),
            None,
        )
        .unwrap();

        // Force the same timestamp to exercise the id tie-breaker.
        conn.execute(
            "UPDATE pending_actions SET created_at = 1 WHERE id IN (?1, ?2)",
            params![later, first],
        )
        .unwrap();

        let ids: Vec<i64> = due(&conn, 1, 10_000, 20)
            .unwrap()
            .into_iter()
            .map(|action| action.id)
            .collect();
        assert_eq!(ids, vec![later, first]);
        assert!(has_due(&conn, 1, 10_000).unwrap());

        set_state(&conn, later, "done", None).unwrap();
        set_state(&conn, first, "done", None).unwrap();
        assert!(!has_due(&conn, 1, 10_000).unwrap());
        assert!(has_due(&conn, 1, 20_000).unwrap());

        let calendar_due = due_calendar(&conn, 1, 10_000, 20).unwrap();
        assert_eq!(calendar_due.len(), 1);
        assert_eq!(calendar_due[0].id, calendar);
        assert_eq!(future, due(&conn, 1, 20_000, 20).unwrap()[0].id);
    }

    #[test]
    fn malformed_payload_is_reported_instead_of_becoming_a_null_action() {
        let conn = testutil::conn();
        testutil::seed_account(&conn);
        conn.execute(
            "INSERT INTO pending_actions
             (account_id,kind,payload,state,attempts,created_at)
             VALUES (1,'send','{','pending',0,1)",
            [],
        )
        .unwrap();

        assert!(due(&conn, 1, 1, 20).is_err());
    }

    #[test]
    fn smtp_submissions_are_owned_only_by_the_send_queue() {
        let conn = testutil::conn();
        testutil::seed_account(&conn);
        let send = enqueue(
            &conn,
            1,
            "send",
            None,
            None,
            &serde_json::json!({ "draftId": 7 }),
            Some(1_000),
        )
        .unwrap();
        let append = enqueue(
            &conn,
            1,
            "append_sent",
            None,
            None,
            &serde_json::json!({}),
            Some(1_000),
        )
        .unwrap();

        assert_eq!(
            due_sends(&conn, 1, 1_000, 20)
                .unwrap()
                .into_iter()
                .map(|action| action.id)
                .collect::<Vec<_>>(),
            vec![send]
        );
        assert_eq!(
            due_except_send(&conn, 1, 1_000, 20)
                .unwrap()
                .into_iter()
                .map(|action| action.id)
                .collect::<Vec<_>>(),
            vec![append]
        );
        assert!(has_due_sends(&conn, 1, 1_000).unwrap());
        assert!(has_due_except_send(&conn, 1, 1_000).unwrap());
        assert_eq!(next_send_due_at(&conn, 1).unwrap(), Some(1_000));
    }

    #[test]
    fn jmap_reconciliation_guards_only_the_fields_owned_by_local_intent() {
        let conn = testutil::conn();
        testutil::seed_account(&conn);
        let (_, message_id) = testutil::seed_message(&conn, "sender@test.dev", "Subject", false);

        enqueue(
            &conn,
            1,
            "star",
            Some(message_id),
            None,
            &serde_json::json!({}),
            None,
        )
        .unwrap();
        assert_eq!(
            jmap_reconciliation_guards(&conn, message_id).unwrap(),
            (true, false)
        );
        assert!(!has_pending_remote_creation(&conn, message_id).unwrap());

        enqueue(
            &conn,
            1,
            "move",
            Some(message_id),
            None,
            &serde_json::json!({}),
            None,
        )
        .unwrap();
        assert_eq!(
            jmap_reconciliation_guards(&conn, message_id).unwrap(),
            (true, true)
        );

        enqueue(
            &conn,
            1,
            "send",
            Some(message_id),
            None,
            &serde_json::json!({ "draftId": message_id }),
            None,
        )
        .unwrap();
        assert!(has_pending_remote_creation(&conn, message_id).unwrap());
    }
    #[test]
    fn failed_changes_can_be_counted_retried_and_discarded_but_sends_and_calendar_stay() {
        let conn = testutil::conn();
        testutil::seed_account(&conn);
        let payload = serde_json::json!({});
        let make = |kind: &str, state: &str| {
            let id = enqueue(&conn, 1, kind, None, None, &payload, Some(5)).unwrap();
            conn.execute(
                "UPDATE pending_actions SET state=?2, attempts=7, last_error='boom' WHERE id=?1",
                params![id, state],
            )
            .unwrap();
            id
        };
        let trash = make("trash", "failed");
        let read = make("mark_read", "failed");
        let send = make("send", "failed");
        let calendar = make("cal_create", "failed");
        let pending = make("trash", "pending");
        assert_eq!(failed_count(&conn, None).unwrap(), 2);
        assert_eq!(failed_count(&conn, Some(1)).unwrap(), 2);
        assert_eq!(failed_count(&conn, Some(2)).unwrap(), 0);

        assert_eq!(retry_failed(&conn, Some(2)).unwrap(), 0);
        assert_eq!(retry_failed(&conn, None).unwrap(), 2);
        for id in [trash, read] {
            let action = get(&conn, id).unwrap().unwrap();
            assert_eq!((action.state.as_str(), action.attempts), ("pending", 0));
            assert_eq!(action.not_before, None);
        }
        for id in [send, calendar] {
            assert_eq!(get(&conn, id).unwrap().unwrap().state, "failed");
        }
        assert_eq!(get(&conn, pending).unwrap().unwrap().state, "pending");

        conn.execute(
            "UPDATE pending_actions SET state='failed' WHERE id=?1",
            [read],
        )
        .unwrap();
        assert_eq!(discard_failed(&conn, None).unwrap(), 1);
        assert_eq!(get(&conn, read).unwrap().unwrap().state, "cancelled");
        assert_eq!(failed_count(&conn, None).unwrap(), 0);
    }

    #[test]
    fn failed_changes_are_listed_and_decided_one_by_one() {
        let conn = testutil::conn();
        testutil::seed_account(&conn);
        let payload = serde_json::json!({});
        let (_, message) =
            testutil::seed_message(&conn, "me@example.org", "Quarterly report", false);
        let make = |kind: &str, state: &str, message: Option<i64>, error: &str| {
            let id = enqueue(&conn, 1, kind, message, None, &payload, Some(5)).unwrap();
            conn.execute(
                "UPDATE pending_actions SET state=?2, attempts=7, last_error=?3,
                        finished_at=?1 WHERE id=?1",
                params![id, state, error],
            )
            .unwrap();
            id
        };
        let move_id = make("move", "failed", Some(message), "folder\n  not found");
        let star = make("star", "failed", None, "");
        let send = make("send", "failed", Some(message), "never listed");
        let listed = failed_list(&conn, None, 10).unwrap();
        assert_eq!(
            listed,
            vec![
                FailedChange {
                    id: star,
                    kind: "star".into(),
                    subject: String::new(),
                    reason: "me@test.dev:".into(),
                },
                FailedChange {
                    id: move_id,
                    kind: "move".into(),
                    subject: "Quarterly report".into(),
                    reason: "me@test.dev: folder not found".into(),
                },
            ],
            "newest first, sends left out, the reason on one line"
        );
        assert_eq!(failed_list(&conn, None, 1).unwrap().len(), 1);
        assert!(failed_list(&conn, Some(2), 10).unwrap().is_empty());

        assert!(retry_failed_one(&conn, move_id).unwrap());
        let retried = get(&conn, move_id).unwrap().unwrap();
        assert_eq!((retried.state.as_str(), retried.attempts), ("pending", 0));
        assert!(
            !retry_failed_one(&conn, move_id).unwrap(),
            "no longer failed"
        );
        assert!(discard_failed_one(&conn, star).unwrap());
        assert_eq!(get(&conn, star).unwrap().unwrap().state, "cancelled");
        assert!(!discard_failed_one(&conn, star).unwrap());
        // A failed send is never replayed or dropped from here.
        assert!(!retry_failed_one(&conn, send).unwrap());
        assert!(!discard_failed_one(&conn, send).unwrap());
        assert_eq!(get(&conn, send).unwrap().unwrap().state, "failed");
    }

    #[test]
    fn the_reason_of_the_latest_failed_change_is_kept_on_one_line() {
        let conn = testutil::conn();
        testutil::seed_account(&conn);
        assert_eq!(failed_reason(&conn, None).unwrap(), None);
        let payload = serde_json::json!({});
        let make = |kind: &str, state: &str, error: &str, finished: i64| {
            let id = enqueue(&conn, 1, kind, None, None, &payload, Some(5)).unwrap();
            conn.execute(
                "UPDATE pending_actions SET state=?2, last_error=?3, finished_at=?4 WHERE id=?1",
                params![id, state, error, finished],
            )
            .unwrap();
        };
        make("trash", "failed", "old refusal", 10);
        make("mark_read", "failed", "folder is\n  read only  ", 20);
        make("send", "failed", "a send is not listed", 30);
        make("trash", "pending", "waiting", 40);
        assert_eq!(
            failed_reason(&conn, None).unwrap().as_deref(),
            Some("me@test.dev: folder is read only")
        );
        assert_eq!(failed_reason(&conn, Some(2)).unwrap(), None);
        make("trash", "failed", &"x".repeat(500), 50);
        assert_eq!(
            failed_reason(&conn, None).unwrap().unwrap().chars().count(),
            160
        );
    }
}
