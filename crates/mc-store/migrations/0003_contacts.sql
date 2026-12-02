CREATE TABLE contacts (
  id       TEXT PRIMARY KEY NOT NULL,
  name     TEXT NOT NULL CHECK (length(name) > 0),
  name_key TEXT NOT NULL
);
CREATE INDEX contacts_by_name ON contacts (name_key, id);

CREATE TABLE contact_emails (
  contact_id TEXT NOT NULL REFERENCES contacts(id) ON DELETE CASCADE,
  email      TEXT NOT NULL CHECK (length(email) > 0),
  email_key  TEXT NOT NULL,
  position   INTEGER NOT NULL,
  PRIMARY KEY (contact_id, email_key),
  UNIQUE (contact_id, position)
);

CREATE TABLE contact_groups (
  id       TEXT PRIMARY KEY NOT NULL,
  name     TEXT NOT NULL CHECK (length(name) > 0),
  name_key TEXT NOT NULL
);
CREATE INDEX contact_groups_by_name ON contact_groups (name_key, id);

CREATE TABLE contact_group_members (
  group_id   TEXT NOT NULL REFERENCES contact_groups(id) ON DELETE CASCADE,
  contact_id TEXT NOT NULL REFERENCES contacts(id) ON DELETE CASCADE,
  position   INTEGER NOT NULL,
  PRIMARY KEY (group_id, contact_id),
  UNIQUE (group_id, position)
);
CREATE INDEX contact_groups_by_member ON contact_group_members (contact_id, group_id);
