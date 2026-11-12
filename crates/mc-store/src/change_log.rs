//! Append-only change log; the reserved cloud-sync seam.
//!
//! Every write appends exactly one row (AC-M1-21), inside the same transaction
//! as the write it describes (`Db::transaction`). That gives the two properties
//! the acceptance criterion asks for:
//!
//! * a committed write always has its row, with every field populated;
//! * a rolled-back write leaves neither the row nor a partial one.
//!
//! Fields follow R7 exactly: `seq, entity, entity_id, rev, device_id, op,
//! payload, ts`. `rev` is the per-`(entity, entity_id)` revision assigned
//! atomically in the INSERT; `device_id` is the per-install id seeded into
//! `meta` by migration 0001; `payload` is JSON text and is validated before it
//! reaches SQLite.

use chrono::{SecondsFormat, Utc};
use rusqlite::{Connection, Row, params};
use serde_json::Value;

use crate::db::{Result, StoreError};

/// The kind of write a change-log row records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// A row was created.
    Insert,
    /// An existing row was modified.
    Update,
    /// A row was removed.
    Delete,
}

impl Op {
    /// The value stored in `change_log.op` (and enforced by its CHECK).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Insert => "insert",
            Self::Update => "update",
            Self::Delete => "delete",
        }
    }

    /// Parses a stored `op` value.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "insert" => Some(Self::Insert),
            "update" => Some(Self::Update),
            "delete" => Some(Self::Delete),
            _ => None,
        }
    }
}

/// One row of the change log as read back from the database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Monotonic row sequence; the cursor of `changes(since)`.
    pub seq: i64,
    /// Logical entity/table name (`accounts`, `messages`, ...).
    pub entity: String,
    /// Primary key of the affected row.
    pub entity_id: String,
    /// Per-entity revision, starting at 1.
    ///
    /// Stored and exposed here as an `INTEGER`; API_CONTRACT §6.6 types the
    /// wire field as a `string`, so the route layer renders it as its decimal
    /// string. The numeric value itself is the contract, not the spelling.
    pub rev: i64,
    /// Per-install device id.
    pub device_id: String,
    /// The write this row records.
    pub op: Op,
    /// JSON snapshot/metadata for the write.
    pub payload: String,
    /// RFC 3339 UTC timestamp.
    pub ts: String,
}

impl Entry {
    fn from_row(row: &Row<'_>) -> Result<Self> {
        let op_value: String = row.get("op")?;
        let op = Op::parse(&op_value)
            .ok_or_else(|| StoreError::Data(format!("unknown change_log op stored: {op_value}")))?;
        Ok(Self {
            seq: row.get("seq")?,
            entity: row.get("entity")?,
            entity_id: row.get("entity_id")?,
            rev: row.get("rev")?,
            device_id: row.get("device_id")?,
            op,
            payload: row.get("payload")?,
            ts: row.get("ts")?,
        })
    }
}

/// Reads the per-install device id seeded into `meta`.
///
/// # Errors
///
/// Returns [`StoreError::Data`] when the row is missing (a database that did
/// not run migration 0001).
pub fn device_id(conn: &Connection) -> Result<String> {
    conn.query_row(
        "SELECT value FROM meta WHERE key = 'device_id'",
        [],
        |row| row.get(0),
    )
    .map_err(|error| match error {
        rusqlite::Error::QueryReturnedNoRows => {
            StoreError::Data("meta.device_id is missing; migrations did not run".to_owned())
        }
        other => StoreError::Sqlite(other),
    })
}

/// Appends one row for a write and returns it as stored.
///
/// Must be called with the same `&Connection`/`&Transaction` that performs the
/// write, so both commit or roll back together.
///
/// # Errors
///
/// Returns [`StoreError::Data`] for an empty `entity`/`entity_id` or a payload
/// that is not valid JSON; otherwise [`StoreError::Sqlite`]. Nothing is written
/// when validation fails.
pub fn append(
    conn: &Connection,
    entity: &str,
    entity_id: &str,
    op: Op,
    payload: &str,
) -> Result<Entry> {
    let entity = entity.trim();
    let entity_id = entity_id.trim();
    if entity.is_empty() {
        return Err(StoreError::Data(
            "change_log entity must not be empty".to_owned(),
        ));
    }
    if entity_id.is_empty() {
        return Err(StoreError::Data(
            "change_log entity_id must not be empty".to_owned(),
        ));
    }
    serde_json::from_str::<Value>(payload).map_err(|error| {
        StoreError::Data(format!("change_log payload is not valid JSON: {error}"))
    })?;

    let device_id = device_id(conn)?;
    let ts = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);

    let (seq, rev) = conn.query_row(
        "INSERT INTO change_log (entity, entity_id, rev, device_id, op, payload, ts)
         VALUES (
             ?1, ?2,
             (SELECT COALESCE(MAX(rev), 0) + 1
                FROM change_log WHERE entity = ?1 AND entity_id = ?2),
             ?3, ?4, ?5, ?6
         )
         RETURNING seq, rev",
        params![entity, entity_id, device_id, op.as_str(), payload, ts],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
    )?;

    Ok(Entry {
        seq,
        entity: entity.to_owned(),
        entity_id: entity_id.to_owned(),
        rev,
        device_id,
        op,
        payload: payload.to_owned(),
        ts,
    })
}

