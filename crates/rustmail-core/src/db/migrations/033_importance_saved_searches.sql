-- Importance the sender marked on a received message (0 normal, 1 high,
-- 2 low), read from the Importance / X-Priority headers. Mail synced before
-- this migration stays 0 until its headers are read again.
ALTER TABLE messages ADD COLUMN importance INTEGER NOT NULL DEFAULT 0;

-- Searches the person saved by name, shown in the search box.
CREATE TABLE saved_searches (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL COLLATE NOCASE UNIQUE,
  query TEXT NOT NULL,
  created_at INTEGER NOT NULL
);
