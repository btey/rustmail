-- The signing and encryption choices made in the composer for one draft.
-- NULL: the account's settings decide.
ALTER TABLE drafts_meta ADD COLUMN security TEXT;
