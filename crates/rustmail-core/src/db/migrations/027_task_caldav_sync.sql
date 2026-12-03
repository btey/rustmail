-- Optional CalDAV task sync (Phase 11). One row per mail account whose CalDAV
-- connection also syncs one task collection (VTODO) into one task project.
-- The CalDAV connection itself (URL, user name, password slot) lives in the
-- calendar database; this table only holds the task side, because tasks live
-- here. Tasks of the project use `tasks.remote_id` for the resource path and
-- `tasks.etag` for the server's etag; `tasks.sync_state = 'dirty'` is the push
-- queue.
CREATE TABLE task_caldav_sync (
  account_id INTEGER PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
  enabled INTEGER NOT NULL DEFAULT 0,
  collection_url TEXT NOT NULL DEFAULT '',
  collection_name TEXT NOT NULL DEFAULT '',
  project_id INTEGER REFERENCES task_projects(id) ON DELETE SET NULL,
  ctag TEXT,
  sync_token TEXT,
  last_synced_at INTEGER,
  last_error TEXT
);
CREATE UNIQUE INDEX idx_task_caldav_sync_project
  ON task_caldav_sync(project_id) WHERE project_id IS NOT NULL;
