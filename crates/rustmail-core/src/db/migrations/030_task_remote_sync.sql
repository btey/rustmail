-- Optional task sync with Microsoft To Do (Microsoft Graph) and Google Tasks.
-- One row per (mail account, remote task list); each list fills one project.
-- `tasks.remote_id` holds the list's task id and `tasks.etag` its etag;
-- `tasks.sync_state = 'dirty'` is the push queue, as for the CalDAV task sync.
CREATE TABLE task_remote_sync (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  provider TEXT NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 0,
  list_id TEXT NOT NULL DEFAULT '',
  list_name TEXT NOT NULL DEFAULT '',
  project_id INTEGER REFERENCES task_projects(id) ON DELETE SET NULL,
  delta_token TEXT,
  last_synced_at INTEGER,
  last_error TEXT,
  UNIQUE (account_id, list_id)
);
CREATE UNIQUE INDEX idx_task_remote_sync_project
  ON task_remote_sync(project_id) WHERE project_id IS NOT NULL;
