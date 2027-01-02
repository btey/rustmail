-- "Ignore conversation": NULL for a conversation that is not ignored, else the
-- highest message id already dealt with, so that only later arrivals are
-- marked read.
ALTER TABLE threads ADD COLUMN ignored_upto INTEGER;
