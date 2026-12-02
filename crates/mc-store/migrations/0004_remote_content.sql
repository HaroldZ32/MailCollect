CREATE TABLE remote_content_exceptions (
    id TEXT PRIMARY KEY,
    scope TEXT NOT NULL CHECK (scope IN ('message', 'site', 'sender')),
    account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    message_id TEXT REFERENCES messages(id) ON DELETE CASCADE,
    key TEXT NOT NULL CHECK (key <> ''),
    action TEXT NOT NULL CHECK (action IN ('block', 'allow')),
    UNIQUE (scope, account_id, key),
    CHECK ((scope = 'message' AND message_id IS NOT NULL AND message_id = key)
        OR (scope <> 'message' AND message_id IS NULL))
);
CREATE INDEX remote_content_message ON remote_content_exceptions(message_id)
    WHERE message_id IS NOT NULL;
