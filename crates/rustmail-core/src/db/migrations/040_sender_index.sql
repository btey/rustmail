-- "Has this sender written before?" (the risk lens) without a table scan.
CREATE INDEX idx_messages_from_addr ON messages(from_addr COLLATE NOCASE);
