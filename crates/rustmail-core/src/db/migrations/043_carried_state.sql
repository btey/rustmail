-- Pictures kept with a message that was removed, for the row the same message
-- gets when the server moved it. Dropped after a week.
CREATE TABLE carried_images (
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    header TEXT NOT NULL,
    url TEXT NOT NULL,
    stored_at INTEGER NOT NULL,
    mime TEXT NOT NULL,
    bytes BLOB NOT NULL,
    PRIMARY KEY (account_id, header, url)
);
-- What to do for a task once a queued message is delivered, so that it still
-- happens when the app is closed in between.
CREATE TABLE pending_task_sends (
    action_id INTEGER PRIMARY KEY,
    task_id INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    details TEXT NOT NULL
);
CREATE INDEX idx_pending_task_sends_task ON pending_task_sends(task_id);
