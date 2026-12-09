-- Read ranges from an imported .newsrc, applied once to the group's articles
-- after its first sync (then cleared), as `1-40,57` text.
ALTER TABLE nntp_groups ADD COLUMN pending_read TEXT;
