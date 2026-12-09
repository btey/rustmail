-- A sender's request for a read receipt (Disposition-Notification-To), read
-- from the headers when the body is fetched, and what became of it:
-- 0 not answered, 1 receipt sent. Nothing is ever sent without the person
-- choosing to.
ALTER TABLE messages ADD COLUMN receipt_to TEXT;
ALTER TABLE messages ADD COLUMN receipt_state INTEGER NOT NULL DEFAULT 0;
