//! The mail folders of an ActiveSync account: the server's folder hierarchy
//! (`FolderSync`, kept by `store`) shown as the account's folders, with the
//! well-known ones (Inbox, Drafts, Deleted Items, Sent Items) given their
//! role. Calendar, contacts, tasks and notes folders are not mail and are left
//! to their own steps.
//!
//! The hierarchy is read-only here: creating, renaming and deleting folders
//! from Rustmail is not offered for these accounts (the permissions say so).

use super::store::{self, FolderRow};
use crate::db::repo;
use crate::error::Result;
use crate::models::roles;
use crate::sync::engine::SyncCtx;
use rusqlite::{Transaction, params};
use std::collections::{HashMap, HashSet};

/// The deepest folder nesting followed; a loop in the server's hierarchy ends
/// here.
const MAX_DEPTH: usize = 64;

/// A mail folder of the account, as stored here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailFolder {
    pub server_id: String,
    pub folder_id: i64,
    pub role: Option<&'static str>,
    /// The `FolderHierarchy:Type` code.
    pub folder_type: i64,
    pub name: String,
    /// The item synchronization key (`"0"` before the first `Sync`).
    pub sync_key: String,
}

/// `FolderHierarchy:Type` values that hold mail: 1 generic user folder,
/// 2 Inbox, 3 Drafts, 4 Deleted Items, 5 Sent Items, 6 Outbox, 12 user mail
/// folder.
pub fn is_mail_type(folder_type: i64) -> bool {
    matches!(folder_type, 1..=6 | 12)
}

fn role_for(folder_type: i64, name: &str) -> Option<&'static str> {
    match folder_type {
        2 => Some(roles::INBOX),
        3 => Some(roles::DRAFTS),
        4 => Some(roles::TRASH),
        5 => Some(roles::SENT),
        1 | 12 => {
            // The protocol has no code for Junk or Archive; servers name them.
            match name.trim().to_ascii_lowercase().as_str() {
                "junk" | "junk e-mail" | "junk email" | "spam" | "bulk mail" => Some(roles::SPAM),
                "archive" | "archives" => Some(roles::ARCHIVE),
                _ => None,
            }
        }
        _ => None,
    }
}

fn sanitize_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|ch| {
            if ch == '/' || ch.is_control() {
                '-'
            } else {
                ch
            }
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "Folder".to_owned()
    } else {
        trimmed.chars().take(255).collect()
    }
}

/// The local path of each mail folder: its ancestors' names joined with `/`,
/// unique within the account.
fn paths(rows: &[FolderRow]) -> HashMap<String, String> {
    let by_id: HashMap<&str, &FolderRow> = rows
        .iter()
        .map(|row| (row.server_id.as_str(), row))
        .collect();
    let mut out: HashMap<String, String> = HashMap::new();
    let mut used: HashSet<String> = HashSet::new();
    let mut ordered: Vec<&FolderRow> = rows
        .iter()
        .filter(|r| is_mail_type(r.folder_type))
        .collect();
    // A stable order makes the "(n)" suffix of duplicate names repeatable.
    ordered.sort_by(|a, b| a.server_id.cmp(&b.server_id));
    for row in ordered {
        let mut parts = vec![sanitize_name(&row.display_name)];
        let mut parent = row.parent_id.as_str();
        let mut depth = 0;
        while parent != "0" && !parent.is_empty() && depth < MAX_DEPTH {
            let Some(next) = by_id.get(parent) else {
                break;
            };
            parts.push(sanitize_name(&next.display_name));
            parent = next.parent_id.as_str();
            depth += 1;
        }
        parts.reverse();
        let mut path = parts.join("/");
        if !used.insert(path.clone()) {
            path = format!("{path} ({})", row.server_id);
            used.insert(path.clone());
        }
        out.insert(row.server_id.clone(), path);
    }
    out
}

/// Show the stored hierarchy as the account's folders and return its mail
/// folders. A folder the server no longer lists goes with its cached
/// messages; an empty hierarchy never removes anything.
pub async fn map_folders(ctx: &SyncCtx, account_id: i64) -> Result<Vec<MailFolder>> {
    let rows = ctx
        .db
        .read(move |conn| store::folders(conn, account_id))
        .await?;
    ctx.db
        .write(move |conn| {
            let tx = conn.transaction()?;
            let out = map_in(&tx, account_id, &rows)?;
            tx.commit()?;
            Ok(out)
        })
        .await
}

