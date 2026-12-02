-- MailCollect (Rust) initial schema — migration 0001.
--
-- This schema is NEW and deliberately incompatible with the legacy TypeScript
-- store (`packages/core/src/store/schema*.sql`). The old `.data/` directory is
-- never opened, migrated or deleted (C4); `db.rs` additionally refuses a file
-- that still carries legacy-only tables.
--
-- Conventions (every table follows them):
--   * ids are UUIDv4 text; only `change_log.seq` is an integer sequence;
--   * timestamps are RFC 3339 UTC strings (`2026-11-12T02:17:31.551Z`), never
--     server-local time — presentation converts to the profile timezone;
--   * booleans are INTEGER 0/1 with a CHECK so a stray value cannot pass;
--   * structured values are JSON text guarded by `json_valid`;
--   * `user_id` exists where the entity is user-scoped so multi-user sync
--     remains possible; the v1 build writes the single value 'local'.

-- Per-install markers: the sync device id (part of every change_log row) and a
-- format marker that distinguishes this store from the legacy one.
CREATE TABLE meta (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

INSERT INTO meta (key, value) VALUES
  ('device_id', lower(hex(randomblob(16)))),
  ('store_format', 'rust-1');

-- The single local profile (name, aliases, addresses, IANA timezone).
CREATE TABLE profile (
  id           TEXT PRIMARY KEY,
  display_name TEXT NOT NULL,
  aliases_json TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(aliases_json)),
  emails_json  TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(emails_json)),
  timezone     TEXT NOT NULL,
  created_at   TEXT NOT NULL,
  updated_at   TEXT NOT NULL
);

-- Mail accounts. Credentials are AES-256-GCM ciphertext (base64) produced by
-- `crypto.rs`; plaintext secrets never reach this table.
CREATE TABLE accounts (
  id                 TEXT PRIMARY KEY,
  user_id            TEXT NOT NULL DEFAULT 'local',
  provider           TEXT NOT NULL CHECK (provider IN ('imap', 'pop3', 'graph', 'ews')),
  label              TEXT NOT NULL,
  email              TEXT NOT NULL,
  display_name       TEXT,
  config_json        TEXT NOT NULL CHECK (json_valid(config_json)),
  secret_cipher      TEXT,
  smtp_secret_cipher TEXT,
  enabled            INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
  last_sync_at       TEXT,
  created_at         TEXT NOT NULL,
  updated_at         TEXT NOT NULL,
  UNIQUE (provider, email)
);

-- Server folders with Thunderbird special-use roles (M2 folder management).
CREATE TABLE folders (
  id             TEXT PRIMARY KEY,
  account_id     TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  path           TEXT NOT NULL,
  name           TEXT NOT NULL,
  role           TEXT NOT NULL DEFAULT 'none'
                   CHECK (role IN ('inbox', 'sent', 'drafts', 'trash', 'junk',
                                   'archive', 'templates', 'outbox', 'none')),
  unread_count   INTEGER NOT NULL DEFAULT 0,
  total_count    INTEGER NOT NULL DEFAULT 0,
  is_favorite    INTEGER NOT NULL DEFAULT 0 CHECK (is_favorite IN (0, 1)),
  search_enabled INTEGER NOT NULL DEFAULT 1 CHECK (search_enabled IN (0, 1)),
  uidvalidity    INTEGER,
  last_sync_at   TEXT,
  sort_order     INTEGER NOT NULL DEFAULT 0,
  created_at     TEXT NOT NULL,
  updated_at     TEXT NOT NULL,
  UNIQUE (account_id, path)
);

-- Conversation threads (References/In-Reply-To assembly).
CREATE TABLE threads (
  id              TEXT PRIMARY KEY,
  account_id      TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  root_message_id TEXT,
  subject         TEXT NOT NULL DEFAULT '',
  message_count   INTEGER NOT NULL DEFAULT 0,
  unread_count    INTEGER NOT NULL DEFAULT 0,
  last_message_at TEXT,
  ignored         INTEGER NOT NULL DEFAULT 0 CHECK (ignored IN (0, 1)),
  created_at      TEXT NOT NULL,
  updated_at      TEXT NOT NULL
);

