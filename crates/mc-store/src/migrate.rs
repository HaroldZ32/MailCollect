//! Embedded schema migrations applied at startup.
//!
//! The SQL lives in `crates/mc-store/migrations/` and is embedded with
//! `include_str!`, so a released binary migrates without shipping loose files
//! (C1: release builds must run offline). `rusqlite_migration` owns the
//! `PRAGMA user_version` bookkeeping and applies each version atomically.
//!
//! This store is NEW: there is no migration from the legacy TypeScript database.
//! Old `.data/` is never inspected (C4); `db.rs` refuses to open a file that
//! still carries legacy-only tables.

use rusqlite::Connection;
use rusqlite_migration::{M, Migrations, SchemaVersion};

/// Version 1: the initial table set (entities, joins, FTS index, change log).
pub const MIGRATION_0001_INIT: &str = include_str!("../migrations/0001_init.sql");

/// The migrations known to this build, in order. Appending here is the only
/// way to add a schema version; `rusqlite_migration` records the count in
/// `PRAGMA user_version`, so the newest version is the slice length.
pub const MIGRATIONS: &[M<'static>] = &[M::up(MIGRATION_0001_INIT)];

/// The migration set, ready to apply.
#[must_use]
pub fn migrations() -> Migrations<'static> {
    Migrations::from_slice(MIGRATIONS)
}

/// The newest schema version this build understands.
#[must_use]
pub fn latest_version() -> usize {
    MIGRATIONS.len()
}

/// Brings `conn` up to the newest schema version. Safe to call on every boot:
/// an already-current database is a no-op, and a failed migration rolls back.
///
/// # Errors
///
/// Returns [`rusqlite_migration::Error`] when the database cannot be read or a
/// migration statement fails.
pub fn apply(conn: &mut Connection) -> Result<(), rusqlite_migration::Error> {
    migrations().to_latest(conn)
}

