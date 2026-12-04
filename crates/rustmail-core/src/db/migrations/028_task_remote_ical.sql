-- CalDAV task sync keeps the calendar text the server last held for a task, so
-- the next push is merged into it and keeps what Rustmail does not manage
-- (reminders, location, URL, repeat rules, parent links, other X- lines).
ALTER TABLE tasks ADD COLUMN remote_ical TEXT;
