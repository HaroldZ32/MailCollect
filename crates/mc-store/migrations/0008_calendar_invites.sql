CREATE TABLE calendar_items (
    id TEXT PRIMARY KEY NOT NULL,
    uid TEXT NOT NULL UNIQUE,
    revision TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    data_json TEXT NOT NULL CHECK(json_valid(data_json))
);
CREATE TABLE calendar_invites (
    id TEXT PRIMARY KEY NOT NULL,
    account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    message_id TEXT NOT NULL,
    organizer TEXT NOT NULL,
    uid TEXT NOT NULL,
    sequence INTEGER NOT NULL CHECK(sequence BETWEEN 0 AND 2147483647),
    view_json TEXT NOT NULL CHECK(json_valid(view_json)),
    data_json TEXT NOT NULL CHECK(json_valid(data_json)),
    UNIQUE(account_id, organizer, uid)
);
CREATE TABLE calendar_invite_sources (
    message_id TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    invite_id TEXT NOT NULL REFERENCES calendar_invites(id) ON DELETE CASCADE,
    PRIMARY KEY(message_id, invite_id)
);
CREATE TABLE calendar_rsvps (
    invite_id TEXT NOT NULL REFERENCES calendar_invites(id) ON DELETE CASCADE,
    request_revision TEXT NOT NULL,
    status TEXT NOT NULL,
    receipt_json TEXT NOT NULL CHECK(json_valid(receipt_json)),
    PRIMARY KEY(invite_id, request_revision, status)
);
CREATE TABLE calendar_reminders_delivered (
    item_id TEXT NOT NULL REFERENCES calendar_items(id) ON DELETE CASCADE,
    reminder_id TEXT NOT NULL,
    reminder_at TEXT NOT NULL,
    PRIMARY KEY(item_id, reminder_id)
);