fn map_in(tx: &Transaction<'_>, account_id: i64, rows: &[FolderRow]) -> Result<Vec<MailFolder>> {
    let paths = paths(rows);
    // The mailbox owner cannot change the hierarchy from here.
    let permissions = repo::folders::FolderPermissions {
        can_create_children: false,
        can_rename: false,
        can_delete: false,
    };
    let mut out = Vec::new();
    for row in rows.iter().filter(|r| is_mail_type(r.folder_type)) {
        let Some(path) = paths.get(&row.server_id) else {
            continue;
        };
        let role = role_for(row.folder_type, &row.display_name);
        // A folder renamed on the server keeps its local folder and messages.
        let existing: Option<i64> = tx
            .query_row(
                "SELECT folder_id FROM activesync_folder_map WHERE account_id = ?1 AND server_id = ?2",
                params![account_id, row.server_id],
                |r| r.get(0),
            )
            .ok();
        if let Some(local) = existing {
            let taken: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM folders WHERE account_id = ?1 AND imap_name = ?2 AND id <> ?3)",
                params![account_id, path, local],
                |r| r.get(0),
            )?;
            if !taken {
                tx.execute(
                    "UPDATE folders SET imap_name = ?2 WHERE id = ?1",
                    params![local, path],
                )?;
            }
        }
        let folder_id = repo::folders::upsert_discovered(
            tx,
            account_id,
            path,
            Some("/"),
            role,
            true,
            permissions,
        )?;
        tx.execute(
            "INSERT INTO activesync_folder_map (account_id, server_id, folder_id) VALUES (?1, ?2, ?3)
             ON CONFLICT(account_id, server_id) DO UPDATE SET folder_id = excluded.folder_id",
            params![account_id, row.server_id, folder_id],
        )?;
        out.push(MailFolder {
            server_id: row.server_id.clone(),
            folder_id,
            role,
            folder_type: row.folder_type,
            name: path.clone(),
            sync_key: row.sync_key.clone(),
        });
    }
    if !out.is_empty() {
        remove_vanished(tx, account_id, &out)?;
    }
    Ok(out)
}

fn remove_vanished(tx: &Transaction<'_>, account_id: i64, current: &[MailFolder]) -> Result<()> {
    let known: HashSet<&str> = current.iter().map(|f| f.server_id.as_str()).collect();
    let stored = {
        let mut stmt = tx.prepare(
            "SELECT server_id, folder_id FROM activesync_folder_map WHERE account_id = ?1",
        )?;
        stmt.query_map(params![account_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (server_id, folder_id) in stored {
        if known.contains(server_id.as_str()) {
            continue;
        }
        let threads = {
            let mut stmt = tx.prepare(
                "SELECT DISTINCT thread_id FROM messages
                 WHERE folder_id = ?1 AND thread_id IS NOT NULL",
            )?;
            stmt.query_map(params![folder_id], |row| row.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        tx.execute(
            "DELETE FROM messages WHERE folder_id = ?1",
            params![folder_id],
        )?;
        tx.execute(
            "DELETE FROM activesync_folder_map WHERE account_id = ?1 AND server_id = ?2",
            params![account_id, server_id],
        )?;
        tx.execute("DELETE FROM folders WHERE id = ?1", params![folder_id])?;
        for thread in threads {
            repo::threads::recompute(tx, thread)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, parent: &str, name: &str, kind: i64) -> FolderRow {
        FolderRow {
            server_id: id.into(),
            parent_id: parent.into(),
            display_name: name.into(),
            folder_type: kind,
            sync_key: "0".into(),
        }
    }

    #[test]
    fn only_mail_folders_are_listed_and_nested_ones_get_a_path() {
        let rows = vec![
            row("5", "0", "Inbox", 2),
            row("9", "0", "Calendar", 8),
            row("11", "5", "Projects", 12),
            row("12", "11", "2026/Q1", 12),
            row("13", "0", "Contacts", 9),
        ];
        let paths = paths(&rows);
        assert_eq!(paths.len(), 3);
        assert_eq!(paths["5"], "Inbox");
        assert_eq!(paths["11"], "Inbox/Projects");
        assert_eq!(paths["12"], "Inbox/Projects/2026-Q1");
    }

    #[test]
    fn duplicate_names_and_loops_do_not_collide_or_hang() {
        let rows = vec![
            row("1", "0", "Same", 12),
            row("2", "0", "Same", 12),
            row("3", "4", "Loop A", 12),
            row("4", "3", "Loop B", 12),
        ];
        let paths = paths(&rows);
        assert_eq!(paths.len(), 4);
        let unique: HashSet<_> = paths.values().collect();
        assert_eq!(unique.len(), 4);
    }

    #[test]
    fn roles_follow_the_type_and_junk_and_archive_follow_the_name() {
        assert_eq!(role_for(2, "Inbox"), Some(roles::INBOX));
        assert_eq!(role_for(3, "Entwürfe"), Some(roles::DRAFTS));
        assert_eq!(role_for(4, "x"), Some(roles::TRASH));
        assert_eq!(role_for(5, "x"), Some(roles::SENT));
        assert_eq!(role_for(12, "Junk E-mail"), Some(roles::SPAM));
        assert_eq!(role_for(12, "Archive"), Some(roles::ARCHIVE));
        assert_eq!(role_for(12, "Projects"), None);
        assert_eq!(role_for(6, "Outbox"), None);
    }
}
