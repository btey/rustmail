use crate::error::{CoreError, Result};
use crate::mime::{MimePlan, PlannedAttachment};
use crate::models::*;
use rusqlite::{Connection, OptionalExtension, Row, params};

use super::parse_addrs;

/// Parsed header data ready for insertion (produced by the sync engine).
#[derive(Debug, Clone)]
pub struct NewMessage {
    pub account_id: i64,
    pub folder_id: i64,
    pub uid: Option<i64>,
    pub message_id: Option<String>,
    pub gm_msgid: Option<String>,
    pub gm_thrid: Option<String>,
    pub subject: String,
    pub from: Option<Address>,
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    pub bcc: Vec<Address>,
    pub date: i64,
    pub internal_date: Option<i64>,
    pub is_read: bool,
    pub is_starred: bool,
    pub is_draft: bool,
    pub is_outgoing: bool,
    pub is_automated: bool,
    /// 0 normal, 1 high, 2 low.
    pub importance: i64,
    pub has_attachments: bool,
    pub size: Option<i64>,
    pub snippet: String,
    pub references: Vec<String>,
    pub list_unsubscribe: Option<String>,
    pub list_unsubscribe_post: Option<String>,
    /// Transmitting party misaligned with From: (see mime::resolve_via):
    /// email or bare DKIM domain, shown as "via" in the UI. None when the
    /// transmitting domain aligns with From:.
    pub sender_addr: Option<String>,
    pub sender_verification: SenderVerification,
}

#[derive(Debug, Clone)]
pub struct MessageRow {
    pub id: i64,
    pub account_id: i64,
    pub thread_id: Option<i64>,
    pub folder_id: Option<i64>,
    pub uid: Option<i64>,
    pub message_id: Option<String>,
    pub subject: String,
    pub size: Option<i64>,
    pub is_read: bool,
    pub is_starred: bool,
    pub body_state: String,
    pub raw_path: Option<String>,
    pub jmap_id: Option<String>,
    pub jmap_blob_id: Option<String>,
}

fn row_basic(row: &Row) -> rusqlite::Result<MessageRow> {
    Ok(MessageRow {
        id: row.get("id")?,
        account_id: row.get("account_id")?,
        thread_id: row.get("thread_id")?,
        folder_id: row.get("folder_id")?,
        uid: row.get("uid")?,
        message_id: row.get("message_id")?,
        subject: row.get("subject")?,
        size: row.get("size")?,
        is_read: row.get::<_, i64>("is_read")? != 0,
        is_starred: row.get::<_, i64>("is_starred")? != 0,
        body_state: row.get("body_state")?,
        raw_path: row.get("raw_path")?,
        jmap_id: row.get("jmap_id")?,
        jmap_blob_id: row.get("jmap_blob_id")?,
    })
}

// These identity lookups sit on sync and body-fetch hot paths. Selecting the
// full messages row also decoded address JSON, snippets, MIME plans, and other
// potentially large text columns that `MessageRow` never reads.
macro_rules! basic_message_select {
    ($tail:literal) => {
        concat!(
            "SELECT id, account_id, thread_id, folder_id, uid, message_id, ",
            "subject, size, is_read, is_starred, body_state, raw_path, ",
            "jmap_id, jmap_blob_id FROM messages ",
            $tail
        )
    };
}

pub fn get_row(conn: &Connection, id: i64) -> Result<Option<MessageRow>> {
    let mut stmt = conn.prepare_cached(basic_message_select!("WHERE id = ?1"))?;
    Ok(stmt.query_row(params![id], row_basic).optional()?)
}

pub fn by_folder_uid(conn: &Connection, folder_id: i64, uid: i64) -> Result<Option<MessageRow>> {
    let mut stmt =
        conn.prepare_cached(basic_message_select!("WHERE folder_id = ?1 AND uid = ?2"))?;
    Ok(stmt
        .query_row(params![folder_id, uid], row_basic)
        .optional()?)
}

/// Find an existing message row for this account by RFC Message-ID (used to
/// re-link after UIDVALIDITY resets and to dedupe Gmail label-folders).
pub fn by_message_id(
    conn: &Connection,
    account_id: i64,
    message_id: &str,
) -> Result<Option<MessageRow>> {
    let mut stmt = conn.prepare_cached(basic_message_select!(
        "WHERE account_id = ?1 AND message_id = ?2 LIMIT 1"
    ))?;
    Ok(stmt
        .query_row(params![account_id, message_id], row_basic)
        .optional()?)
}

/// Conservatively adopt a row created by another transport. RFC 8621 allows
/// multiple Emails with the same Message-ID, so Message-ID by itself is not a
/// safe remote identity.
pub fn jmap_adoption_candidate(
    conn: &Connection,
    account_id: i64,
    message_id: &str,
    subject: &str,
    received_at_ms: i64,
    size: i64,
) -> Result<Option<MessageRow>> {
    let mut stmt = conn.prepare_cached(basic_message_select!(
        "WHERE account_id=?1 AND message_id=?2 AND jmap_id IS NULL
           AND subject=?3 AND size=?4
           AND ABS(COALESCE(internal_date,date)-?5) <= 300000
         ORDER BY id LIMIT 2"
    ))?;
    let mut rows = stmt.query_map(
        params![account_id, message_id, subject, size, received_at_ms],
        row_basic,
    )?;
    let candidate = rows.next().transpose()?;
    // Decode the second row too, preserving errors and rejecting ambiguity.
    let ambiguous = rows.next().transpose()?.is_some();
    Ok(if ambiguous { None } else { candidate })
}

/// Adopt only an exact submission identifier generated by this client.
/// Subject/time similarities are not identity: another client can send a
/// different email with the same headers. Legacy copies without the marker
/// remain separate when their Message-ID was rewritten.
pub fn outgoing_sent_adoption_candidate(
    conn: &Connection,
    account_id: i64,
    folder_id: i64,
    submission_id: &str,
) -> Result<Option<MessageRow>> {
    if submission_id.is_empty() {
        return Ok(None);
    }
    let mut stmt = conn.prepare_cached(basic_message_select!(
        "WHERE account_id=?1 AND message_id=?3 AND raw_path IS NOT NULL
           AND ((folder_id=?2 AND is_outgoing=1 AND uid IS NULL)
                OR (is_draft=1 AND EXISTS (SELECT 1 FROM pending_actions
                    WHERE message_id=messages.id AND kind='send' AND state='inflight')))
         ORDER BY id LIMIT 2"
    ))?;
    let mut rows = stmt.query_map(params![account_id, folder_id, submission_id], row_basic)?;
    let candidate = rows.next().transpose()?;
    let ambiguous = rows.next().transpose()?.is_some();
    Ok(if ambiguous { None } else { candidate })
}

/// Stable Gmail API resource lookup. Unlike an RFC Message-ID this is always
/// present, unique within the account and unchanged by labels/moves.
pub fn by_gm_msgid(
    conn: &Connection,
    account_id: i64,
    gm_msgid: &str,
) -> Result<Option<MessageRow>> {
    let mut stmt = conn.prepare_cached(basic_message_select!(
        "WHERE account_id = ?1 AND gm_msgid = ?2 LIMIT 1"
    ))?;
    Ok(stmt
        .query_row(params![account_id, gm_msgid], row_basic)
        .optional()?)
}

pub fn by_jmap_id(conn: &Connection, account_id: i64, jmap_id: &str) -> Result<Option<MessageRow>> {
    let mut stmt = conn.prepare_cached(basic_message_select!(
        "WHERE account_id = ?1 AND jmap_id = ?2 LIMIT 1"
    ))?;
    Ok(stmt
        .query_row(params![account_id, jmap_id], row_basic)
        .optional()?)
}

pub fn set_jmap_remote(
    conn: &Connection,
    id: i64,
    jmap_id: &str,
    blob_id: Option<&str>,
) -> Result<()> {
    conn.execute(
        "UPDATE messages SET jmap_id = ?2, jmap_blob_id = ?3 WHERE id = ?1",
        params![id, jmap_id, blob_id],
    )?;
    Ok(())
}

pub fn insert(conn: &Connection, m: &NewMessage, thread_id: i64) -> Result<i64> {
    conn.execute(
        "INSERT INTO messages (account_id, thread_id, folder_id, uid, message_id, gm_msgid, gm_thrid,
            subject, from_name, from_addr, to_json, cc_json, bcc_json, date, internal_date,
            is_read, is_starred, is_draft, is_outgoing, is_automated, has_attachments, size, snippet,
            list_unsubscribe, list_unsubscribe_post, sender_addr, sender_verification, importance)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28)",
        params![
            m.account_id,
            thread_id,
            m.folder_id,
            m.uid,
            m.message_id,
            m.gm_msgid,
            m.gm_thrid,
            m.subject,
            m.from.as_ref().and_then(|a| a.name.as_deref()),
            m.from.as_ref().map(|a| a.email.as_str()),
            serde_json::to_string(&m.to)?,
            serde_json::to_string(&m.cc)?,
            serde_json::to_string(&m.bcc)?,
            m.date,
            m.internal_date,
            m.is_read as i64,
            m.is_starred as i64,
            m.is_draft as i64,
            m.is_outgoing as i64,
            m.is_automated as i64,
            m.has_attachments as i64,
            m.size,
            m.snippet,
            m.list_unsubscribe,
            m.list_unsubscribe_post,
            m.sender_addr,
            m.sender_verification.as_str(),
            m.importance,
        ],
    )?;
    let id = conn.last_insert_rowid();
    crate::compose_cache::carry_back(
        conn,
        id,
        m.account_id,
        m.message_id.as_deref().unwrap_or_default(),
    )?;
    for r in &m.references {
        conn.execute(
            "INSERT OR IGNORE INTO message_refs (message_id, ref_message_id) VALUES (?1, ?2)",
            params![id, r],
        )?;
    }
    Ok(id)
}

