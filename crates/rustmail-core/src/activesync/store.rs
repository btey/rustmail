//! What an ActiveSync account keeps in the database: the device identity, the
//! policy key and the synchronization keys (migration 031).

use crate::error::Result;
use rusqlite::{Connection, OptionalExtension, params};

/// The per-account state row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct State {
    pub device_id: String,
    /// `"0"` until the server has provisioned the device.
    pub policy_key: String,
    pub protocol_version: String,
    /// `"0"` before the first `FolderSync`.
    pub folder_sync_key: String,
}

/// One folder of the server's hierarchy (`FolderSync`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderRow {
    pub server_id: String,
    pub parent_id: String,
    pub display_name: String,
    /// The `FolderHierarchy:Type` code: 2 Inbox, 3 Drafts, 4 Deleted items,
    /// 5 Sent items, 6 Outbox, 7 Tasks, 8 Calendar, 9 Contacts, 12 mail
    /// folder, 13 calendar, 14 contacts, 15 tasks, and so on.
    pub folder_type: i64,
    /// The synchronization key of this folder's items (`"0"` before its
    /// first `Sync`).
    pub sync_key: String,
}

/// A new device identity: 32 hexadecimal characters, which every protocol
/// version accepts as `DeviceId`.
pub fn new_device_id() -> String {
    format!("{:032x}", rand::random::<u128>())
}

pub fn state(conn: &Connection, account_id: i64) -> Result<Option<State>> {
    Ok(conn
        .query_row(
            "SELECT device_id, policy_key, protocol_version, folder_sync_key
             FROM activesync_state WHERE account_id = ?1",
            params![account_id],
            |row| {
                Ok(State {
                    device_id: row.get(0)?,
                    policy_key: row.get(1)?,
                    protocol_version: row.get(2)?,
                    folder_sync_key: row.get(3)?,
                })
            },
        )
        .optional()?)
}

/// The state row, created with a new device identity on first use. The
/// identity never changes afterwards: a server counts devices per user.
pub fn ensure_state(conn: &Connection, account_id: i64) -> Result<State> {
    conn.execute(
        "INSERT OR IGNORE INTO activesync_state (account_id, device_id) VALUES (?1, ?2)",
        params![account_id, new_device_id()],
    )?;
    state(conn, account_id)?.ok_or_else(|| crate::error::CoreError::NotFound("account".into()))
}

/// Create the state row of a new account with the device identity that was
/// already registered with the server while the account was checked.
pub fn create_state(
    conn: &Connection,
    account_id: i64,
    device_id: &str,
    policy_key: &str,
    protocol_version: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO activesync_state (account_id, device_id, policy_key, protocol_version)
         VALUES (?1, ?2, ?3, ?4)",
        params![account_id, device_id, policy_key, protocol_version],
    )?;
    Ok(())
}

pub fn save_policy(
    conn: &Connection,
    account_id: i64,
    policy_key: &str,
    protocol_version: &str,
) -> Result<()> {
    conn.execute(
        "UPDATE activesync_state SET policy_key = ?2, protocol_version = ?3 WHERE account_id = ?1",
        params![account_id, policy_key, protocol_version],
    )?;
    Ok(())
}

/// Forget the provisioning (the server asked again, or the account's server
/// changed): a new policy is requested, the folders are read again.
pub fn forget_provisioning(conn: &Connection, account_id: i64) -> Result<()> {
    conn.execute(
        "UPDATE activesync_state SET policy_key = '0', protocol_version = '',
                folder_sync_key = '0' WHERE account_id = ?1",
        params![account_id],
    )?;
    conn.execute(
        "DELETE FROM activesync_folders WHERE account_id = ?1",
        params![account_id],
    )?;
    Ok(())
}

/// Forget the folder list and its key (the server did not know the key):
/// the next `FolderSync` starts from `"0"` and lists everything again.
pub fn forget_folders(conn: &Connection, account_id: i64) -> Result<()> {
    conn.execute(
        "UPDATE activesync_state SET folder_sync_key = '0' WHERE account_id = ?1",
        params![account_id],
    )?;
    conn.execute(
        "DELETE FROM activesync_folders WHERE account_id = ?1",
        params![account_id],
    )?;
    Ok(())
}

pub fn folders(conn: &Connection, account_id: i64) -> Result<Vec<FolderRow>> {
    let mut statement = conn.prepare(
        "SELECT server_id, parent_id, display_name, folder_type, sync_key
         FROM activesync_folders WHERE account_id = ?1 ORDER BY display_name, server_id",
    )?;
    let rows = statement.query_map(params![account_id], |row| {
        Ok(FolderRow {
            server_id: row.get(0)?,
            parent_id: row.get(1)?,
            display_name: row.get(2)?,
            folder_type: row.get(3)?,
            sync_key: row.get(4)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Apply one `FolderSync` answer in one transaction: the folder changes and
/// the new key together, so a crash never leaves a key without its changes.
pub fn apply_folder_sync(
    conn: &mut Connection,
    account_id: i64,
    new_key: &str,
    added_or_updated: &[FolderRow],
    deleted: &[String],
) -> Result<()> {
    let transaction = conn.transaction()?;
    for folder in added_or_updated {
        // A folder keeps its item sync key when only its name or parent
        // changed.
        transaction.execute(
            "INSERT INTO activesync_folders
                 (account_id, server_id, parent_id, display_name, folder_type, sync_key)
             VALUES (?1, ?2, ?3, ?4, ?5, '0')
             ON CONFLICT(account_id, server_id) DO UPDATE SET
                 parent_id = excluded.parent_id,
                 display_name = excluded.display_name,
                 folder_type = excluded.folder_type",
            params![
                account_id,
                folder.server_id,
                folder.parent_id,
                folder.display_name,
                folder.folder_type
            ],
        )?;
    }
    for server_id in deleted {
        transaction.execute(
            "DELETE FROM activesync_folders WHERE account_id = ?1 AND server_id = ?2",
            params![account_id, server_id],
        )?;
    }
    transaction.execute(
        "UPDATE activesync_state SET folder_sync_key = ?2 WHERE account_id = ?1",
        params![account_id, new_key],
    )?;
    transaction.commit()?;
    Ok(())
}

/// Save the item synchronization key of one folder.
pub fn save_folder_key(
    conn: &Connection,
    account_id: i64,
    server_id: &str,
    sync_key: &str,
) -> Result<()> {
    conn.execute(
        "UPDATE activesync_folders SET sync_key = ?3 WHERE account_id = ?1 AND server_id = ?2",
        params![account_id, server_id, sync_key],
    )?;
    Ok(())
}

/// Note how the last connection went: the time on success, the message on
/// failure.
pub fn record_result(conn: &Connection, account_id: i64, error: Option<&str>) -> Result<()> {
    let now = crate::models::now_ms();
    match error {
        None => conn.execute(
            "UPDATE activesync_state SET last_synced_at = ?2, last_error = NULL
             WHERE account_id = ?1",
            params![account_id, now],
        )?,
        Some(message) => conn.execute(
            "UPDATE activesync_state SET last_error = ?2 WHERE account_id = ?1",
            params![account_id, message],
        )?,
    };
    Ok(())
}
