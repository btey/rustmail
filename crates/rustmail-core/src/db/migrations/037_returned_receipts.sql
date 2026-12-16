-- Read receipts (RFC 8098) that came back for mail the user sent, by the
-- Message-ID of the message they report on and the recipient they report for.
-- They live apart from the receipt messages, so deleting a receipt keeps what
-- it said, and one that arrives before the sent message has synced waits here
-- for it. The primary key starts with the account, so deleting an account
-- finds its rows without a scan.
CREATE TABLE returned_receipts (
  account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  original_message_id TEXT NOT NULL,
  recipient TEXT NOT NULL COLLATE NOCASE,
  disposition TEXT NOT NULL
    CHECK (disposition IN ('displayed', 'deleted', 'dispatched', 'processed')),
  reported_at INTEGER NOT NULL,
  PRIMARY KEY (account_id, original_message_id, recipient)
) WITHOUT ROWID;