pub fn set_uid_and_folder(
    conn: &Connection,
    id: i64,
    folder_id: i64,
    uid: Option<i64>,
) -> Result<()> {
    conn.execute(
        "UPDATE messages SET folder_id = ?2, uid = ?3 WHERE id = ?1",
        params![id, folder_id, uid],
    )?;
    Ok(())
}

pub fn set_flags(conn: &Connection, id: i64, is_read: bool, is_starred: bool) -> Result<()> {
    conn.execute(
        "UPDATE messages SET is_read = ?2, is_starred = ?3 WHERE id = ?1",
        params![id, is_read as i64, is_starred as i64],
    )?;
    Ok(())
}

pub fn set_read(conn: &Connection, id: i64, is_read: bool) -> Result<()> {
    conn.execute(
        "UPDATE messages SET is_read = ?2 WHERE id = ?1",
        params![id, is_read as i64],
    )?;
    Ok(())
}

pub fn set_starred(conn: &Connection, id: i64, is_starred: bool) -> Result<()> {
    conn.execute(
        "UPDATE messages SET is_starred = ?2 WHERE id = ?1",
        params![id, is_starred as i64],
    )?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentProgress {
    pub done: u64,
    pub total: u64,
    pub failed: u64,
}

/// Text-content cache progress. Local-only/orphaned rows cannot be fetched from
/// IMAP and therefore must not hold completion open forever.
pub fn content_progress(conn: &Connection, account_id: i64) -> Result<ContentProgress> {
    content_progress_since(conn, account_id, None)
}

pub fn content_progress_since(
    conn: &Connection,
    account_id: i64,
    cutoff_ms: Option<i64>,
) -> Result<ContentProgress> {
    conn.query_row(
        "SELECT
           COALESCE(SUM(a.provider = 'gmail' OR m.body_state = 'cached'), 0),
           COUNT(*),
           COALESCE(SUM(a.provider <> 'gmail' AND m.body_state != 'cached' AND sf.id IS NOT NULL), 0)
         FROM messages m
         JOIN folders f ON f.id = m.folder_id
         JOIN accounts a ON a.id = m.account_id
         LEFT JOIN sync_failures sf
           ON sf.stage = 'content' AND sf.message_id = m.id
         WHERE m.account_id = ?1 AND (
           (a.provider = 'gmail' AND m.gm_msgid IS NOT NULL)
           OR
           (a.provider <> 'gmail' AND m.uid IS NOT NULL AND COALESCE(f.role, '') <> 'all')
         )
           AND (?2 IS NULL OR COALESCE(m.internal_date, m.date) >= ?2)",
        params![account_id, cutoff_ms],
        |r| {
            Ok(ContentProgress {
                done: r.get::<_, i64>(0)? as u64,
                total: r.get::<_, i64>(1)? as u64,
                failed: r.get::<_, i64>(2)? as u64,
            })
        },
    )
    .map_err(Into::into)
}

/// Compatibility tuple used by the existing body worker.
pub fn body_progress(conn: &Connection, account_id: i64) -> Result<(u64, u64)> {
    let progress = content_progress(conn, account_id)?;
    Ok((progress.done, progress.total))
}

pub fn body_progress_since(
    conn: &Connection,
    account_id: i64,
    cutoff_ms: Option<i64>,
) -> Result<(u64, u64)> {
    let progress = content_progress_since(conn, account_id, cutoff_ms)?;
    Ok((progress.done, progress.total))
}

pub fn set_body_state(conn: &Connection, id: i64, state: &str) -> Result<()> {
    conn.execute(
        "UPDATE messages SET body_state = ?2 WHERE id = ?1",
        params![id, state],
    )?;
    Ok(())
}

/// Claim a body fetch exactly once. Repeated opens while a request is already
/// queued must not enqueue duplicate network work.
pub fn begin_body_fetch(conn: &Connection, id: i64) -> Result<bool> {
    Ok(conn.execute(
        "UPDATE messages SET body_state = 'fetching'
         WHERE id = ?1 AND body_state = 'none'",
        [id],
    )? != 0)
}

/// Release a body-fetch claim only if it has not completed in the meantime.
pub fn cancel_body_fetch(conn: &Connection, id: i64) -> Result<()> {
    conn.execute(
        "UPDATE messages SET body_state = 'none'
         WHERE id = ?1 AND body_state = 'fetching'",
        [id],
    )?;
    Ok(())
}

pub fn set_mime_plan(conn: &Connection, id: i64, plan: Option<&MimePlan>) -> Result<()> {
    let json = plan.map(serde_json::to_string).transpose()?;
    let changed = conn.execute(
        "UPDATE messages SET mime_plan_json = ?2 WHERE id = ?1",
        params![id, json],
    )?;
    if changed == 0 {
        return Err(CoreError::NotFound(format!("message {id}")));
    }
    Ok(())
}

pub fn mime_plan(conn: &Connection, id: i64) -> Result<Option<MimePlan>> {
    let json: Option<String> = conn
        .query_row(
            "SELECT mime_plan_json FROM messages WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    json.map(|value| serde_json::from_str(&value))
        .transpose()
        .map_err(Into::into)
}

pub fn store_body(
    conn: &Connection,
    id: i64,
    text_body: Option<&str>,
    html_body: Option<&str>,
    raw_path: Option<&str>,
    has_attachments: bool,
    snippet: Option<&str>,
) -> Result<()> {
    conn.execute(
        "INSERT INTO message_bodies (message_id, text_body, html_body) VALUES (?1,?2,?3)
         ON CONFLICT(message_id) DO UPDATE SET text_body = excluded.text_body, html_body = excluded.html_body",
        params![id, text_body, html_body],
    )?;
    // Full text is now available: queue the message for semantic embedding.
    // Inference happens off the writer thread (see the embed worker), so this
    // only flips a cheap flag.
    conn.execute(
        "UPDATE messages SET body_state = 'cached', raw_path = COALESCE(?2, raw_path),
                has_attachments = ?3, snippet = COALESCE(?4, snippet),
                embedding_state = 'pending'
         WHERE id = ?1",
        params![id, raw_path, has_attachments as i64, snippet],
    )?;
    Ok(())
}

/// Newest non-draft message of a thread that carries a List-Unsubscribe
/// header, if any.
pub fn thread_unsubscribe_message(conn: &Connection, thread_id: i64) -> Result<Option<i64>> {
    let mut stmt = conn.prepare(
        "SELECT id FROM messages
         WHERE thread_id = ?1 AND is_draft = 0 AND list_unsubscribe IS NOT NULL
         ORDER BY date DESC LIMIT 1",
    )?;
    Ok(stmt
        .query_row(params![thread_id], |r| r.get(0))
        .optional()?)
}

/// Thread messages with no stored List-Unsubscribe but a raw MIME file on
/// disk, newest first. Mail synced before the header was part of the IMAP
/// header fetch has a NULL column even when the raw carries the header, so
/// these rows are worth re-reading once before reporting "no unsubscribe link".
pub fn thread_unsubscribe_candidates(
    conn: &Connection,
    thread_id: i64,
) -> Result<Vec<(i64, String)>> {
    let mut stmt = conn.prepare(
        "SELECT id, raw_path FROM messages
         WHERE thread_id = ?1 AND is_draft = 0
           AND list_unsubscribe IS NULL AND raw_path IS NOT NULL
         ORDER BY date DESC",
    )?;
    let rows = stmt.query_map(params![thread_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// Persist a List-Unsubscribe pair recovered from a cached raw message.
pub fn set_list_unsubscribe(
    conn: &Connection,
    id: i64,
    list_unsubscribe: &str,
    list_unsubscribe_post: Option<&str>,
) -> Result<()> {
    conn.execute(
        "UPDATE messages SET list_unsubscribe = ?2, list_unsubscribe_post = ?3 WHERE id = ?1",
        params![id, list_unsubscribe, list_unsubscribe_post],
    )?;
    Ok(())
}

/// What the sender marked (0 normal, 1 high, 2 low), read from a message
/// whose headers were not part of the first sync. The thread's flag follows
/// on the next `threads::recompute`.
pub fn set_importance(conn: &Connection, id: i64, importance: i64) -> Result<()> {
    conn.execute(
        "UPDATE messages SET importance = ?2 WHERE id = ?1 AND importance IS NOT ?2",
        params![id, importance],
    )?;
    Ok(())
}

/// Message ids grouped by their conversation, in the order the conversations
/// first appear. Ids that are gone, or have no conversation yet, are left out.
pub fn ids_by_thread(conn: &Connection, message_ids: &[i64]) -> Result<Vec<(i64, Vec<i64>)>> {
    let mut groups: Vec<(i64, Vec<i64>)> = Vec::new();
    for id in message_ids {
        let thread: Option<i64> = conn
            .query_row(
                "SELECT thread_id FROM messages WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        let Some(thread) = thread else { continue };
        match groups.iter_mut().find(|(t, _)| *t == thread) {
            Some((_, ids)) => {
                if !ids.contains(id) {
                    ids.push(*id);
                }
            }
            None => groups.push((thread, vec![*id])),
        }
    }
    Ok(groups)
}

/// The importance a draft was saved with (normal when it has none), for the
/// backends that keep a server copy of the draft.
pub fn draft_importance(conn: &Connection, id: i64) -> Result<crate::mime::MailImportance> {
    let code: Option<i64> = conn
        .query_row(
            "SELECT importance FROM messages WHERE id = ?1 AND is_draft = 1",
            params![id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(crate::mime::MailImportance::from_code(code.unwrap_or(0)))
}

pub fn set_sender_verification(
    conn: &Connection,
    id: i64,
    verification: SenderVerification,
) -> Result<()> {
    conn.execute(
        "UPDATE messages SET sender_verification = ?2 WHERE id = ?1",
        params![id, verification.as_str()],
    )?;
    Ok(())
}

pub struct NewAttachment<'a> {
    pub message_id: i64,
    pub part_id: Option<&'a str>,
    pub filename: Option<&'a str>,
    pub mime_type: Option<&'a str>,
    pub size: Option<i64>,
    pub content_id: Option<&'a str>,
    pub is_inline: bool,
}

pub fn replace_attachments(
    conn: &Connection,
    message_id: i64,
    atts: &[NewAttachment],
) -> Result<()> {
    #[derive(Debug)]
    struct Existing {
        id: i64,
        part_id: Option<String>,
        filename: Option<String>,
        mime_type: Option<String>,
        size: Option<i64>,
        content_id: Option<String>,
        has_file: bool,
        has_imap_section: bool,
    }

    let existing = {
        let mut stmt = conn.prepare(
            "SELECT id, part_id, filename, mime_type, size, content_id,
                    file_path IS NOT NULL, imap_section IS NOT NULL
             FROM attachments WHERE message_id = ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map(params![message_id], |row| {
            Ok(Existing {
                id: row.get(0)?,
                part_id: row.get(1)?,
                filename: row.get(2)?,
                mime_type: row.get(3)?,
                size: row.get(4)?,
                content_id: row.get(5)?,
                has_file: row.get::<_, i64>(6)? != 0,
                has_imap_section: row.get::<_, i64>(7)? != 0,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut used = std::collections::HashSet::new();

    for a in atts {
        // Full-message parsing uses attachment indexes while BODYSTRUCTURE
        // uses IMAP section ids. Match by the strongest immutable metadata so
        // an explicit-open fallback does not destroy planned row IDs or an
        // attachment file already cached on disk.
        let matched = existing
            .iter()
            .filter(|item| !used.contains(&item.id))
            .filter_map(|item| {
                let score = if a.part_id.is_some() && item.part_id.as_deref() == a.part_id {
                    Some(0)
                } else if a.content_id.is_some() && item.content_id.as_deref() == a.content_id {
                    Some(1)
                } else if a.filename.is_some()
                    && item.filename.as_deref() == a.filename
                    && (a.mime_type.is_none() || item.mime_type.as_deref() == a.mime_type)
                {
                    Some(2)
                } else if a.filename.is_none()
                    && a.content_id.is_none()
                    && item.filename.is_none()
                    && item.content_id.is_none()
                    && item.mime_type.as_deref() == a.mime_type
                    && item.size == a.size
                {
                    Some(3)
                } else {
                    None
                };
                score.map(|score| (score, item.id))
            })
            .min()
            .map(|(_, id)| id);

        if let Some(id) = matched {
            used.insert(id);
            conn.execute(
                "UPDATE attachments
                 SET part_id = ?2, filename = ?3, mime_type = ?4, size = ?5,
                     content_id = ?6, is_inline = ?7
                 WHERE id = ?1",
                params![
                    id,
                    a.part_id,
                    a.filename,
                    a.mime_type,
                    a.size,
                    a.content_id,
                    a.is_inline as i64,
                ],
            )?;
        } else {
            conn.execute(
                "INSERT INTO attachments (
                   message_id, part_id, filename, mime_type, size, content_id, is_inline
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7)",
                params![
                    message_id,
                    a.part_id,
                    a.filename,
                    a.mime_type,
                    a.size,
                    a.content_id,
                    a.is_inline as i64,
                ],
            )?;
            used.insert(conn.last_insert_rowid());
        }
    }

    // Remove stale, uncached legacy-only descriptors. Planned IMAP rows and
    // downloaded files are intentionally retained if a quirky full parser
    // cannot match them; losing either would break stable UI IDs/offline use.
    for item in existing {
        if !used.contains(&item.id) && !item.has_file && !item.has_imap_section {
            conn.execute("DELETE FROM attachments WHERE id = ?1", params![item.id])?;
        }
    }
    Ok(())
}

pub fn set_attachment_imap_section(
    conn: &Connection,
    attachment_id: i64,
    imap_section: Option<&str>,
) -> Result<()> {
    let changed = conn.execute(
        "UPDATE attachments SET imap_section = ?2 WHERE id = ?1",
        params![attachment_id, imap_section],
    )?;
    if changed == 0 {
        return Err(CoreError::NotFound(format!("attachment {attachment_id}")));
    }
    Ok(())
}

pub fn attachment_by_imap_section(
    conn: &Connection,
    message_id: i64,
    imap_section: &str,
) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT id FROM attachments WHERE message_id = ?1 AND imap_section = ?2",
            params![message_id, imap_section],
            |row| row.get(0),
        )
        .optional()?)
}

/// Insert or refresh BODYSTRUCTURE attachment descriptors without replacing
/// rows. Stable IDs and already-downloaded `file_path` values are therefore
/// preserved across header re-syncs and plan upgrades.
///
/// Legacy rows have no `imap_section`; where possible they are adopted by
/// Content-ID, then by filename + MIME type, before a new row is inserted.
pub fn upsert_planned_attachments(
    conn: &Connection,
    message_id: i64,
    attachments: &[PlannedAttachment],
) -> Result<Vec<i64>> {
    let mut ids = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        let existing = conn
            .query_row(
                "SELECT id FROM attachments
                 WHERE message_id = ?1 AND imap_section = ?2",
                params![message_id, attachment.section],
                |row| row.get::<_, i64>(0),
            )
            .optional()?;

        let legacy = match existing {
            Some(id) => Some(id),
            None if attachment.content_id.is_some() => conn
                .query_row(
                    "SELECT id FROM attachments
                     WHERE message_id = ?1 AND imap_section IS NULL
                       AND content_id = ?2
                     ORDER BY (file_path IS NOT NULL) DESC, id
                     LIMIT 1",
                    params![message_id, attachment.content_id],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?,
            None => None,
        };
        let legacy = match legacy {
            Some(id) => Some(id),
            None if attachment.filename.is_some() => conn
                .query_row(
                    "SELECT id FROM attachments
                     WHERE message_id = ?1 AND imap_section IS NULL
                       AND filename = ?2
                       AND (mime_type = ?3 OR mime_type IS NULL)
                     ORDER BY (file_path IS NOT NULL) DESC, id
                     LIMIT 1",
                    params![message_id, attachment.filename, attachment.mime_type],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?,
            None => None,
        };

        let id = if let Some(id) = legacy {
            conn.execute(
                "UPDATE attachments
                 SET imap_section = ?2,
                     filename = COALESCE(?3, filename),
                     mime_type = COALESCE(?4, mime_type),
                     size = COALESCE(?5, size),
                     content_id = COALESCE(?6, content_id),
                     is_inline = ?7
                 WHERE id = ?1",
                params![
                    id,
                    attachment.section,
                    attachment.filename,
                    attachment.mime_type,
                    attachment.size as i64,
                    attachment.content_id,
                    attachment.is_inline as i64,
                ],
            )?;
            id
        } else {
            conn.execute(
                "INSERT INTO attachments (
                   message_id, filename, mime_type, size, content_id, is_inline, imap_section
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    message_id,
                    attachment.filename,
                    attachment.mime_type,
                    attachment.size as i64,
                    attachment.content_id,
                    attachment.is_inline as i64,
                    attachment.section,
                ],
            )?;
            conn.last_insert_rowid()
        };
        ids.push(id);
    }
    Ok(ids)
}

/// The server no longer has this message. With `keep` (the account option
/// "Keep messages the server no longer has") it stays in its folder, marked, and
/// is never sent to the server again; without it, it is removed like any message
/// expunged remotely. Returns whether it was kept.
pub fn server_removed(conn: &Connection, id: i64, keep: bool) -> Result<bool> {
    // The same message (by Message-ID) still lives elsewhere on the server in
    // this account (another program moved it): there is nothing to keep, the
    // other copy is the message.
    let lives_elsewhere: bool = conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM messages gone
             JOIN messages other ON other.account_id = gone.account_id
                               AND other.message_id = gone.message_id
                               AND other.id != gone.id
                               AND other.server_missing = 0
             WHERE gone.id = ?1 AND gone.message_id IS NOT NULL AND gone.message_id != '')",
        params![id],
        |row| row.get(0),
    )?;
    if keep && !lives_elsewhere {
        // No server position any more: `uid` goes, so the same number can be
        // used again by the server without clashing with this copy.
        conn.execute(
            "UPDATE messages SET server_missing = 1, uid = NULL WHERE id = ?1",
            params![id],
        )?;
        Ok(true)
    } else {
        delete(conn, id)?;
        Ok(false)
    }
}

/// The server has the message again (it came back with an update): the note
/// goes away.
pub fn server_present(conn: &Connection, id: i64) -> Result<()> {
    conn.execute(
        "UPDATE messages SET server_missing = 0 WHERE id = ?1 AND server_missing = 1",
        params![id],
    )?;
    Ok(())
}

/// Whether the message is only kept here.
pub fn is_server_missing(conn: &Connection, id: i64) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT server_missing FROM messages WHERE id = ?1",
            params![id],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .unwrap_or(0)
        != 0)
}

/// A message with this Message-ID just arrived from the server (a move made by
/// another program, or a restore): the kept copies of it in the account go, so
/// the message is not listed twice. Returns how many were removed.
pub fn drop_kept_copies_of(
    conn: &Connection,
    account_id: i64,
    message_id_header: &str,
    except: i64,
) -> Result<usize> {
    if message_id_header.is_empty() {
        return Ok(0);
    }
    let rows: Vec<(i64, Option<i64>)> = {
        let mut stmt = conn.prepare_cached(
            "SELECT id, thread_id FROM messages
             WHERE account_id = ?1 AND message_id = ?2 AND server_missing = 1 AND id != ?3",
        )?;
        stmt.query_map(params![account_id, message_id_header, except], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?
    };
    for (id, thread_id) in &rows {
        delete(conn, *id)?;
        if let Some(thread_id) = thread_id {
            super::threads::recompute(conn, *thread_id)?;
        }
    }
    Ok(rows.len())
}

/// Remove a message that was expunged remotely.
pub fn delete(conn: &Connection, id: i64) -> Result<()> {
    conn.execute("DELETE FROM messages_fts WHERE rowid = ?1", params![id])
        .ok();
    crate::compose_cache::carry_away(conn, id, crate::models::now_ms())?;
    conn.execute("DELETE FROM messages WHERE id = ?1", params![id])?;
    Ok(())
}

/// Whether a sender's read-receipt request may be offered to the person, and
/// to which address. The rules keep a receipt from leaking where it should not:
/// the request must still be unanswered; the message must be received mail, not
/// in Trash, Spam, Sent or Drafts; the receipt address must be in the sender's
/// own domain (a receipt to a third party is a tracking channel); and the
/// account's own address, or one of its verified send-as aliases, must be a To
/// or Cc recipient (not a Bcc copy, not a list).
pub fn receipt_offer(
    receipt_to: Option<&str>,
    answered: bool,
    from: &str,
    to: &[Address],
    cc: &[Address],
    own_addresses: &[String],
    folder_role: Option<&str>,
) -> Option<String> {
    let receipt_to = receipt_to?;
    let domain = |address: &str| {
        address
            .rsplit_once('@')
            .map(|(_, domain)| domain.to_ascii_lowercase())
    };
    let allowed_folder = !matches!(
        folder_role,
        Some("trash" | "spam" | "junk" | "sent" | "drafts")
    );
    let addressed = to.iter().chain(cc).any(|address| {
        own_addresses
            .iter()
            .any(|own| own.eq_ignore_ascii_case(&address.email))
    });
    (!answered
        && allowed_folder
        && addressed
        && domain(receipt_to).is_some()
        && domain(receipt_to) == domain(from))
    .then(|| receipt_to.to_owned())
}

/// Remember (or clear) the request found in a fetched body's headers.
pub fn set_receipt_request(conn: &Connection, id: i64, receipt_to: Option<&str>) -> Result<()> {
    conn.execute(
        "UPDATE messages SET receipt_to = ?2 WHERE id = ?1 AND receipt_to IS NOT ?2",
        params![id, receipt_to],
    )?;
    Ok(())
}

/// The person answered the request; it is not offered again.
pub fn mark_receipt_sent(conn: &Connection, id: i64) -> Result<()> {
    conn.execute(
        "UPDATE messages SET receipt_state = 1 WHERE id = ?1",
        params![id],
    )?;
    Ok(())
}

/// A JSON array of strings as stored by `json_group_array`; anything else is
/// an empty list.
fn parse_json_strings(text: &str) -> Vec<String> {
    serde_json::from_str(text).unwrap_or_default()
}

/// The addresses a message was sent to that belong to the account (its own
/// address or a verified alias), in the order To, Cc.
pub fn own_recipients(
    conn: &Connection,
    account_id: i64,
    to: &[Address],
    cc: &[Address],
) -> Result<Vec<String>> {
    let mut statement = conn.prepare(
        "SELECT email FROM accounts WHERE id = ?1
         UNION SELECT email FROM sender_identities
          WHERE account_id = ?1 AND (is_primary = 1 OR verification_status = 'accepted')",
    )?;
    let own: Vec<String> = statement
        .query_map([account_id], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(to
        .iter()
        .chain(cc)
        .filter(|address| own.iter().any(|o| o.eq_ignore_ascii_case(&address.email)))
        .map(|address| address.email.clone())
        .collect())
}

fn detail_from_row(row: &rusqlite::Row) -> rusqlite::Result<MessageDetail> {
    let subject: String = row.get("subject")?;
    let prefix: String = row.get("local_subject_prefix")?;
    let automation_note = row.get::<_, String>("local_body_note")?;
    let to = parse_addrs(&row.get::<_, String>("to_json")?, 5)?;
    let cc = parse_addrs(&row.get::<_, String>("cc_json")?, 6)?;
    let from_addr: String = row
        .get::<_, Option<String>>("from_addr")?
        .unwrap_or_default();
    let receipt_to =
        if row.get::<_, i64>("is_draft")? == 0 && row.get::<_, i64>("is_outgoing")? == 0 {
            receipt_offer(
                row.get::<_, Option<String>>("receipt_to")?.as_deref(),
                row.get::<_, i64>("receipt_state")? != 0,
                &from_addr,
                &to,
                &cc,
                &parse_json_strings(&row.get::<_, String>("own_addresses")?),
                row.get::<_, Option<String>>("folder_role")?.as_deref(),
            )
        } else {
            None
        };
    Ok(MessageDetail {
        id: row.get("id")?,
        thread_id: row.get::<_, Option<i64>>("thread_id")?.unwrap_or(0),
        account_id: row.get("account_id")?,
        from: Address {
            name: row.get("from_name")?,
            email: row
                .get::<_, Option<String>>("from_addr")?
                .unwrap_or_default(),
        },
        to,
        cc,
        bcc: parse_addrs(&row.get::<_, String>("bcc_json")?, 7)?,
        subject: if prefix.is_empty() {
            subject
        } else {
            format!("{prefix}{subject}")
        },
        date: row.get("date")?,
        is_read: row.get::<_, i64>("is_read")? != 0,
        is_starred: row.get::<_, i64>("is_starred")? != 0,
        is_draft: row.get::<_, i64>("is_draft")? != 0,
        is_outgoing: row.get::<_, i64>("is_outgoing")? != 0,
        snippet: row.get("snippet")?,
        body_state: row.get("body_state")?,
        text_body: row.get("text_body")?,
        html_body: row.get("html_body")?,
        automation_note: (!automation_note.trim().is_empty()).then_some(automation_note),
        attachments: Vec::new(),
        list_unsubscribe: row.get("list_unsubscribe")?,
        list_unsubscribe_post: row.get("list_unsubscribe_post")?,
        via: row.get("sender_addr")?,
        sender_verification: SenderVerification::from_storage(
            &row.get::<_, String>("sender_verification")?,
        ),
        importance: row.get("importance")?,
        receipt_to,
        returned_receipts: Vec::new(),
        send_state: row.get("send_state")?,
        send_error: row.get("send_error")?,
        server_missing: row.get::<_, i64>("server_missing")? != 0,
    })
}

/// Correlated-subquery columns that annotate a draft with the state of its
/// queued send action, so a stuck/failed send stays visible with its error
/// instead of looking like an ordinary draft. `NULL` for anything without an
/// active send action. Kept as a shared fragment so `detail` and
/// `list_for_thread` expose the same columns `detail_from_row` reads.
const SEND_STATE_COLS: &str = "
    (SELECT CASE WHEN pa.state = 'failed' OR pa.last_error IS NOT NULL
                 THEN 'failed' ELSE 'queued' END
     FROM pending_actions pa
     WHERE pa.message_id = m.id AND pa.kind = 'send'
       AND pa.state IN ('pending', 'inflight', 'failed')
     ORDER BY pa.id DESC LIMIT 1) AS send_state,
    (SELECT pa.last_error
     FROM pending_actions pa
     WHERE pa.message_id = m.id AND pa.kind = 'send'
       AND pa.state IN ('pending', 'inflight', 'failed')
     ORDER BY pa.id DESC LIMIT 1) AS send_error";

// Message details intentionally omit sync-only identifiers, MIME plans, raw
// paths, and address fields the reader never touches. Besides avoiding large
// unused text values, the explicit projection keeps decoding independent of
// the physical table column order.
const DETAIL_MESSAGE_COLS: &str = "
    m.id AS id, m.thread_id AS thread_id, m.account_id AS account_id,
    m.from_name AS from_name, m.from_addr AS from_addr, m.to_json AS to_json,
    m.cc_json AS cc_json, m.bcc_json AS bcc_json, m.subject AS subject,
    m.local_subject_prefix AS local_subject_prefix, m.date AS date,
    m.is_read AS is_read, m.is_starred AS is_starred, m.is_draft AS is_draft,
    m.is_outgoing AS is_outgoing, m.snippet AS snippet, m.body_state AS body_state,
    m.local_body_note AS local_body_note, m.list_unsubscribe AS list_unsubscribe,
    m.list_unsubscribe_post AS list_unsubscribe_post, m.sender_addr AS sender_addr,
    m.sender_verification AS sender_verification, m.importance AS importance,
    m.receipt_to AS receipt_to, m.receipt_state AS receipt_state,
    m.server_missing AS server_missing,
    (SELECT COALESCE(json_group_array(x.email), '[]') FROM (
        SELECT a.email AS email FROM accounts a WHERE a.id = m.account_id
        UNION
        SELECT si.email FROM sender_identities si
         WHERE si.account_id = m.account_id
           AND (si.is_primary = 1 OR si.verification_status = 'accepted')) x) AS own_addresses,
    (SELECT f.role FROM folders f WHERE f.id = m.folder_id) AS folder_role";

fn attachment_meta_from_row(
    row: &rusqlite::Row,
    first_col: usize,
) -> rusqlite::Result<AttachmentMeta> {
    Ok(AttachmentMeta {
        id: row.get(first_col)?,
        // Decode RFC 2047 encoded-words at read time so rows synced before the
        // BODYSTRUCTURE decode fix still display a readable name (idempotent for
        // already-clean values).
        filename: row
            .get::<_, Option<String>>(first_col + 1)?
            .map(|name| crate::mime::decode_encoded_words(&name)),
        mime_type: row.get(first_col + 2)?,
        size: row.get(first_col + 3)?,
        is_inline: row.get::<_, i64>(first_col + 4)? != 0,
    })
}

pub fn detail(conn: &Connection, id: i64) -> Result<MessageDetail> {
    let sql = format!(
        "SELECT {DETAIL_MESSAGE_COLS}, b.text_body, b.html_body, {SEND_STATE_COLS}
         FROM messages m LEFT JOIN message_bodies b ON b.message_id = m.id
         WHERE m.id = ?1"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut detail = stmt
        .query_row(params![id], detail_from_row)
        .optional()?
        .ok_or_else(|| CoreError::NotFound(format!("message {id}")))?;

    let mut astmt = conn.prepare(
        "SELECT id, filename, mime_type, size, is_inline FROM attachments WHERE message_id = ?1",
    )?;
    let atts = astmt.query_map(params![id], |row| attachment_meta_from_row(row, 0))?;
    for a in atts {
        detail.attachments.push(a?);
    }
    if detail.is_outgoing && !detail.is_draft {
        let own_id: Option<String> = conn.query_row(
            "SELECT message_id FROM messages WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )?;
        if let Some(own_id) = own_id {
            detail.returned_receipts = super::returned_receipts::displayed_for(
                conn,
                detail.account_id,
                own_id.trim_matches(|c| c == '<' || c == '>'),
            )?;
        }
    }
    Ok(detail)
}

/// Remove composer staging rows and return their app-managed file paths so the
/// caller can delete them after the surrounding transaction commits.
pub fn take_draft_attachment_paths(conn: &Connection, draft_id: i64) -> Result<Vec<String>> {
    let paths = {
        let mut statement = conn
            .prepare("SELECT file_path FROM draft_attachments WHERE draft_id = ?1 ORDER BY id")?;
        statement
            .query_map(params![draft_id], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    conn.execute(
        "DELETE FROM draft_attachments WHERE draft_id = ?1",
        params![draft_id],
    )?;
    Ok(paths)
}

pub fn latest_in_thread(conn: &Connection, thread_id: i64) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT id FROM messages WHERE thread_id = ?1 ORDER BY date DESC, id DESC LIMIT 1",
            params![thread_id],
            |row| row.get(0),
        )
        .optional()?)
}

pub fn list_for_thread(conn: &Connection, thread_id: i64) -> Result<Vec<MessageDetail>> {
    let sql = format!(
        "SELECT {DETAIL_MESSAGE_COLS}, b.text_body, b.html_body, {SEND_STATE_COLS}
         FROM messages m LEFT JOIN message_bodies b ON b.message_id = m.id
         WHERE m.thread_id = ?1
         ORDER BY m.date ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut out = stmt
        .query_map(params![thread_id], detail_from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if out.is_empty() {
        return Ok(out);
    }

    let mut astmt = conn.prepare(
        "SELECT a.message_id, a.id, a.filename, a.mime_type, a.size, a.is_inline
         FROM attachments a JOIN messages m ON m.id = a.message_id
         WHERE m.thread_id = ?1",
    )?;
    let mut by_message: std::collections::HashMap<i64, Vec<AttachmentMeta>> =
        std::collections::HashMap::new();
    let atts = astmt.query_map(params![thread_id], |row| {
        Ok((row.get::<_, i64>(0)?, attachment_meta_from_row(row, 1)?))
    })?;
    for a in atts {
        let (mid, meta) = a?;
        by_message.entry(mid).or_default().push(meta);
    }
    for m in &mut out {
        if let Some(atts) = by_message.remove(&m.id) {
            m.attachments = atts;
        }
    }
    Ok(out)
}

/// Conversation headers and snippets without materializing stored bodies or
/// attachment rows. The reader uses this for its virtualized thread timeline
/// and loads only the expanded message body separately.
pub fn list_outline_for_thread(conn: &Connection, thread_id: i64) -> Result<Vec<MessageDetail>> {
    let sql = format!(
        "SELECT {DETAIL_MESSAGE_COLS}, NULL AS text_body, NULL AS html_body, {SEND_STATE_COLS}
         FROM messages m
         WHERE m.thread_id = ?1
         ORDER BY m.date ASC, m.id ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    Ok(stmt
        .query_map(params![thread_id], detail_from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

/// All (id, uid) pairs currently mapped in a folder - used for expunge reconciliation.
pub fn uids_in_folder(conn: &Connection, folder_id: i64) -> Result<Vec<(i64, i64)>> {
    let mut stmt =
        conn.prepare("SELECT id, uid FROM messages WHERE folder_id = ?1 AND uid IS NOT NULL")?;
    let rows = stmt
        .query_map(params![folder_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub fn max_uid_in_folder(conn: &Connection, folder_id: i64) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT COALESCE(MAX(uid), 0) FROM messages WHERE folder_id = ?1",
        params![folder_id],
        |r| r.get(0),
    )?)
}

/// The user's own sent messages with bodies, newest first - the corpus for
/// learning their writing voice. `(id, subject, text_body)`.
pub fn list_sent_bodies(
    conn: &Connection,
    account_id: Option<i64>,
    limit: i64,
) -> Result<Vec<(i64, String, String)>> {
    let (acc_sql, bind): (&str, Vec<Box<dyn rusqlite::types::ToSql>>) = match account_id {
        Some(id) => ("AND m.account_id = ?2", vec![Box::new(limit), Box::new(id)]),
        None => ("", vec![Box::new(limit)]),
    };
    let sql = format!(
        "SELECT m.id, m.subject, b.text_body
         FROM messages m
         JOIN folders f ON f.id = m.folder_id AND f.role = 'sent'
         JOIN message_bodies b ON b.message_id = m.id
         WHERE m.is_draft = 0 AND b.text_body IS NOT NULL AND b.text_body <> '' {acc_sql}
         ORDER BY m.date DESC LIMIT ?1"
    );
    let mut stmt = conn.prepare(&sql)?;
    let params_ref: Vec<&dyn rusqlite::types::ToSql> = bind.iter().map(|b| b.as_ref()).collect();
    let rows = stmt
        .query_map(params_ref.as_slice(), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Of `ids`, return those that are the user's own sent (non-draft) messages,
/// preserving the input order. Used to keep only self-authored few-shot hits.
pub fn filter_sent(conn: &Connection, ids: &[i64]) -> Result<Vec<i64>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let id_list = ids
        .iter()
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "SELECT m.id FROM messages m
         JOIN folders f ON f.id = m.folder_id AND f.role = 'sent'
         WHERE m.is_draft = 0 AND m.id IN ({id_list})"
    );
    let mut stmt = conn.prepare(&sql)?;
    let sent: std::collections::HashSet<i64> = stmt
        .query_map([], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(ids.iter().copied().filter(|id| sent.contains(id)).collect())
}

/// Messages in a folder still lacking bodies, newest first.
pub fn missing_bodies(conn: &Connection, folder_id: i64, limit: i64) -> Result<Vec<(i64, i64)>> {
    missing_bodies_at(conn, folder_id, limit, now_ms(), None)
}

pub fn missing_bodies_since(
    conn: &Connection,
    folder_id: i64,
    limit: i64,
    cutoff_ms: Option<i64>,
) -> Result<Vec<(i64, i64)>> {
    missing_bodies_at(conn, folder_id, limit, now_ms(), cutoff_ms)
}

/// One newest-first page for background body planning. The `(date, id)`
/// cursor remains stable when many messages have the same timestamp.
pub fn missing_bodies_page_since(
    conn: &Connection,
    folder_id: i64,
    limit: i64,
    cutoff_ms: Option<i64>,
    cursor: Option<(i64, i64)>,
) -> Result<Vec<(i64, i64, i64)>> {
    let (before_date, before_id) = cursor.unwrap_or((i64::MAX, i64::MAX));
    let mut stmt = conn.prepare(
        "SELECT m.id, m.uid, m.date
         FROM messages m
         JOIN folders f ON f.id = m.folder_id
         JOIN accounts a ON a.id = m.account_id
         LEFT JOIN sync_failures sf
           ON sf.stage = 'content' AND sf.message_id = m.id
         WHERE m.folder_id = ?1 AND m.uid IS NOT NULL AND m.body_state = 'none'
           AND (a.provider = 'gmail' OR COALESCE(f.role, '') <> 'all')
           AND (sf.id IS NULL OR sf.next_retry_at IS NULL OR sf.next_retry_at <= ?3)
           AND (?4 IS NULL OR COALESCE(m.internal_date, m.date) >= ?4)
           AND (m.date, m.id) < (?5, ?6)
         ORDER BY m.date DESC, m.id DESC LIMIT ?2",
    )?;
    Ok(stmt
        .query_map(
            params![
                folder_id,
                limit,
                now_ms(),
                cutoff_ms,
                before_date,
                before_id
            ],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

fn missing_bodies_at(
    conn: &Connection,
    folder_id: i64,
    limit: i64,
    now: i64,
    cutoff_ms: Option<i64>,
) -> Result<Vec<(i64, i64)>> {
    let mut stmt = conn.prepare(
        "SELECT m.id, m.uid
         FROM messages m
         JOIN folders f ON f.id = m.folder_id
         JOIN accounts a ON a.id = m.account_id
         LEFT JOIN sync_failures sf
           ON sf.stage = 'content' AND sf.message_id = m.id
         WHERE m.folder_id = ?1 AND m.uid IS NOT NULL AND m.body_state = 'none'
           AND (a.provider = 'gmail' OR COALESCE(f.role, '') <> 'all')
           AND (sf.id IS NULL OR sf.next_retry_at IS NULL OR sf.next_retry_at <= ?3)
           AND (?4 IS NULL OR COALESCE(m.internal_date, m.date) >= ?4)
         ORDER BY m.date DESC LIMIT ?2",
    )?;
    let rows = stmt
        .query_map(params![folder_id, limit, now, cutoff_ms], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{repo::sync_failures, testutil};

    fn address(email: &str) -> Address {
        Address {
            name: None,
            email: email.into(),
        }
    }

    #[test]
    fn a_message_sent_to_a_verified_alias_is_offered_a_receipt() {
        let own = vec!["me@test.dev".to_owned(), "Alias@Test.dev".to_owned()];
        let offer = |to: &[Address]| {
            receipt_offer(
                Some("boss@example.org"),
                false,
                "boss@example.org",
                to,
                &[],
                &own,
                Some("inbox"),
            )
        };
        assert!(offer(&[address("alias@test.dev")]).is_some());
        assert!(offer(&[address("me@test.dev")]).is_some());
        // Someone else's address, or an account with no addresses, gets none.
        assert!(offer(&[address("other@test.dev")]).is_none());
        assert!(
            receipt_offer(
                Some("boss@example.org"),
                false,
                "boss@example.org",
                &[address("me@test.dev")],
                &[],
                &[],
                None
            )
            .is_none()
        );
        assert_eq!(parse_json_strings("[\"a@b.c\"]"), vec!["a@b.c".to_owned()]);
        assert!(parse_json_strings("not json").is_empty());
    }

    #[test]
    fn a_receipt_request_is_offered_only_where_it_is_safe_to_answer() {
        let to = [address("me@test.dev")];
        let own = vec!["me@test.dev".to_owned()];
        let offer = |receipt: Option<&str>,
                     answered: bool,
                     from: &str,
                     to: &[Address],
                     cc: &[Address],
                     role: Option<&str>| {
            receipt_offer(receipt, answered, from, to, cc, &own, role)
        };
        let ok = offer(
            Some("boss@example.org"),
            false,
            "Boss@Example.org",
            &to,
            &[],
            Some("inbox"),
        );
        assert_eq!(ok.as_deref(), Some("boss@example.org"));
        // A Cc recipient may answer too.
        assert!(
            offer(
                Some("boss@example.org"),
                false,
                "boss@example.org",
                &[],
                &to,
                None
            )
            .is_some()
        );
        // No request, already answered, or a receipt address outside the
        // sender's own domain (a tracking channel).
        assert!(offer(None, false, "boss@example.org", &to, &[], None).is_none());
        assert!(
            offer(
                Some("boss@example.org"),
                true,
                "boss@example.org",
                &to,
                &[],
                None
            )
            .is_none()
        );
        assert!(
            offer(
                Some("track@tracker.example"),
                false,
                "boss@example.org",
                &to,
                &[],
                None
            )
            .is_none()
        );
        // A Bcc copy or a list: the account's address is in neither To nor Cc.
        let others = [address("list@example.org")];
        assert!(
            offer(
                Some("boss@example.org"),
                false,
                "boss@example.org",
                &others,
                &[],
                None
            )
            .is_none()
        );
        // Mail that was thrown away or is the person's own.
        for role in ["trash", "spam", "sent", "drafts"] {
            assert!(
                offer(
                    Some("boss@example.org"),
                    false,
                    "boss@example.org",
                    &to,
                    &[],
                    Some(role)
                )
                .is_none(),
                "{role}"
            );
        }
    }

    #[test]
    fn a_stored_request_shows_in_the_detail_until_a_receipt_is_sent() {
        let conn = testutil::conn();
        testutil::seed_account(&conn);
        let (_, id) = testutil::seed_message(&conn, "boss@example.org", "Report", false);
        conn.execute(
            "UPDATE messages SET to_json = ?2 WHERE id = ?1",
            params![id, r#"[{"name":null,"email":"me@test.dev"}]"#],
        )
        .unwrap();
        assert!(detail(&conn, id).unwrap().receipt_to.is_none());
        set_receipt_request(&conn, id, Some("boss@example.org")).unwrap();
        assert_eq!(
            detail(&conn, id).unwrap().receipt_to.as_deref(),
            Some("boss@example.org")
        );
        mark_receipt_sent(&conn, id).unwrap();
        assert!(detail(&conn, id).unwrap().receipt_to.is_none());
    }

    #[test]
    fn missing_body_pages_cover_equal_timestamps_without_repeating_ids() {
        let conn = testutil::conn();
        testutil::seed_account(&conn);
        let (thread, _) = testutil::seed_message(&conn, "sender@example.com", "Subject", false);
        for uid in 2..=7 {
            conn.execute(
                "INSERT INTO messages (thread_id, account_id, folder_id, uid, message_id, subject, date)
                 VALUES (?1, 1, 1, ?2, 'page-' || ?2, 'Subject', 1000)",
                params![thread, uid],
            )
            .unwrap();
        }
        let mut cursor = None;
        let mut ids = Vec::new();
        loop {
            let page = missing_bodies_page_since(&conn, 1, 2, None, cursor).unwrap();
            if page.is_empty() {
                break;
            }
            cursor = page.last().map(|(id, _, date)| (*date, *id));
            ids.extend(page.into_iter().map(|(id, _, _)| id));
        }
        assert_eq!(ids.len(), 7);
        assert!(ids.windows(2).all(|pair| pair[0] > pair[1]));
        let plan = conn
            .prepare(
                "EXPLAIN QUERY PLAN SELECT m.id, m.uid, m.date FROM messages m
                 JOIN folders f ON f.id = m.folder_id
                 JOIN accounts a ON a.id = m.account_id
                 LEFT JOIN sync_failures sf ON sf.stage = 'content' AND sf.message_id = m.id
                 WHERE m.folder_id = 1 AND m.uid IS NOT NULL AND m.body_state = 'none'
                   AND (a.provider = 'gmail' OR COALESCE(f.role, '') <> 'all')
                   AND (sf.id IS NULL OR sf.next_retry_at IS NULL OR sf.next_retry_at <= 0)
                   AND (m.date, m.id) < (1000, 9999)
                 ORDER BY m.date DESC, m.id DESC LIMIT 2",
            )
            .unwrap()
            .query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            plan.iter()
                .any(|step| step.contains("idx_messages_pending_body_page")
                    && step.contains("date<?")),
            "unexpected body-page plan: {plan:?}"
        );
    }

    #[test]
    fn missing_body_page_defers_recorded_failure_without_a_memory_skip_set() {
        let conn = testutil::conn();
        testutil::seed_account(&conn);
        let (_, failed_id) = testutil::seed_message(&conn, "sender@example.com", "Subject", false);
        let first = missing_bodies_page_since(&conn, 1, 2, None, None).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].0, failed_id);

        sync_failures::record_content(&conn, failed_id, Some(now_ms() + 60_000), "omitted")
            .unwrap();
        assert!(
            missing_bodies_page_since(&conn, 1, 2, None, None)
                .unwrap()
                .is_empty()
        );
        sync_failures::clear_content(&conn, failed_id).unwrap();
        assert_eq!(
            missing_bodies_page_since(&conn, 1, 2, None, None).unwrap()[0].0,
            failed_id
        );
    }

    #[test]
    fn preview_selects_only_the_newest_message_without_fetching_history() {
        let conn = testutil::conn();
        testutil::seed_account(&conn);
        let (thread, old) = testutil::seed_message(&conn, "sender@example.com", "Subject", false);
        conn.execute("UPDATE messages SET date = 1 WHERE id = ?1", [old])
            .unwrap();
        for uid in 100..200 {
            conn.execute(
                "INSERT INTO messages (thread_id, account_id, folder_id, uid, message_id, subject, from_addr, date)
                 VALUES (?1, 1, 1, ?2, 'preview-' || ?2, 'Subject', 'sender@example.com', 2)",
                params![thread, uid],
            ).unwrap();
        }
        let newest = conn.last_insert_rowid();
        assert_eq!(latest_in_thread(&conn, thread).unwrap(), Some(newest));
        assert_eq!(latest_in_thread(&conn, -1).unwrap(), None);
        assert!(begin_body_fetch(&conn, newest).unwrap());
        let claimed: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE body_state = 'fetching'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(claimed, 1);
    }

    #[test]
    fn body_fetch_claim_deduplicates_and_can_be_released() {
        let conn = testutil::conn();
        testutil::seed_account(&conn);
        let (_, message_id) = testutil::seed_message(&conn, "sender@test.dev", "Subject", false);

        assert!(begin_body_fetch(&conn, message_id).unwrap());
        assert!(!begin_body_fetch(&conn, message_id).unwrap());
        cancel_body_fetch(&conn, message_id).unwrap();
        assert!(begin_body_fetch(&conn, message_id).unwrap());
    }

    /// The batched list_for_thread must return exactly what per-message
    /// detail() calls would, in date order, across the body/attachment
    /// combinations: cached body + attachments, cached body only, no body.
    #[test]
    fn list_for_thread_matches_per_message_detail() {
        let c = testutil::conn();
        testutil::seed_account(&c);
        let (thread_id, first_id) = testutil::seed_message(&c, "a@test.dev", "Subject", false);
        let mut ids = vec![first_id];
        for i in 2..=3 {
            c.execute(
                "INSERT INTO messages (thread_id, account_id, folder_id, uid, message_id,
                 subject, from_addr, date, is_read, is_draft, is_outgoing)
                 VALUES (?1, 1, 1, ?2, 'mid-x-' || ?2, 'Subject', 'a@test.dev', ?3, 0, 0, 0)",
                params![thread_id, 100 + i, 1000 + i],
            )
            .unwrap();
            ids.push(c.last_insert_rowid());
        }
        store_body(
            &c,
            ids[0],
            Some("plain"),
            Some("<p>html</p>"),
            None,
            true,
            None,
        )
        .unwrap();
        store_body(&c, ids[1], Some("only text"), None, None, false, None).unwrap();
        // ids[2] stays body_state = 'none'.
        c.execute(
            "INSERT INTO attachments (message_id, filename, mime_type, size, is_inline, imap_section)
             VALUES (?1, 'a.png', 'image/png', 10, 1, '2'), (?1, 'b.pdf', 'application/pdf', 20, 0, '3')",
            params![ids[0]],
        )
        .unwrap();

        let batched = list_for_thread(&c, thread_id).unwrap();
        assert_eq!(batched.len(), 3);
        let looped: Vec<MessageDetail> =
            batched.iter().map(|m| detail(&c, m.id).unwrap()).collect();
        for (b, l) in batched.iter().zip(&looped) {
            assert_eq!(b.id, l.id);
            assert_eq!(b.text_body, l.text_body);
            assert_eq!(b.html_body, l.html_body);
            assert_eq!(b.body_state, l.body_state);
            assert_eq!(b.attachments.len(), l.attachments.len());
            for (ba, la) in b.attachments.iter().zip(&l.attachments) {
                assert_eq!(ba.id, la.id);
                assert_eq!(ba.filename, la.filename);
                assert_eq!(ba.is_inline, la.is_inline);
            }
        }
        // Date order preserved.
        let dates: Vec<i64> = batched.iter().map(|m| m.date).collect();
        let mut sorted = dates.clone();
        sorted.sort_unstable();
        assert_eq!(dates, sorted);
    }

    #[test]
    fn thread_outline_keeps_headers_but_omits_body_and_attachments() {
        let c = testutil::conn();
        testutil::seed_account(&c);
        let (thread_id, message_id) =
            testutil::seed_message(&c, "sender@test.dev", "Subject", false);
        store_body(
            &c,
            message_id,
            Some("plain body"),
            Some("<p>rich body</p>"),
            None,
            true,
            None,
        )
        .unwrap();
        c.execute(
            "INSERT INTO attachments (message_id, filename, mime_type, size, is_inline)
             VALUES (?1, 'report.pdf', 'application/pdf', 42, 0)",
            [message_id],
        )
        .unwrap();

        let outline = list_outline_for_thread(&c, thread_id).unwrap();

        assert_eq!(outline.len(), 1);
        assert_eq!(outline[0].id, message_id);
        assert_eq!(outline[0].subject, "Subject");
        assert_eq!(outline[0].body_state, "cached");
        assert!(outline[0].text_body.is_none());
        assert!(outline[0].html_body.is_none());
        assert!(outline[0].attachments.is_empty());
    }

    /// A thread whose rows predate the List-Unsubscribe header fetch offers no
    /// stored header, but its cached raws are candidates for recovery; once one
    /// is backfilled it becomes the thread's unsubscribe target.
    #[test]
    fn unsubscribe_target_falls_back_to_raw_candidates() {
        let c = testutil::conn();
        testutil::seed_account(&c);
        let (thread_id, msg_id) = testutil::seed_message(&c, "news@test.dev", "Weekly", false);
        assert_eq!(thread_unsubscribe_message(&c, thread_id).unwrap(), None);
        // No raw on disk yet: nothing to re-read.
        assert!(
            thread_unsubscribe_candidates(&c, thread_id)
                .unwrap()
                .is_empty()
        );

        store_body(
            &c,
            msg_id,
            Some("hi"),
            None,
            Some("/cache/x.eml"),
            false,
            None,
        )
        .unwrap();
        assert_eq!(
            thread_unsubscribe_candidates(&c, thread_id).unwrap(),
            vec![(msg_id, "/cache/x.eml".to_string())]
        );

        set_list_unsubscribe(
            &c,
            msg_id,
            "<https://x.dev/u>",
            Some("List-Unsubscribe=One-Click"),
        )
        .unwrap();
        assert_eq!(
            thread_unsubscribe_message(&c, thread_id).unwrap(),
            Some(msg_id)
        );
        // Backfilled rows drop out of the candidate list.
        assert!(
            thread_unsubscribe_candidates(&c, thread_id)
                .unwrap()
                .is_empty()
        );
        let d = detail(&c, msg_id).unwrap();
        assert_eq!(d.list_unsubscribe.as_deref(), Some("<https://x.dev/u>"));
        assert_eq!(
            d.list_unsubscribe_post.as_deref(),
            Some("List-Unsubscribe=One-Click")
        );
    }

    #[test]
    fn a_message_the_server_no_longer_has_is_removed_or_kept_by_the_account_option() {
        let c = testutil::conn();
        testutil::seed_account(&c);
        let (_, removed) = testutil::seed_message(&c, "a@test.dev", "Removed", false);
        let (_, kept) = testutil::seed_message(&c, "b@test.dev", "Kept", false);
        // Without the option the message goes, as before.
        assert!(!server_removed(&c, removed, false).unwrap());
        assert!(get_row(&c, removed).unwrap().is_none());
        // With it the message stays, marked, and loses its server position.
        assert!(server_removed(&c, kept, true).unwrap());
        let row = get_row(&c, kept).unwrap().expect("kept");
        assert!(is_server_missing(&c, kept).unwrap());
        assert_eq!(row.uid, None);
        assert!(
            uids_in_folder(&c, 1)
                .unwrap()
                .iter()
                .all(|(id, _)| *id != kept)
        );
        // A message that came back from the server is no longer "missing".
        server_present(&c, kept).unwrap();
        assert!(!is_server_missing(&c, kept).unwrap());
    }

    #[test]
    fn a_message_another_program_moved_is_not_kept_twice() {
        let c = testutil::conn();
        testutil::seed_account(&c);
        let (_, old) = testutil::seed_message(&c, "a@test.dev", "Moved", false);
        // The same message, by Message-ID, now lives in another folder.
        c.execute(
            "INSERT INTO folders (id, account_id, imap_name) VALUES (5, 1, 'Archive')",
            [],
        )
        .unwrap();
        let old_mid: String = c
            .query_row(
                "SELECT message_id FROM messages WHERE id=?1",
                params![old],
                |r| r.get(0),
            )
            .unwrap();
        c.execute(
            "INSERT INTO messages (account_id, folder_id, uid, message_id, subject, date)
             VALUES (1, 5, 77, ?1, 'Moved', 1000)",
            params![old_mid],
        )
        .unwrap();
        let new = c.last_insert_rowid();
        // The old position vanished: with "keep" it is still removed, because
        // the message is on the server in its new place.
        assert!(!server_removed(&c, old, true).unwrap());
        assert!(get_row(&c, old).unwrap().is_none());
        assert!(get_row(&c, new).unwrap().is_some());

        // The other order: the copy was kept first, then the message showed up.
        let (_, kept) = testutil::seed_message(&c, "c@test.dev", "Back", false);
        assert!(server_removed(&c, kept, true).unwrap());
        let kept_mid: String = c
            .query_row(
                "SELECT message_id FROM messages WHERE id=?1",
                params![kept],
                |r| r.get(0),
            )
            .unwrap();
        c.execute(
            "INSERT INTO messages (account_id, folder_id, uid, message_id, subject, date)
             VALUES (1, 5, 78, ?1, 'Back', 1000)",
            params![kept_mid],
        )
        .unwrap();
        let again = c.last_insert_rowid();
        assert_eq!(drop_kept_copies_of(&c, 1, &kept_mid, again).unwrap(), 1);
        assert!(get_row(&c, kept).unwrap().is_none());
        assert!(get_row(&c, again).unwrap().is_some());
        assert_eq!(drop_kept_copies_of(&c, 1, "", again).unwrap(), 0);
    }

    #[test]
    fn actions_on_a_kept_message_queue_nothing_and_a_permanent_delete_removes_it() {
        let c = testutil::conn();
        testutil::seed_account(&c);
        let (thread, kept) = testutil::seed_message(&c, "a@test.dev", "Kept", false);
        let (_, normal) = testutil::seed_message(&c, "b@test.dev", "Normal", false);
        server_removed(&c, kept, true).unwrap();
        let payload = serde_json::json!({});
        // A normal message queues its action; the kept one does not.
        let queued = crate::db::repo::actions::enqueue(
            &c,
            1,
            "mark_read",
            Some(normal),
            None,
            &payload,
            None,
        )
        .unwrap();
        assert!(queued > 0);
        assert_eq!(
            crate::db::repo::actions::enqueue(
                &c,
                1,
                "mark_read",
                Some(kept),
                Some(thread),
                &payload,
                None
            )
            .unwrap(),
            0
        );
        let pending: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM pending_actions WHERE message_id=?1",
                params![kept],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pending, 0);
        // A permanent delete takes the local copy away at once.
        assert_eq!(
            crate::db::repo::actions::enqueue(
                &c,
                1,
                "delete_permanently",
                Some(kept),
                Some(thread),
                &payload,
                None
            )
            .unwrap(),
            0
        );
        assert!(get_row(&c, kept).unwrap().is_none());
    }

    #[test]
    fn content_progress_counts_only_remotely_fetchable_messages() {
        let c = testutil::conn();
        testutil::seed_account(&c);
        let (_, cached_id) = testutil::seed_message(&c, "one@test.dev", "Cached", false);
        let (_, missing_id) = testutil::seed_message(&c, "two@test.dev", "Missing", false);
        c.execute(
            "UPDATE messages SET body_state = 'cached' WHERE id = ?1",
            params![cached_id],
        )
        .unwrap();
        // Neither local drafts nor rows detached from a remote UID are
        // actionable by the body/content pool.
        c.execute(
            "INSERT INTO messages (account_id, subject, date, is_draft, folder_id, uid)
             VALUES (1, 'Local', 1, 1, NULL, NULL),
                    (1, 'No UID', 2, 0, 1, NULL)",
            [],
        )
        .unwrap();
        // Generic IMAP accounts intentionally skip a special-use All folder;
        // rows left there by an older build must not hold progress open.
        c.execute_batch(
            "INSERT INTO folders (id, account_id, imap_name, role)
             VALUES (2, 1, 'All', 'all');
             INSERT INTO messages (account_id, subject, date, folder_id, uid)
             VALUES (1, 'Skipped duplicate', 3, 2, 9)",
        )
        .unwrap();
        sync_failures::record_content_at(&c, missing_id, None, "decode", 10).unwrap();

        assert_eq!(
            content_progress(&c, 1).unwrap(),
            ContentProgress {
                done: 1,
                total: 2,
                failed: 1,
            }
        );
        assert_eq!(body_progress(&c, 1).unwrap(), (1, 2));

        c.execute(
            "UPDATE messages SET date = CASE id WHEN ?1 THEN 100 ELSE 200 END
             WHERE id IN (?1, ?2)",
            params![cached_id, missing_id],
        )
        .unwrap();
        assert_eq!(
            content_progress_since(&c, 1, Some(150)).unwrap(),
            ContentProgress {
                done: 0,
                total: 1,
                failed: 1,
            }
        );
    }

    #[test]
    fn jmap_adoption_never_relies_on_message_id_alone() {
        let c = testutil::conn();
        testutil::seed_account(&c);
        let (thread_id, message_id) = testutil::seed_message(&c, "one@test.dev", "Subject", false);
        let rfc_message_id = format!("mid-{thread_id}");
        c.execute(
            "UPDATE messages SET size=1234,internal_date=1000 WHERE id=?1",
            params![message_id],
        )
        .unwrap();
        assert_eq!(
            jmap_adoption_candidate(&c, 1, &rfc_message_id, "Subject", 1000, 1234)
                .unwrap()
                .map(|row| row.id),
            Some(message_id)
        );
        assert!(
            jmap_adoption_candidate(&c, 1, &rfc_message_id, "Other", 1000, 1234)
                .unwrap()
                .is_none()
        );
        c.execute(
            "INSERT INTO messages(account_id,folder_id,message_id,subject,date,internal_date,size)
             VALUES(1,1,?1,'Subject',1000,1000,1234)",
            params![rfc_message_id],
        )
        .unwrap();
        assert!(
            jmap_adoption_candidate(&c, 1, &format!("mid-{thread_id}"), "Subject", 1000, 1234)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn sent_adoption_does_not_guess_from_subject_and_time() {
        let c = testutil::conn();
        testutil::seed_account(&c);
        testutil::seed_message(&c, "me@test.dev", "Status", false);
        c.execute("UPDATE messages SET is_outgoing=1, uid=NULL, message_id='local-a', raw_path='sent.eml', date=1000000", []).unwrap();
        assert!(
            outgoing_sent_adoption_candidate(&c, 1, 1, "webmail-b")
                .unwrap()
                .is_none()
        );
        assert!(
            outgoing_sent_adoption_candidate(&c, 1, 1, "")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn sent_adoption_requires_unique_local_submission_in_this_account_and_folder() {
        let c = testutil::conn();
        testutil::seed_account(&c);
        let (_, id) = testutil::seed_message(&c, "me@test.dev", "Subject", false);
        c.execute("UPDATE messages SET is_outgoing=1, uid=NULL, message_id='submission-a', raw_path='sent.eml'", []).unwrap();
        assert_eq!(
            outgoing_sent_adoption_candidate(&c, 1, 1, "submission-a")
                .unwrap()
                .map(|r| r.id),
            Some(id)
        );
        for (account, folder) in [(2, 1), (1, 2)] {
            assert!(
                outgoing_sent_adoption_candidate(&c, account, folder, "submission-a")
                    .unwrap()
                    .is_none()
            );
        }
        for update in ["uid=42", "is_outgoing=0", "raw_path=NULL"] {
            c.execute(&format!("UPDATE messages SET {update}"), [])
                .unwrap();
            assert!(
                outgoing_sent_adoption_candidate(&c, 1, 1, "submission-a")
                    .unwrap()
                    .is_none()
            );
            c.execute(
                "UPDATE messages SET uid=NULL, is_outgoing=1, raw_path='sent.eml'",
                [],
            )
            .unwrap();
        }
        let (_, second) = testutil::seed_message(&c, "me@test.dev", "Subject", false);
        c.execute("UPDATE messages SET uid=NULL, is_outgoing=1, raw_path='other.eml', message_id='submission-a' WHERE id=?1", [second]).unwrap();
        assert!(
            outgoing_sent_adoption_candidate(&c, 1, 1, "submission-a")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn missing_bodies_obeys_content_retry_deadlines_and_all_folder_policy() {
        let c = testutil::conn();
        testutil::seed_account(&c);
        let (_, no_failure) = testutil::seed_message(&c, "one@test.dev", "No failure", false);
        let (_, future) = testutil::seed_message(&c, "two@test.dev", "Future retry", false);
        let (_, due) = testutil::seed_message(&c, "three@test.dev", "Due retry", false);
        let (_, no_deadline) =
            testutil::seed_message(&c, "four@test.dev", "Retry without deadline", false);
        const NOW: i64 = 1_000;
        sync_failures::record_content_at(&c, future, Some(NOW + 1), "fetch", 10).unwrap();
        sync_failures::record_content_at(&c, due, Some(NOW), "fetch", 10).unwrap();
        sync_failures::record_content_at(&c, no_deadline, None, "decode", 10).unwrap();

        let eligible = missing_bodies_at(&c, 1, 20, NOW, None).unwrap();
        let eligible: std::collections::HashSet<i64> =
            eligible.into_iter().map(|(id, _)| id).collect();
        assert_eq!(
            eligible,
            std::collections::HashSet::from([no_failure, due, no_deadline])
        );
        assert!(!eligible.contains(&future));

        c.execute(
            "UPDATE messages SET date = CASE id WHEN ?1 THEN 100 ELSE 200 END
             WHERE id IN (?1, ?2)",
            params![no_failure, due],
        )
        .unwrap();
        let bounded = missing_bodies_at(&c, 1, 20, NOW, Some(150)).unwrap();
        assert!(!bounded.iter().any(|(id, _)| *id == no_failure));
        assert!(bounded.iter().any(|(id, _)| *id == due));

        // Generic IMAP accounts must not download duplicate content from the
        // special-use All folder. Gmail keeps All Mail as its canonical copy.
        c.execute(
            "INSERT INTO folders (id, account_id, imap_name, role)
             VALUES (2, 1, 'All', 'all')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO messages (account_id, folder_id, uid, subject, date)
             VALUES (1, 2, 99, 'All copy', 2)",
            [],
        )
        .unwrap();
        assert!(missing_bodies_at(&c, 2, 20, NOW, None).unwrap().is_empty());
        c.execute("UPDATE accounts SET provider = 'gmail' WHERE id = 1", [])
            .unwrap();
        assert_eq!(missing_bodies_at(&c, 2, 20, NOW, None).unwrap().len(), 1);
    }

    #[test]
    fn mime_plan_and_imap_section_roundtrip_without_replacing_legacy_ids() {
        let c = testutil::conn();
        testutil::seed_account(&c);
        let (_, message_id) = testutil::seed_message(&c, "a@test.dev", "MIME", false);
        let plan = MimePlan {
            version: crate::mime::MIME_PLAN_VERSION,
            text_sections: vec![crate::mime::PlannedTextSection {
                section: "1".into(),
                kind: crate::mime::TextSectionKind::Plain,
                mime_type: "text/plain".into(),
                charset: Some("utf-8".into()),
                transfer_encoding: "quoted-printable".into(),
                size: 42,
            }],
            attachments: Vec::new(),
        };
        set_mime_plan(&c, message_id, Some(&plan)).unwrap();
        assert_eq!(mime_plan(&c, message_id).unwrap(), Some(plan.clone()));

        c.execute(
            "INSERT INTO attachments (message_id, part_id, filename, mime_type, file_path)
             VALUES (?1, 'legacy-2', 'a.pdf', 'application/pdf', '/cache/a.pdf')",
            params![message_id],
        )
        .unwrap();
        let attachment_id = c.last_insert_rowid();
        let planned = PlannedAttachment {
            section: "2".into(),
            filename: Some("a.pdf".into()),
            mime_type: "application/pdf".into(),
            size: 900,
            content_id: None,
            is_inline: false,
            transfer_encoding: "base64".into(),
        };
        assert_eq!(
            upsert_planned_attachments(&c, message_id, std::slice::from_ref(&planned)).unwrap(),
            vec![attachment_id]
        );
        assert_eq!(
            upsert_planned_attachments(&c, message_id, &[planned]).unwrap(),
            vec![attachment_id]
        );
        assert_eq!(
            attachment_by_imap_section(&c, message_id, "2").unwrap(),
            Some(attachment_id)
        );
        replace_attachments(
            &c,
            message_id,
            &[NewAttachment {
                message_id,
                part_id: Some("0"),
                filename: Some("a.pdf"),
                mime_type: Some("application/pdf"),
                size: Some(900),
                content_id: None,
                is_inline: false,
            }],
        )
        .unwrap();
        let legacy: (String, String, i64) = c
            .query_row(
                "SELECT part_id, file_path, size FROM attachments WHERE id = ?1",
                params![attachment_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(legacy, ("0".into(), "/cache/a.pdf".into(), 900));
        assert_eq!(
            attachment_by_imap_section(&c, message_id, "2").unwrap(),
            Some(attachment_id)
        );
        assert_eq!(
            c.query_row(
                "SELECT COUNT(*) FROM attachments WHERE message_id = ?1",
                params![message_id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap(),
            1
        );
    }

    #[test]
    fn local_automation_annotations_are_exposed_without_rewriting_source_fields() {
        let c = testutil::conn();
        testutil::seed_account(&c);
        let (_thread_id, message_id) =
            testutil::seed_message(&c, "billing@vendor.test", "July invoice", false);
        c.execute(
            "UPDATE messages SET local_subject_prefix = '[FINANCE] ',
                                 local_body_note = 'Send to accounts payable.'
             WHERE id = ?1",
            params![message_id],
        )
        .unwrap();

        let shown = detail(&c, message_id).unwrap();
        assert_eq!(shown.subject, "[FINANCE] July invoice");
        assert_eq!(
            shown.automation_note.as_deref(),
            Some("Send to accounts payable.")
        );
        let stored: String = c
            .query_row(
                "SELECT subject FROM messages WHERE id = ?1",
                params![message_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, "July invoice");
    }
}
