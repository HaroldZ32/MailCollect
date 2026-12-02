CREATE TABLE junk_overrides (
    message_id TEXT PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
    is_junk INTEGER NOT NULL CHECK (is_junk IN (0, 1))
) STRICT;

CREATE TABLE blocked_senders (
    account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    email TEXT NOT NULL,
    PRIMARY KEY (account_id, email)
) STRICT;

CREATE TABLE junk_rules (
    rule_id TEXT PRIMARY KEY REFERENCES rules(id) ON DELETE CASCADE
) STRICT;

CREATE TABLE junk_pending (
    message_id TEXT PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
    next_attempt INTEGER NOT NULL DEFAULT 0,
    verify_source INTEGER NOT NULL DEFAULT 0 CHECK (verify_source IN (0, 1))
) STRICT;

CREATE INDEX junk_pending_due ON junk_pending(next_attempt, message_id);

CREATE TABLE junk_move_attempts (
    message_id TEXT PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE
) STRICT;
