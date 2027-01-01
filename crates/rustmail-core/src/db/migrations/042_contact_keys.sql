-- Keys that validly signed mail from an address, to notice when one changes.
CREATE TABLE contact_keys (
    address TEXT NOT NULL COLLATE NOCASE,
    system TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    first_seen INTEGER NOT NULL,
    last_seen INTEGER NOT NULL,
    PRIMARY KEY (address, system, fingerprint)
);