-- Cached messages. `remote_key` is the canonical per-account dedupe key:
--   IMAP  -> 'imap:<folder path>:<uidvalidity>:<uid>'
--   POP3  -> 'pop3:<uidl>'
--   Graph -> 'graph:<immutable id>'
--   EWS   -> 'ews:<item id>'
-- Repeated synchronisation therefore cannot insert a duplicate row.
CREATE TABLE messages (
  id                TEXT PRIMARY KEY,
  account_id        TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  folder_id         TEXT REFERENCES folders(id) ON DELETE CASCADE,
  thread_id         TEXT REFERENCES threads(id) ON DELETE SET NULL,
  remote_key        TEXT NOT NULL,
  uid               TEXT,
  uidvalidity       INTEGER,
  pop3_uidl         TEXT,
  provider_ref_json TEXT CHECK (provider_ref_json IS NULL OR json_valid(provider_ref_json)),
  message_id        TEXT NOT NULL DEFAULT '',
  in_reply_to       TEXT,
  references_json   TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(references_json)),
  from_name         TEXT,
  from_email        TEXT NOT NULL DEFAULT '',
  to_json           TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(to_json)),
  cc_json           TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(cc_json)),
  bcc_json          TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(bcc_json)),
  reply_to_json     TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(reply_to_json)),
  subject           TEXT NOT NULL DEFAULT '',
  snippet           TEXT,
  body_text         TEXT NOT NULL DEFAULT '',
  body_html         TEXT,
  keywords_json     TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(keywords_json)),
  has_attachments   INTEGER NOT NULL DEFAULT 0 CHECK (has_attachments IN (0, 1)),
  is_read           INTEGER NOT NULL DEFAULT 0 CHECK (is_read IN (0, 1)),
  is_starred        INTEGER NOT NULL DEFAULT 0 CHECK (is_starred IN (0, 1)),
  is_junk           INTEGER NOT NULL DEFAULT 0 CHECK (is_junk IN (0, 1)),
  is_draft          INTEGER NOT NULL DEFAULT 0 CHECK (is_draft IN (0, 1)),
  is_answered       INTEGER NOT NULL DEFAULT 0 CHECK (is_answered IN (0, 1)),
  is_forwarded      INTEGER NOT NULL DEFAULT 0 CHECK (is_forwarded IN (0, 1)),
  size_bytes        INTEGER,
  headers_json      TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(headers_json)),
  sent_at           TEXT NOT NULL,
  -- 1 when the RFC 5322 Date header was missing/invalid and `sent_at` was
  -- taken from `received_at` (C3 §一 requires the fallback to be marked).
  -- Persisted for the pipeline/rules; the frozen Message wire DTO has no such
  -- field, so it is deliberately not exposed over HTTP.
  sent_at_fallback  INTEGER NOT NULL DEFAULT 0 CHECK (sent_at_fallback IN (0, 1)),
  received_at       TEXT,
  extracted_at      TEXT,
  extraction_note   TEXT,
  created_at        TEXT NOT NULL,
  updated_at        TEXT NOT NULL,
  UNIQUE (account_id, remote_key)
);

CREATE INDEX idx_messages_folder  ON messages (folder_id, sent_at DESC, id DESC);
CREATE INDEX idx_messages_sent    ON messages (sent_at DESC);
CREATE INDEX idx_messages_thread  ON messages (thread_id);
CREATE INDEX idx_messages_rfc     ON messages (message_id);
CREATE INDEX idx_messages_account ON messages (account_id, is_read);

-- Attachment metadata; `data` holds the bytes once fetched (never executed).
CREATE TABLE attachments (
  id          TEXT PRIMARY KEY,
  message_id  TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
  part_id     TEXT,
  filename    TEXT NOT NULL DEFAULT '',
  mime_type   TEXT NOT NULL DEFAULT 'application/octet-stream',
  size_bytes  INTEGER NOT NULL DEFAULT 0,
  content_id  TEXT,
  disposition TEXT NOT NULL DEFAULT 'attachment'
                CHECK (disposition IN ('inline', 'attachment')),
  is_inline   INTEGER NOT NULL DEFAULT 0 CHECK (is_inline IN (0, 1)),
  sha256      TEXT,
  data        BLOB,
  created_at  TEXT NOT NULL
);

CREATE INDEX idx_attachments_message ON attachments (message_id);

-- Local drafts: one JSON snapshot per draft, overwritten on autosave.
CREATE TABLE drafts (
  id           TEXT PRIMARY KEY,
  account_id   TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  message_json TEXT NOT NULL CHECK (json_valid(message_json)),
  saved_at     TEXT NOT NULL,
  created_at   TEXT NOT NULL
);

CREATE INDEX idx_drafts_account ON drafts (account_id, saved_at DESC);

