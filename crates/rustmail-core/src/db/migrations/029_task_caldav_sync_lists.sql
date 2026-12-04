-- More than one CalDAV task list per mail account: `task_caldav_sync` gets its
-- own id and is unique per (account, collection) instead of per account.
-- Existing rows keep their project, ctag and sync token.
CREATE TABLE task_caldav_sync_new (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  enabled INTEGER NOT NULL DEFAULT 0,
  collection_url TEXT NOT NULL DEFAULT '',
  collection_name TEXT NOT NULL DEFAULT '',
  project_id INTEGER REFERENCES task_projects(id) ON DELETE SET NULL,
  ctag TEXT,
  sync_token TEXT,
  last_synced_at INTEGER,
  last_error TEXT,
  UNIQUE (account_id, collection_url)
);
INSERT INTO task_caldav_sync_new
  (account_id, enabled, collection_url, collection_name, project_id,
   ctag, sync_token, last_synced_at, last_error)
  SELECT account_id, enabled, collection_url, collection_name, project_id,
         ctag, sync_token, last_synced_at, last_error
  FROM task_caldav_sync ORDER BY account_id;
DROP TABLE task_caldav_sync;
ALTER TABLE task_caldav_sync_new RENAME TO task_caldav_sync;
CREATE UNIQUE INDEX idx_task_caldav_sync_project
  ON task_caldav_sync(project_id) WHERE project_id IS NOT NULL;
