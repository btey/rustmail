-- What answering or forwarding a message needs and the message row lacks.
CREATE TABLE message_reply_to (
    message_id INTEGER PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
    addresses_json TEXT NOT NULL
);
-- Pictures downloaded while the user allowed remote images, kept with the
-- message so a reply or forward can carry them.
CREATE TABLE remote_images (
    message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    url TEXT NOT NULL,
    mime TEXT NOT NULL,
    bytes BLOB NOT NULL,
    PRIMARY KEY (message_id, url)
);
