-- Exchange ActiveSync accounts (Phase 13). One state row per account: the
-- device identity the server knows this installation by (it never changes),
-- the policy key granted by provisioning ('0' = not provisioned), the protocol
-- version in use and the FolderSync key. `activesync_folders` holds the
-- server's folder hierarchy with each folder's own item sync key.
CREATE TABLE activesync_state (
  account_id INTEGER PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
  device_id TEXT NOT NULL,
  policy_key TEXT NOT NULL DEFAULT '0',
  protocol_version TEXT NOT NULL DEFAULT '',
  folder_sync_key TEXT NOT NULL DEFAULT '0',
  last_synced_at INTEGER,
  last_error TEXT
);

CREATE TABLE activesync_folders (
  account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  server_id TEXT NOT NULL,
  parent_id TEXT NOT NULL DEFAULT '0',
  display_name TEXT NOT NULL,
  folder_type INTEGER NOT NULL,
  sync_key TEXT NOT NULL DEFAULT '0',
  PRIMARY KEY (account_id, server_id)
);
