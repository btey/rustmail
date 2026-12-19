-- A message the server no longer has but that the person chose to keep here
-- (account option "Keep messages the server no longer has"). The copy stays in
-- its folder and is shown with a note; it is never sent to the server again.
ALTER TABLE messages ADD COLUMN server_missing INTEGER NOT NULL DEFAULT 0;
