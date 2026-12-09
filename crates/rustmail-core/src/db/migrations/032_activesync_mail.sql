-- ActiveSync mail (Phase 13, rounds 3 to 5). `activesync_folder_map` links a
-- server folder to the local folder it is shown as. `activesync_messages`
-- links a server item (`ServerId`, "<folder>:<item>") to the cached local
-- message and the local folder it was last seen in.
CREATE TABLE activesync_folder_map (
  account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  server_id TEXT NOT NULL,
  folder_id INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
  PRIMARY KEY (account_id, server_id)
) WITHOUT ROWID;
CREATE INDEX idx_activesync_folder_map_folder ON activesync_folder_map(folder_id);

CREATE TABLE activesync_messages (
  account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  server_id TEXT NOT NULL,
  message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
  folder_id INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
  PRIMARY KEY (account_id, server_id)
) WITHOUT ROWID;
CREATE INDEX idx_activesync_messages_message ON activesync_messages(message_id);
