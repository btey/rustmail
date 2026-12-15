-- Deleting a message, folder, label or thread makes SQLite look for rows that
-- point at it (`ON DELETE SET NULL` / `CASCADE`). Without an index on the
-- pointing column that is a scan of the whole table for every deleted row:
-- removing 10,000 of 30,000 POP3 messages took 15 s and takes 0.14 s with the
-- index. The partial indexes skip the rows that point at nothing.
CREATE INDEX IF NOT EXISTS idx_pop3_seen_message ON pop3_seen(message_id) WHERE message_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_pending_actions_message ON pending_actions(message_id) WHERE message_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_exchange_messages_folder ON exchange_messages(folder_id);
CREATE INDEX IF NOT EXISTS idx_activesync_messages_folder ON activesync_messages(folder_id);
CREATE INDEX IF NOT EXISTS idx_gmail_labels_folder ON gmail_labels(folder_id) WHERE folder_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_notification_outbox_thread ON notification_outbox(thread_id) WHERE thread_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_tasks_context ON tasks(context_id) WHERE context_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_local_kept_labels_label ON local_kept_labels(label_id);
