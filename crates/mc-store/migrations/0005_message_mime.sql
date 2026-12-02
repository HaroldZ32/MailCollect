-- Original RFC 5322 bytes are private message data, never sync-log payloads.
CREATE TABLE message_mime (
    message_id TEXT PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
    content BLOB NOT NULL CHECK (length(content) > 0)
) STRICT;
