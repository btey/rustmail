//! Read marks of newsgroup articles, for `.newsrc` import and export.

use std::collections::HashSet;

use rusqlite::{Connection, params};

use crate::error::Result;
use crate::nntp::client::{ReadRanges, format_ranges, parse_newsrc_marks, ranges_of};

/// The article numbers of `group` that are read, as `.newsrc` ranges. Articles
/// below the oldest one kept here count as read too: they were passed over when
/// the group was first opened (only the newest are imported) or have expired.
/// A group with no article kept here claims nothing.
pub fn read_ranges(conn: &Connection, account_id: i64, group: &str) -> Result<ReadRanges> {
    let mut stmt = conn.prepare(
        "SELECT a.article_no, m.is_read
         FROM nntp_articles a
         JOIN messages m ON m.id = a.message_id
         JOIN folders f ON f.id = a.folder_id
         WHERE f.account_id = ?1 AND f.imap_name = ?2",
    )?;
    let rows: Vec<(u64, bool)> = stmt
        .query_map(params![account_id, group], |row| {
            Ok((row.get::<_, i64>(0)? as u64, row.get::<_, i64>(1)? != 0))
        })?
        .collect::<std::result::Result<_, _>>()?;
    let Some(oldest) = rows.iter().map(|(number, _)| *number).min() else {
        return Ok(Vec::new());
    };
    let read = rows
        .iter()
        .filter(|(_, read)| *read)
        .map(|(number, _)| *number);
    let mut ranges = ranges_of(read);
    if oldest > 1 {
        ranges.insert(0, (1, oldest - 1));
        // Merge with a range that now touches the new first one.
        if ranges.len() > 1 && ranges[1].0 <= oldest {
            ranges[0].1 = ranges[1].1.max(ranges[0].1);
            ranges.remove(1);
        }
    }
    Ok(ranges)
}

/// Remember ranges to apply after the group's first sync.
pub fn set_pending_read(conn: &Connection, folder_id: i64, ranges: &ReadRanges) -> Result<()> {
    conn.execute(
        "UPDATE nntp_groups SET pending_read = ?2 WHERE folder_id = ?1",
        params![folder_id, format_ranges(ranges)],
    )?;
    Ok(())
}

/// Mark the group's articles in the pending ranges read, once, and forget the
/// ranges. Returns the threads that changed.
pub fn apply_pending_read(conn: &Connection, folder_id: i64) -> Result<HashSet<i64>> {
    let pending: Option<String> = conn.query_row(
        "SELECT pending_read FROM nntp_groups WHERE folder_id = ?1",
        params![folder_id],
        |row| row.get(0),
    )?;
    let mut threads = HashSet::new();
    let Some(pending) = pending.filter(|text| !text.is_empty()) else {
        return Ok(threads);
    };
    let ranges = parse_newsrc_marks(&format!("g: {pending}"))
        .into_iter()
        .next()
        .map(|(_, ranges)| ranges)
        .unwrap_or_default();
    for (first, last) in ranges {
        let mut stmt = conn.prepare(
            "SELECT m.id, m.thread_id FROM nntp_articles a
             JOIN messages m ON m.id = a.message_id
             WHERE a.folder_id = ?1 AND a.article_no BETWEEN ?2 AND ?3 AND m.is_read = 0",
        )?;
        let found: Vec<(i64, i64)> = stmt
            .query_map(params![folder_id, first as i64, last as i64], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<std::result::Result<_, _>>()?;
        for (id, thread) in found {
            conn.execute("UPDATE messages SET is_read = 1 WHERE id = ?1", params![id])?;
            threads.insert(thread);
        }
    }
    for thread in &threads {
        super::threads::recompute(conn, *thread)?;
    }
    conn.execute(
        "UPDATE nntp_groups SET pending_read = NULL WHERE folder_id = ?1",
        params![folder_id],
    )?;
    Ok(threads)
}