-- Offline send queue: queued -> sending -> sent | failed -> (backoff) -> queued.
CREATE TABLE outbox (
  id              TEXT PRIMARY KEY,
  account_id      TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  message_json    TEXT NOT NULL CHECK (json_valid(message_json)),
  status          TEXT NOT NULL DEFAULT 'queued'
                    CHECK (status IN ('queued', 'sending', 'failed', 'sent')),
  attempts        INTEGER NOT NULL DEFAULT 0,
  next_attempt_at TEXT,
  last_error      TEXT,
  created_at      TEXT NOT NULL,
  updated_at      TEXT NOT NULL,
  sent_at         TEXT
);

CREATE INDEX idx_outbox_due ON outbox (status, next_attempt_at, created_at);

-- Classification buckets. "Unclassified" is a computed state, never a row.
CREATE TABLE categories (
  id         TEXT PRIMARY KEY,
  name       TEXT NOT NULL UNIQUE,
  enter_todo INTEGER NOT NULL DEFAULT 0 CHECK (enter_todo IN (0, 1)),
  broadcast  INTEGER NOT NULL DEFAULT 0 CHECK (broadcast IN (0, 1)),
  sort_order INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

-- Rules: exactly one category, condition tree as versioned AST JSON.
CREATE TABLE rules (
  id          TEXT PRIMARY KEY,
  name        TEXT NOT NULL,
  category_id TEXT NOT NULL REFERENCES categories(id) ON DELETE CASCADE,
  tree_json   TEXT NOT NULL CHECK (json_valid(tree_json)),
  enabled     INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
  order_index INTEGER NOT NULL DEFAULT 0,
  created_at  TEXT NOT NULL,
  updated_at  TEXT NOT NULL
);

CREATE INDEX idx_rules_order    ON rules (order_index, created_at);
CREATE INDEX idx_rules_category ON rules (category_id);

-- User labels (Thunderbird tags) and their many-to-many link.
CREATE TABLE tags (
  id         TEXT PRIMARY KEY,
  name       TEXT NOT NULL UNIQUE,
  color      TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE TABLE mail_tags (
  message_id TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
  tag_id     TEXT NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
  created_at TEXT NOT NULL,
  PRIMARY KEY (message_id, tag_id)
);

CREATE INDEX idx_mail_tags_tag ON mail_tags (tag_id);

-- Classification results (a message may carry several categories: rules never
-- short-circuit). `rule_id` intentionally has NO foreign key: results are
-- derived data recomputed in the background, and a rule deleted mid-recompute
-- must not surface as SQLITE_CONSTRAINT (the category/rule rows cascade away
-- through the two real foreign keys).
CREATE TABLE mail_categories (
  message_id  TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
  category_id TEXT NOT NULL REFERENCES categories(id) ON DELETE CASCADE,
  rule_id     TEXT,
  created_at  TEXT NOT NULL,
  PRIMARY KEY (message_id, category_id)
);

CREATE INDEX idx_mail_categories_category ON mail_categories (category_id, message_id);

-- Extracted tasks (todos). Dates come from the deterministic time resolver,
-- never from the model. `origin` stores the source message's `BroadcastKind`
-- verbatim (`personal`/`broadcast`/`uncertain`) because the frozen `Task.origin`
-- IS that enum and `GET /api/tasks?includeBroadcast=false` filters on
-- `origin = 'broadcast'`; a separate "where it came from" value would make the
-- DB unable to serve the wire contract. Writers should pass the source message's
-- verdict explicitly; an insert that has no verdict falls back to `uncertain`
-- rather than inventing a side.
CREATE TABLE todos (
  id                TEXT PRIMARY KEY,
  user_id           TEXT NOT NULL DEFAULT 'local',
  title             TEXT NOT NULL,
  detail            TEXT,
  owner             TEXT NOT NULL CHECK (owner IN ('me', 'other', 'unassigned', 'everyone')),
  owner_name        TEXT,
  kind              TEXT NOT NULL CHECK (kind IN ('action', 'deadline', 'window')),
  status            TEXT NOT NULL DEFAULT 'candidate'
                      CHECK (status IN ('candidate', 'confirmed', 'dismissed', 'done')),
  origin            TEXT NOT NULL DEFAULT 'uncertain'
                      CHECK (origin IN ('personal', 'broadcast', 'uncertain')),
  confidence        REAL NOT NULL DEFAULT 0,
  evidence_quote    TEXT NOT NULL,
  evidence_verified INTEGER NOT NULL DEFAULT 0 CHECK (evidence_verified IN (0, 1)),
  source_message_id TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
  thread_id         TEXT REFERENCES threads(id) ON DELETE SET NULL,
  time_phrase       TEXT,
  due_at            TEXT,
  -- Wire `TaskTime.windowStart`; C3 names the task-scope field `task.start_at`.
  start_at          TEXT,
  window_end        TEXT,
  timezone          TEXT,
  time_confidence   REAL,
  created_at        TEXT NOT NULL,
  updated_at        TEXT NOT NULL,
  UNIQUE (source_message_id, title)
);

CREATE INDEX idx_todos_status ON todos (status, due_at);
CREATE INDEX idx_todos_due    ON todos (due_at);
CREATE INDEX idx_todos_start  ON todos (start_at);

-- Key/value application settings (onboarding state, LLM providers, notification
-- preferences, remote-content allowlist ...). Values are JSON.
CREATE TABLE settings (
  key        TEXT PRIMARY KEY,
  value_json TEXT NOT NULL CHECK (json_valid(value_json)),
  updated_at TEXT NOT NULL
);

-- Incremental-sync cursors: IMAP UIDVALIDITY+UID, POP3 UIDL set, Graph deltaLink.
CREATE TABLE sync_cursors (
  account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  resource   TEXT NOT NULL,
  value_json TEXT NOT NULL CHECK (json_valid(value_json)),
  updated_at TEXT NOT NULL,
  PRIMARY KEY (account_id, resource)
);

-- Seed-rule markers: a deleted seed must not be replayed on the next boot.
CREATE TABLE seed_markers (
  key        TEXT PRIMARY KEY,
  created_at TEXT NOT NULL
);

-- Semantic-leaf result cache. The key already contains message id, normalised
-- expression, prompt version and provider/model, so any change invalidates by
-- construction; failures are never cached.
CREATE TABLE semantic_cache (
  cache_key    TEXT PRIMARY KEY,
  match_result INTEGER NOT NULL CHECK (match_result IN (0, 1)),
  created_at   TEXT NOT NULL
);

-- Append-only change log: the reserved cloud-sync seam (R7). One row per write,
-- written in the SAME transaction as the write so a rolled-back write can never
-- leave a row (and a committed write can never be missing one).
-- `rev` is stored as an INTEGER (monotonic per (entity, entity_id), assigned by
-- `change_log::append`). API_CONTRACT §6.6 types the wire field as `string`, so
-- the route layer renders it as its decimal string; the value is unchanged.
CREATE TABLE change_log (
  seq       INTEGER PRIMARY KEY AUTOINCREMENT,
  entity    TEXT NOT NULL,
  entity_id TEXT NOT NULL,
  rev       INTEGER NOT NULL,
  device_id TEXT NOT NULL,
  op        TEXT NOT NULL CHECK (op IN ('insert', 'update', 'delete')),
  payload   TEXT NOT NULL CHECK (json_valid(payload)),
  ts        TEXT NOT NULL
);

CREATE INDEX idx_change_log_entity ON change_log (entity, entity_id, rev);

-- Local full-text index (AC-M1-11, AC-M2-07).
--
-- The `trigram` tokenizer is chosen because SQLite has no CJK word segmenter:
-- it makes substring matching work for Chinese and English alike. FTS5 needs
-- query terms of at least 3 characters, so `search.rs` must fall back to LIKE
-- for shorter terms, and must quote user input — an address such as
-- `alice@example.com` is FTS5 syntax unless wrapped in double quotes. The table
-- duplicates the indexed text, so FTS rows are kept in step by triggers below.
-- Queries should still join `messages_fts` back to `messages` on rowid, so a
-- stale index row can never surface a message that no longer exists.
CREATE VIRTUAL TABLE messages_fts USING fts5(
  subject,
  from_name,
  from_email,
  recipients,
  body_text,
  tokenize = 'trigram'
);

CREATE TRIGGER messages_fts_ai AFTER INSERT ON messages BEGIN
  INSERT INTO messages_fts (rowid, subject, from_name, from_email, recipients, body_text)
  VALUES (new.rowid, new.subject, COALESCE(new.from_name, ''), new.from_email,
          new.to_json || ' ' || new.cc_json, new.body_text);
END;

-- Only the indexed columns: flipping is_read must not reindex the whole body.
CREATE TRIGGER messages_fts_au AFTER UPDATE OF
  subject, from_name, from_email, to_json, cc_json, body_text ON messages
BEGIN
  DELETE FROM messages_fts WHERE rowid = old.rowid;
  INSERT INTO messages_fts (rowid, subject, from_name, from_email, recipients, body_text)
  VALUES (new.rowid, new.subject, COALESCE(new.from_name, ''), new.from_email,
          new.to_json || ' ' || new.cc_json, new.body_text);
END;

CREATE TRIGGER messages_fts_ad AFTER DELETE ON messages BEGIN
  DELETE FROM messages_fts WHERE rowid = old.rowid;
END;