/// The newest `seq` in the log, or 0 for an empty log.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the query fails.
pub fn latest_seq(conn: &Connection) -> Result<i64> {
    let seq: i64 = conn.query_row("SELECT COALESCE(MAX(seq), 0) FROM change_log", [], |row| {
        row.get(0)
    })?;
    Ok(seq)
}

/// Returns entries with `seq > since_seq`, oldest first, at most `limit` rows
/// (`limit` is clamped to 1..=2000, the frozen range of API_CONTRACT §1.5).
/// This is the local `SyncPort.changes(since)` implementation (R7).
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the query fails.
pub fn entries_since(conn: &Connection, since_seq: i64, limit: u32) -> Result<Vec<Entry>> {
    let limit = i64::from(limit.clamp(1, 2_000));
    let mut statement = conn.prepare(
        "SELECT seq, entity, entity_id, rev, device_id, op, payload, ts
           FROM change_log
          WHERE seq > ?1
          ORDER BY seq ASC
          LIMIT ?2",
    )?;
    let mut rows = statement.query(params![since_seq, limit])?;
    let mut entries = Vec::new();
    while let Some(row) = rows.next()? {
        entries.push(Entry::from_row(row)?);
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    fn append_setting(db: &Db, key: &str) -> Result<Entry> {
        db.transaction(|tx| append(tx, "settings", key, Op::Insert, "{\"value\":1}"))
    }

    #[test]
    fn appends_one_complete_row_and_reads_it_back_identically() {
        let db = Db::open_in_memory().expect("in-memory store");
        let written = append_setting(&db, "llm.providers").expect("append");

        assert!(written.seq > 0);
        assert_eq!(written.entity, "settings");
        assert_eq!(written.entity_id, "llm.providers");
        assert_eq!(written.rev, 1);
        assert_eq!(written.op, Op::Insert);
        assert_eq!(written.payload, "{\"value\":1}");
        assert_eq!(written.device_id.len(), 32);
        chrono::DateTime::parse_from_rfc3339(&written.ts).expect("RFC 3339 timestamp");

        let read_back = db
            .read(|conn| entries_since(conn, 0, 10))
            .expect("read back");
        assert_eq!(read_back, vec![written]);
    }

    #[test]
    fn revisions_increment_per_entity_and_start_at_one() {
        let db = Db::open_in_memory().expect("in-memory store");
        append_setting(&db, "a").expect("first a");
        let second = db
            .transaction(|tx| append(tx, "settings", "a", Op::Update, "{}"))
            .expect("second a");
        let other = db
            .transaction(|tx| append(tx, "accounts", "a", Op::Insert, "{}"))
            .expect("other entity");

        assert_eq!(second.rev, 2);
        assert_eq!(other.rev, 1, "revisions are per (entity, entity_id)");
    }

    #[test]
    fn invalid_payload_is_rejected_without_writing_a_row() {
        let db = Db::open_in_memory().expect("in-memory store");
        let error = db
            .transaction(|tx| append(tx, "settings", "x", Op::Insert, "not json"))
            .expect_err("invalid JSON must be rejected");
        assert!(matches!(error, StoreError::Data(_)), "unexpected: {error}");

        let seq = db.read(latest_seq).expect("latest seq");
        assert_eq!(seq, 0);
    }

    #[test]
    fn a_rolled_back_write_leaves_no_change_log_row() {
        let db = Db::open_in_memory().expect("in-memory store");
        let before = db.read(latest_seq).expect("latest seq");

        let failed: Result<()> = db.transaction(|tx| {
            append(tx, "settings", "rolled-back", Op::Insert, "{}")?;
            Err(StoreError::Data("simulated failure".to_owned()))
        });
        assert!(failed.is_err());

        let after = db.read(latest_seq).expect("latest seq");
        assert_eq!(after, before, "the append rolled back with the write");
    }

    #[test]
    fn entries_since_pages_in_sequence_order() {
        let db = Db::open_in_memory().expect("in-memory store");
        let first = append_setting(&db, "one").expect("one");
        append_setting(&db, "two").expect("two");
        append_setting(&db, "three").expect("three");

        let page = db
            .read(|conn| entries_since(conn, first.seq, 2))
            .expect("page");
        assert_eq!(page.len(), 2);
        assert!(page[0].seq > first.seq && page[0].seq < page[1].seq);
    }

    #[test]
    fn entries_since_respects_the_frozen_limit_bounds() {
        let db = Db::open_in_memory().expect("in-memory store");
        for index in 0..2_001 {
            append_setting(&db, &format!("k{index}")).expect("append");
        }

        let top = db
            .read(|conn| entries_since(conn, 0, 2_000))
            .expect("limit 2000");
        assert_eq!(top.len(), 2_000, "§1.5 allows 2000 rows, not 1000");
        assert!(top.windows(2).all(|pair| pair[0].seq < pair[1].seq));

        let one = db.read(|conn| entries_since(conn, 0, 1)).expect("limit 1");
        assert_eq!(one.len(), 1);

        let zero = db.read(|conn| entries_since(conn, 0, 0)).expect("limit 0");
        assert_eq!(zero.len(), 1, "a non-positive limit clamps to 1");
    }

    #[test]
    fn op_round_trips_through_its_stored_value() {
        for op in [Op::Insert, Op::Update, Op::Delete] {
            assert_eq!(Op::parse(op.as_str()), Some(op));
        }
        assert_eq!(Op::parse("unknown"), None);
    }
}