/// The schema version recorded in the database, as `user_version` maps it.
///
/// # Errors
///
/// Returns [`rusqlite_migration::Error`] when the version cannot be read.
pub fn version(conn: &Connection) -> Result<SchemaVersion, rusqlite_migration::Error> {
    migrations().current_version(conn)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open() -> Connection {
        let mut conn = Connection::open_in_memory().expect("in-memory database");
        apply(&mut conn).expect("migrations apply");
        conn
    }

    #[test]
    fn applies_to_the_latest_version_and_is_idempotent() {
        let mut conn = Connection::open_in_memory().expect("in-memory database");

        apply(&mut conn).expect("first apply");
        assert_eq!(
            version(&conn).expect("version"),
            SchemaVersion::Inside(std::num::NonZeroUsize::new(latest_version()).expect("non-zero"))
        );

        apply(&mut conn).expect("second apply is a no-op");
        assert_eq!(
            version(&conn).expect("version"),
            SchemaVersion::Inside(std::num::NonZeroUsize::new(latest_version()).expect("non-zero"))
        );
    }

    #[test]
    fn creates_every_required_table_and_the_fts_index() {
        let conn = open();
        let required = [
            "accounts",
            "folders",
            "messages",
            "threads",
            "attachments",
            "drafts",
            "outbox",
            "categories",
            "rules",
            "tags",
            "mail_tags",
            "todos",
            "settings",
            "profile",
            "change_log",
            "messages_fts",
        ];

        for table in required {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type IN ('table', 'view') AND name = ?1",
                    [table],
                    |row| row.get(0),
                )
                .expect("sqlite_master query");
            assert_eq!(count, 1, "missing table: {table}");
        }

        let triggers: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger' AND name LIKE 'messages_fts_%'",
                [],
                |row| row.get(0),
            )
            .expect("trigger count");
        assert_eq!(
            triggers, 3,
            "insert/update/delete triggers keep FTS in step"
        );
    }

    #[test]
    fn full_text_index_tracks_messages_in_chinese_and_english() {
        let conn = open();
        conn.execute(
            "INSERT OR IGNORE INTO accounts (id, provider, label, email, config_json, created_at, updated_at)
             VALUES ('a', 'imap', 'work', 'me@example.com', '{}',
                     '2026-11-12T00:00:00.000Z', '2026-11-12T00:00:00.000Z')",
            [],
        )
        .expect("account");
        conn.execute(
            "INSERT INTO messages (id, account_id, remote_key, subject, from_name, from_email,
                                   to_json, body_text, sent_at, created_at, updated_at)
             VALUES ('m1', 'a', 'imap:INBOX:1:1', 'Invoice from ACME', 'Alice', 'alice@example.com',
                     '[\"me@example.com\"]', '请在本周五前提交项目计划',
                     '2026-11-12T00:00:00.000Z',
                     '2026-11-12T00:00:00.000Z', '2026-11-12T00:00:00.000Z')",
            [],
        )
        .expect("message");

        let hits = |term: &str| -> i64 {
            conn.query_row(
                "SELECT COUNT(*) FROM messages_fts JOIN messages m ON m.rowid = messages_fts.rowid
                  WHERE messages_fts MATCH ?1",
                [format!("\"{term}\"")],
                |row| row.get(0),
            )
            .expect("fts query")
        };

        assert_eq!(hits("invoice"), 1, "English is case-insensitive");
        assert_eq!(hits("项目计划"), 1, "Chinese substring match");
        assert_eq!(
            hits("alice@example.com"),
            1,
            "quoted terms treat '@' literally"
        );

        conn.execute(
            "UPDATE messages SET subject = '季度报告' WHERE id = 'm1'",
            [],
        )
        .expect("update subject");
        assert_eq!(
            hits("invoice"),
            0,
            "the update trigger removed the old text"
        );
        assert_eq!(hits("季度报告"), 1);

        conn.execute("DELETE FROM messages WHERE id = 'm1'", [])
            .expect("delete message");
        assert_eq!(hits("季度报告"), 0, "the delete trigger removed the row");
    }

    #[test]
    fn seeds_a_device_id_and_the_non_legacy_format_marker() {
        let conn = open();

        let device_id: String = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'device_id'",
                [],
                |row| row.get(0),
            )
            .expect("device id row");
        assert_eq!(device_id.len(), 32, "randomblob(16) rendered as hex");
        assert!(device_id.chars().all(|c| c.is_ascii_hexdigit()));

        let format: String = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'store_format'",
                [],
                |row| row.get(0),
            )
            .expect("format row");
        assert_eq!(format, "rust-1");
    }

    /// One account plus one addressable message, the minimum a todo row needs.
    fn seed_message(conn: &Connection, message_id: &str, fallback: Option<i64>) {
        conn.execute(
            "INSERT OR IGNORE INTO accounts (id, provider, label, email, config_json, created_at, updated_at)
             VALUES ('a', 'imap', 'work', 'me@example.com', '{}',
                     '2026-11-12T00:00:00.000Z', '2026-11-12T00:00:00.000Z')",
            [],
        )
        .expect("account");
        match fallback {
            Some(marker) => conn.execute(
                "INSERT INTO messages (id, account_id, remote_key, sent_at, sent_at_fallback,
                                       created_at, updated_at)
                 VALUES (?1, 'a', ?2, '2026-11-12T00:00:00.000Z', ?3,
                         '2026-11-12T00:00:00.000Z', '2026-11-12T00:00:00.000Z')",
                rusqlite::params![message_id, format!("key-{message_id}"), marker],
            ),
            None => conn.execute(
                "INSERT INTO messages (id, account_id, remote_key, sent_at, created_at, updated_at)
                 VALUES (?1, 'a', ?2, '2026-11-12T00:00:00.000Z',
                         '2026-11-12T00:00:00.000Z', '2026-11-12T00:00:00.000Z')",
                rusqlite::params![message_id, format!("key-{message_id}")],
            ),
        }
        .expect("message");
    }

    #[test]
    fn todos_store_the_frozen_status_and_origin_vocabularies() {
        let conn = open();
        seed_message(&conn, "m1", None);
        let insert = "INSERT INTO todos (id, title, owner, kind, status, origin, evidence_quote,
                                         source_message_id, created_at, updated_at)
                      VALUES (?1, ?1, 'me', 'action', ?2, ?3, '原文逐字证据', 'm1',
                              '2026-11-12T00:00:00.000Z', '2026-11-12T00:00:00.000Z')";

        // TaskStatus: candidate | confirmed | dismissed | done (API_CONTRACT §6.1).
        for status in ["candidate", "confirmed", "dismissed", "done"] {
            let id = format!("status-{status}");
            conn.execute(insert, rusqlite::params![id, status, "personal"])
                .expect("status insert");
            let stored: String = conn
                .query_row("SELECT status FROM todos WHERE id = ?1", [id], |row| {
                    row.get(0)
                })
                .expect("status read-back");
            assert_eq!(stored, status);
        }
        let done_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM todos WHERE status = 'done'",
                [],
                |row| row.get(0),
            )
            .expect("done filter");
        assert_eq!(done_count, 1, "PATCH status=done must be storable");

        // origin: the frozen BroadcastKind, so includeBroadcast=false is expressible.
        for origin in ["personal", "broadcast", "uncertain"] {
            let id = format!("origin-{origin}");
            conn.execute(insert, rusqlite::params![id, "candidate", origin])
                .expect("origin insert");
            let stored: String = conn
                .query_row("SELECT origin FROM todos WHERE id = ?1", [id], |row| {
                    row.get(0)
                })
                .expect("origin read-back");
            assert_eq!(stored, origin);
        }
        let broadcast_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM todos WHERE origin = 'broadcast'",
                [],
                |row| row.get(0),
            )
            .expect("broadcast filter");
        assert_eq!(broadcast_count, 1);

        let old_origin = conn.execute(
            insert,
            rusqlite::params!["origin-old", "candidate", "extraction"],
        );
        assert!(
            old_origin.is_err(),
            "the DB must not accept a value the frozen Task.origin cannot serve"
        );
    }

    #[test]
    fn sent_at_fallback_is_marked_and_defaults_to_zero() {
        let conn = open();
        seed_message(&conn, "fallback", Some(1));
        seed_message(&conn, "direct", None);

        let read = |id: &str| -> i64 {
            conn.query_row(
                "SELECT sent_at_fallback FROM messages WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .expect("sent_at_fallback")
        };
        assert_eq!(
            read("fallback"),
            1,
            "Date-header fallback is marked (C3 §一)"
        );
        assert_eq!(
            read("direct"),
            0,
            "a real Date header leaves the marker clear"
        );

        let invalid = conn.execute(
            "UPDATE messages SET sent_at_fallback = 2 WHERE id = 'direct'",
            [],
        );
        assert!(invalid.is_err(), "the marker is a 0/1 flag");
    }
}
