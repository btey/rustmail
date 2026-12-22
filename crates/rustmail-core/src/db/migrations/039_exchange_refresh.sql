-- Earlier versions never refreshed a cached draft after it was edited or sent.
-- 1 queues a repair; 2 defers it until the offline limits are changed.
ALTER TABLE exchange_messages ADD COLUMN refresh_body INTEGER NOT NULL DEFAULT 0;
UPDATE exchange_messages SET refresh_body = 1
WHERE message_id IN (
  SELECT m.id FROM messages m
  JOIN folders f ON f.id = m.folder_id
  WHERE m.is_draft = 1 OR f.role = 'sent'
);
CREATE INDEX idx_exchange_messages_refresh
  ON exchange_messages(account_id, folder_id, graph_id) WHERE refresh_body = 1;
