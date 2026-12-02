//! Offline outbox repository: the `queued -> sending -> sent | failed` state
//! machine, its retry metadata and restart recovery.
//!
//! Frozen behaviour (`docs/rust/API_CONTRACT.md` §8.3):
//!
//! * [`enqueue`] stores a full message snapshot as `queued` with no due time;
//! * [`claim_next`] takes the oldest `queued`/`failed` row that is due
//!   (`next_attempt_at` in the past or unset), moves it to `sending` and bumps
//!   `attempts`;
//! * [`mark_sent`] is the only terminal success; [`mark_failed`] stores a
//!   trimmed `last_error` and a backoff of at least [`MIN_BACKOFF_MS`], doubling
//!   per attempt up to [`MAX_BACKOFF_MS`];
//! * [`retry`] re-queues a row the user asked to retry (never a `sending` or
//!   `sent` row);
//! * [`recover`] returns rows left `sending` by a crash to `queued` at boot.
//!
//! Change-log payloads carry identity and state only (never the message body or
//! attachment bytes) and every write appends exactly one row (AC-M1-21).
//!
//! Functions take `&Connection` so they compose with [`Db::read`] and
//! [`Db::transaction`]; a write MUST run inside `Db::transaction`.
//!
//! [`Db::read`]: crate::db::Db::read
//! [`Db::transaction`]: crate::db::Db::transaction

use jiff::Timestamp;
use rusqlite::{Connection, Row, params};
use uuid::Uuid;

use mc_shared::domain::{OutboxItem, OutboxStatus, OutgoingMessage};

use crate::change_log::{self, Op};
use crate::db::{Result, StoreError};

/// Change-log entity name for outbox rows.
const ENTITY: &str = "outbox";

/// Minimum retry delay (AC: retryable failures back off at least 30 s).
pub const MIN_BACKOFF_MS: u64 = 30_000;

/// Backoff ceiling, so a dead account cannot retry forever.
pub const MAX_BACKOFF_MS: u64 = 30 * 60_000;

/// A failure reason is truncated to this many characters before it is stored.
pub const MAX_ERROR_CHARS: usize = 500;

/// Current UTC time in the store's timestamp format.
fn now_iso() -> String {
    format!("{:.3}", Timestamp::now())
}

/// The schema's spelling of a status (frozen lowercase).
fn status_str(status: OutboxStatus) -> &'static str {
    match status {
        OutboxStatus::Queued => "queued",
        OutboxStatus::Sending => "sending",
        OutboxStatus::Failed => "failed",
        OutboxStatus::Sent => "sent",
    }
}

fn status_from_str(value: &str) -> Result<OutboxStatus> {
    match value {
        "queued" => Ok(OutboxStatus::Queued),
        "sending" => Ok(OutboxStatus::Sending),
        "failed" => Ok(OutboxStatus::Failed),
        "sent" => Ok(OutboxStatus::Sent),
        other => Err(StoreError::Data(format!(
            "unknown outbox status stored: {other}"
        ))),
    }
}

/// Exponential backoff for `attempts` delivery attempts: 30 s, 60 s, 120 s ...
/// capped at [`MAX_BACKOFF_MS`]. Attempt 0/1 both yield the minimum.
#[must_use]
pub fn backoff_ms(attempts: u32) -> u64 {
    let exponent = attempts.saturating_sub(1).min(31);
    let factor = 1_u64.checked_shl(exponent).unwrap_or(u64::MAX);
    MIN_BACKOFF_MS.saturating_mul(factor).min(MAX_BACKOFF_MS)
}

/// `now + delay_ms`, rendered in the store's timestamp format.
fn delay_from(now: &str, delay_ms: u64) -> Result<String> {
    let start = mc_shared::time::parse_instant(now)
        .map_err(|error| StoreError::Data(format!("invalid timestamp {now}: {error}")))?;
    let delta = i64::try_from(delay_ms)
        .map_err(|_| StoreError::Data(format!("retry delay {delay_ms} exceeds i64")))?;
    let due = start
        .checked_add(jiff::SignedDuration::from_millis(delta))
        .map_err(|error| StoreError::Data(error.to_string()))?;
    Ok(format!("{due:.3}"))
}

/// Truncates a failure reason to [`MAX_ERROR_CHARS`] characters (the caller is
/// responsible for redacting credentials before it gets here).
fn truncate_error(error: &str) -> String {
    error.chars().take(MAX_ERROR_CHARS).collect()
}

fn ensure_account(conn: &Connection, account_id: &str) -> Result<()> {
    let present: i64 = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM accounts WHERE id = ?1)",
        [account_id],
        |row| row.get(0),
    )?;
    if present == 0 {
        return Err(StoreError::NotFound(format!("account {account_id}")));
    }
    Ok(())
}

fn to_u32(value: i64) -> u32 {
    u32::try_from(value).unwrap_or(0)
}

fn from_row(row: &Row<'_>) -> Result<OutboxItem> {
    let status: String = row.get("status")?;
    let message_json: String = row.get("message_json")?;
    let message = serde_json::from_str(&message_json)
        .map_err(|error| StoreError::Data(format!("outbox message_json is invalid: {error}")))?;
    Ok(OutboxItem {
        id: row.get("id")?,
        account_id: row.get("account_id")?,
        message,
        status: status_from_str(&status)?,
        attempts: to_u32(row.get("attempts")?),
        next_attempt_at: row.get("next_attempt_at")?,
        last_error: row.get("last_error")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
        sent_at: row.get("sent_at")?,
    })
}

fn select_one(conn: &Connection, id: &str) -> Result<Option<OutboxItem>> {
    let mut statement = conn.prepare("SELECT * FROM outbox WHERE id = ?1")?;
    let mut rows = statement.query([id])?;
    match rows.next()? {
        Some(row) => Ok(Some(from_row(row)?)),
        None => Ok(None),
    }
}

fn load(conn: &Connection, id: &str) -> Result<OutboxItem> {
    select_one(conn, id)?.ok_or_else(|| StoreError::NotFound(format!("outbox {id}")))
}

fn payload(item: &OutboxItem, extra: Option<serde_json::Value>) -> String {
    let mut value = serde_json::json!({
        "outboxId": &item.id,
        "accountId": &item.account_id,
        "status": status_str(item.status),
        "attempts": item.attempts,
        "nextAttemptAt": &item.next_attempt_at,
    });
    if let (serde_json::Value::Object(map), Some(serde_json::Value::Object(extra))) =
        (&mut value, extra)
    {
        for (key, entry) in &extra {
            map.insert(key.clone(), entry.clone());
        }
    }
    value.to_string()
}

/// Queues a message snapshot for delivery (`status = queued`).
///
/// # Errors
///
/// Returns [`StoreError::NotFound`] for an unknown account, and
/// [`StoreError::Data`]/[`StoreError::Sqlite`] when the snapshot cannot be
/// serialised or written.
pub fn enqueue(
    conn: &Connection,
    account_id: &str,
    message: &OutgoingMessage,
) -> Result<OutboxItem> {
    ensure_account(conn, account_id)?;
    let message_json = serde_json::to_string(message).map_err(|error| {
        StoreError::Data(format!("outbox message cannot be serialised: {error}"))
    })?;
    let now = now_iso();
    let item = OutboxItem {
        id: Uuid::new_v4().to_string(),
        account_id: account_id.to_owned(),
        message: message.clone(),
        status: OutboxStatus::Queued,
        attempts: 0,
        next_attempt_at: None,
        last_error: None,
        created_at: now.clone(),
        updated_at: now,
        sent_at: None,
    };
    conn.execute(
        "INSERT INTO outbox
             (id, account_id, message_json, status, attempts, next_attempt_at,
              last_error, created_at, updated_at, sent_at)
         VALUES (?1, ?2, ?3, 'queued', 0, NULL, NULL, ?4, ?4, NULL)",
        params![&item.id, &item.account_id, &message_json, &item.created_at],
    )?;
    change_log::append(conn, ENTITY, &item.id, Op::Insert, &payload(&item, None))?;
    Ok(item)
}

/// Reads one outbox row.
///
/// # Errors
///
/// Returns [`StoreError::Data`] for a corrupt row and [`StoreError::Sqlite`]
/// when the row cannot be read.
pub fn get(conn: &Connection, id: &str) -> Result<Option<OutboxItem>> {
    select_one(conn, id)
}

/// Lists outbox rows in enqueue order (`created_at ASC, id ASC`), optionally
/// filtered by account and/or status.
///
/// # Errors
///
/// Returns [`StoreError::Data`] for a corrupt row and [`StoreError::Sqlite`]
/// when the rows cannot be read.
pub fn list(
    conn: &Connection,
    account_id: Option<&str>,
    status: Option<OutboxStatus>,
) -> Result<Vec<OutboxItem>> {
    let mut conditions: Vec<String> = Vec::new();
    let mut values: Vec<rusqlite::types::Value> = Vec::new();
    if let Some(account_id) = account_id {
        conditions.push("account_id = ?".to_owned());
        values.push(rusqlite::types::Value::Text(account_id.to_owned()));
    }
    if let Some(status) = status {
        conditions.push("status = ?".to_owned());
        values.push(rusqlite::types::Value::Text(status_str(status).to_owned()));
    }
    let mut sql = String::from("SELECT * FROM outbox");
    if !conditions.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&conditions.join(" AND "));
    }
    sql.push_str(" ORDER BY created_at ASC, id ASC");
    let mut statement = conn.prepare(&sql)?;
    let mut rows = statement.query(rusqlite::params_from_iter(values))?;
    let mut items = Vec::new();
    while let Some(row) = rows.next()? {
        items.push(from_row(row)?);
    }
    Ok(items)
}

/// Claims the oldest due `queued`/`failed` row for delivery.
///
/// The row moves to `sending` with `attempts + 1` and a fresh `updated_at`; a
/// future `next_attempt_at` keeps it backing off and is skipped.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the read or write fails.
pub fn claim_next(conn: &Connection, now: &str) -> Result<Option<OutboxItem>> {
    let claimed_id: Option<String> = {
        let mut statement = conn.prepare(
            "SELECT * FROM outbox
              WHERE status IN ('queued', 'failed')
                AND (next_attempt_at IS NULL OR next_attempt_at <= ?1)
              ORDER BY created_at ASC, id ASC
              LIMIT 1",
        )?;
        let mut rows = statement.query([now])?;
        match rows.next()? {
            Some(row) => Some(row.get("id")?),
            None => None,
        }
    };
    let Some(id) = claimed_id else {
        return Ok(None);
    };
    let current = load(conn, &id)?;
    let attempts = current.attempts.saturating_add(1);
    conn.execute(
        "UPDATE outbox SET status = 'sending', attempts = ?1, updated_at = ?2 WHERE id = ?3",
        params![i64::from(attempts), now, &id],
    )?;
    let item = OutboxItem {
        status: OutboxStatus::Sending,
        attempts,
        updated_at: now.to_owned(),
        ..current
    };
    change_log::append(conn, ENTITY, &id, Op::Update, &payload(&item, None))?;
    Ok(Some(item))
}

/// Marks a row delivered (`sent`), clearing retry metadata; an already-sent row
/// is returned unchanged.
///
/// # Errors
///
/// Returns [`StoreError::NotFound`] for an unknown id and
/// [`StoreError::Sqlite`] when the write fails.
pub fn mark_sent(conn: &Connection, id: &str, now: &str) -> Result<OutboxItem> {
    let current = load(conn, id)?;
    if current.status == OutboxStatus::Sent {
        return Ok(current);
    }
    conn.execute(
        "UPDATE outbox
            SET status = 'sent', sent_at = ?1, next_attempt_at = NULL, last_error = NULL,
                updated_at = ?1
          WHERE id = ?2",
        params![now, id],
    )?;
    let item = OutboxItem {
        status: OutboxStatus::Sent,
        sent_at: Some(now.to_owned()),
        next_attempt_at: None,
        last_error: None,
        updated_at: now.to_owned(),
        ..current
    };
    change_log::append(conn, ENTITY, id, Op::Update, &payload(&item, None))?;
    Ok(item)
}

/// Records a failed delivery: `failed`, a truncated `last_error`, and a
/// `next_attempt_at` of `now + max(MIN_BACKOFF_MS, retry_after_ms)` (the
/// exponential backoff when no explicit delay is given).
///
/// # Errors
///
/// Returns [`StoreError::NotFound`] for an unknown id,
/// [`StoreError::Conflict`] when the row was already sent,
/// [`StoreError::Data`] for an invalid `now`, and [`StoreError::Sqlite`] when
/// the write fails.
pub fn mark_failed(
    conn: &Connection,
    id: &str,
    error: &str,
    retry_after_ms: Option<u64>,
    now: &str,
) -> Result<OutboxItem> {
    let current = load(conn, id)?;
    if current.status == OutboxStatus::Sent {
        return Err(StoreError::Conflict(format!(
            "outbox {id} was already sent and cannot fail"
        )));
    }
    let delay = retry_after_ms
        .unwrap_or_else(|| backoff_ms(current.attempts.max(1)))
        .max(MIN_BACKOFF_MS);
    let next_attempt_at = delay_from(now, delay)?;
    let last_error = truncate_error(error);
    conn.execute(
        "UPDATE outbox
            SET status = 'failed', last_error = ?1, next_attempt_at = ?2, updated_at = ?3
          WHERE id = ?4",
        params![&last_error, &next_attempt_at, now, id],
    )?;
    let item = OutboxItem {
        status: OutboxStatus::Failed,
        next_attempt_at: Some(next_attempt_at),
        last_error: Some(last_error),
        updated_at: now.to_owned(),
        ..current
    };
    change_log::append(conn, ENTITY, id, Op::Update, &payload(&item, None))?;
    Ok(item)
}

/// Manual retry: a `queued`/`failed` row returns to `queued` and is due
/// immediately, with its error cleared.
///
/// # Errors
///
/// Returns [`StoreError::NotFound`] for an unknown id and
/// [`StoreError::Conflict`] while the row is `sending` or already `sent`.
pub fn retry(conn: &Connection, id: &str, now: &str) -> Result<OutboxItem> {
    let current = load(conn, id)?;
    match current.status {
        OutboxStatus::Queued | OutboxStatus::Failed => {}
        OutboxStatus::Sending => {
            return Err(StoreError::Conflict(format!(
                "outbox {id} is sending; retry it later"
            )));
        }
        OutboxStatus::Sent => {
            return Err(StoreError::Conflict(format!(
                "outbox {id} was already sent and cannot be retried"
            )));
        }
    }
    conn.execute(
        "UPDATE outbox
            SET status = 'queued', next_attempt_at = NULL, last_error = NULL, updated_at = ?1
          WHERE id = ?2",
        params![now, id],
    )?;
    let item = OutboxItem {
        status: OutboxStatus::Queued,
        next_attempt_at: None,
        last_error: None,
        updated_at: now.to_owned(),
        ..current
    };
    change_log::append(conn, ENTITY, id, Op::Update, &payload(&item, None))?;
    Ok(item)
}

/// Deletes one row and returns the snapshot taken before the delete.
///
/// # Errors
///
/// Returns [`StoreError::NotFound`] for an unknown id,
/// [`StoreError::Conflict`] while the row is `sending`, and
/// [`StoreError::Sqlite`] when the delete fails.
pub fn delete(conn: &Connection, id: &str) -> Result<OutboxItem> {
    let current = load(conn, id)?;
    if current.status == OutboxStatus::Sending {
        return Err(StoreError::Conflict(format!(
            "outbox {id} is sending and cannot be deleted"
        )));
    }
    conn.execute("DELETE FROM outbox WHERE id = ?1", [id])?;
    change_log::append(
        conn,
        ENTITY,
        id,
        Op::Delete,
        &serde_json::json!({ "outboxId": id, "status": status_str(current.status) }).to_string(),
    )?;
    Ok(current)
}

/// Restart recovery: every row left `sending` by a crash goes back to
/// `queued` (due immediately) and the number of recovered rows is returned.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the rows cannot be read or written.
pub fn recover(conn: &Connection, now: &str) -> Result<usize> {
    let stuck: Vec<OutboxItem> = {
        let mut statement = conn.prepare("SELECT * FROM outbox WHERE status = 'sending'")?;
        let mut rows = statement.query([])?;
        let mut items = Vec::new();
        while let Some(row) = rows.next()? {
            items.push(from_row(row)?);
        }
        items
    };
    for current in &stuck {
        conn.execute(
            "UPDATE outbox SET status = 'queued', next_attempt_at = NULL, updated_at = ?1 WHERE id = ?2",
            params![now, &current.id],
        )?;
        let item = OutboxItem {
            status: OutboxStatus::Queued,
            next_attempt_at: None,
            updated_at: now.to_owned(),
            ..current.clone()
        };
        change_log::append(
            conn,
            ENTITY,
            &item.id,
            Op::Update,
            &payload(&item, Some(serde_json::json!({ "recovered": true }))),
        )?;
    }
    Ok(stuck.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::change_log::Entry;
    use crate::db::Db;
    use mc_shared::domain::ComposeMode;
    use rusqlite::params;

    const ACCOUNT: &str = "acc-1";
    const OTHER_ACCOUNT: &str = "acc-2";
    const NOW: &str = "2026-11-12T00:00:00.000Z";

    fn store() -> Db {
        Db::open_in_memory().expect("in-memory store")
    }

    fn seed(db: &Db) {
        db.transaction(|tx| {
            for (id, email) in [
                (ACCOUNT, "me@example.com"),
                (OTHER_ACCOUNT, "other@example.com"),
            ] {
                tx.execute(
                    "INSERT INTO accounts
                         (id, provider, label, email, config_json, created_at, updated_at)
                     VALUES (?1, 'imap', 'work', ?2, '{}', ?3, ?3)",
                    params![id, email, NOW],
                )?;
            }
            Ok(())
        })
        .expect("seed accounts");
    }

    fn log(db: &Db) -> Vec<Entry> {
        db.read(|conn| change_log::entries_since(conn, 0, 500))
            .expect("change log")
    }

    fn outgoing(subject: &str) -> OutgoingMessage {
        OutgoingMessage {
            mode: ComposeMode::New,
            to: vec!["alice@example.com".to_owned()],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: subject.to_owned(),
            body_text: "body".to_owned(),
            body_html: None,
            attachments: Vec::new(),
            include_signature: true,
            reply_to_email_id: None,
            security: None,
        }
    }

    fn ms_between(earlier: &str, later: &str) -> i128 {
        let start = mc_shared::time::parse_instant(earlier).expect("start");
        let end = mc_shared::time::parse_instant(later).expect("end");
        (end - start).as_millis()
    }

    #[test]
    fn enqueue_starts_queued_and_due_immediately() {
        let db = store();
        seed(&db);
        let item = db
            .transaction(|tx| enqueue(tx, ACCOUNT, &outgoing("hello")))
            .expect("enqueue");
        assert_eq!(item.status, OutboxStatus::Queued);
        assert_eq!(item.attempts, 0);
        assert_eq!(item.next_attempt_at, None);
        assert_eq!(item.last_error, None);
        assert_eq!(item.sent_at, None);
        assert_eq!(item.message.subject, "hello");

        let stored = db
            .read(|conn| get(conn, &item.id))
            .expect("get")
            .expect("row");
        assert_eq!(stored, item);

        let error = db
            .transaction(|tx| enqueue(tx, "missing", &outgoing("x")))
            .expect_err("unknown account");
        assert!(
            matches!(error, StoreError::NotFound(_)),
            "unexpected: {error}"
        );

        let entries = log(&db);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].entity, "outbox");
        assert_eq!(entries[0].op, Op::Insert);
        assert!(
            !entries[0].payload.contains("alice@example.com"),
            "the change log never carries recipients or bodies"
        );
    }

    #[test]
    fn list_filters_by_account_and_status_in_enqueue_order() {
        let db = store();
        seed(&db);
        let first = db
            .transaction(|tx| enqueue(tx, ACCOUNT, &outgoing("first")))
            .expect("first");
        let second = db
            .transaction(|tx| enqueue(tx, ACCOUNT, &outgoing("second")))
            .expect("second");
        db.transaction(|tx| enqueue(tx, OTHER_ACCOUNT, &outgoing("other")))
            .expect("other account");
        db.transaction(|tx| {
            tx.execute(
                "UPDATE outbox SET created_at = '2026-11-12T01:00:00.000Z' WHERE id = ?1",
                [&first.id],
            )?;
            tx.execute(
                "UPDATE outbox SET created_at = '2026-11-12T02:00:00.000Z' WHERE id = ?1",
                [&second.id],
            )?;
            Ok(())
        })
        .expect("pin stamps");

        let mine = db
            .read(|conn| list(conn, Some(ACCOUNT), None))
            .expect("list mine");
        assert_eq!(
            mine.iter().map(|item| &item.id).collect::<Vec<_>>(),
            [&first.id, &second.id]
        );
        let queued = db
            .read(|conn| list(conn, None, Some(OutboxStatus::Queued)))
            .expect("queued");
        assert_eq!(queued.len(), 3);
        let sent = db
            .read(|conn| list(conn, None, Some(OutboxStatus::Sent)))
            .expect("sent");
        assert!(sent.is_empty());
    }

    #[test]
    fn claim_next_takes_the_oldest_due_row_and_bumps_attempts() {
        let db = store();
        seed(&db);
        db.transaction(|tx| enqueue(tx, ACCOUNT, &outgoing("first")))
            .expect("first");
        db.transaction(|tx| enqueue(tx, ACCOUNT, &outgoing("second")))
            .expect("second");
        db.transaction(|tx| {
            tx.execute(
                "UPDATE outbox SET created_at = '2026-11-12T00:00:01.000Z' WHERE id = (
                     SELECT id FROM outbox ORDER BY rowid ASC LIMIT 1
                 )",
                [],
            )?;
            Ok(())
        })
        .expect("pin created_at");

        let claimed = db
            .transaction(|tx| claim_next(tx, NOW))
            .expect("claim")
            .expect("one due row");
        assert_eq!(claimed.status, OutboxStatus::Sending);
        assert_eq!(claimed.attempts, 1);

        let second = db
            .transaction(|tx| claim_next(tx, NOW))
            .expect("claim second")
            .expect("second row");
        assert_ne!(second.id, claimed.id);
        assert_eq!(second.attempts, 1);
        assert!(
            db.transaction(|tx| claim_next(tx, NOW))
                .expect("nothing left")
                .is_none()
        );
        assert_eq!(log(&db).len(), 4, "insert x2 + sending x2");
    }

    #[test]
    fn claim_next_skips_a_row_that_is_still_backing_off() {
        let db = store();
        seed(&db);
        let item = db
            .transaction(|tx| enqueue(tx, ACCOUNT, &outgoing("later")))
            .expect("enqueue");
        db.transaction(|tx| claim_next(tx, NOW)).expect("claim");
        let failed = db
            .transaction(|tx| mark_failed(tx, &item.id, "timeout", None, NOW))
            .expect("fail");
        assert_eq!(failed.status, OutboxStatus::Failed);
        assert!(
            db.transaction(|tx| claim_next(tx, "2026-11-12T00:00:10.000Z"))
                .expect("too early")
                .is_none(),
            "a future next_attempt_at keeps the row parked"
        );
        assert!(
            db.transaction(|tx| claim_next(tx, "2026-11-12T00:00:31.000Z"))
                .expect("due")
                .is_some()
        );
    }

    #[test]
    fn mark_sent_is_terminal_and_idempotent() {
        let db = store();
        seed(&db);
        let item = db
            .transaction(|tx| enqueue(tx, ACCOUNT, &outgoing("send me")))
            .expect("enqueue");
        db.transaction(|tx| claim_next(tx, NOW)).expect("claim");

        let sent = db
            .transaction(|tx| mark_sent(tx, &item.id, "2026-11-12T00:00:05.000Z"))
            .expect("sent");
        assert_eq!(sent.status, OutboxStatus::Sent);
        assert_eq!(sent.sent_at.as_deref(), Some("2026-11-12T00:00:05.000Z"));
        assert_eq!(sent.next_attempt_at, None);
        assert!(sent.last_error.is_none());

        let before = log(&db).len();
        let again = db
            .transaction(|tx| mark_sent(tx, &item.id, "2026-11-12T00:00:09.000Z"))
            .expect("idempotent");
        assert_eq!(again.sent_at, sent.sent_at);
        assert_eq!(log(&db).len(), before, "a second success writes nothing");
        assert!(
            db.transaction(|tx| claim_next(tx, "2026-11-13T00:00:00.000Z"))
                .expect("claim")
                .is_none(),
            "a sent row is never claimed again"
        );
    }

    #[test]
    fn mark_failed_records_the_backoff_and_a_truncated_error() {
        let db = store();
        seed(&db);
        let item = db
            .transaction(|tx| enqueue(tx, ACCOUNT, &outgoing("x")))
            .expect("enqueue");
        db.transaction(|tx| claim_next(tx, NOW)).expect("claim");

        let long_error = "e".repeat(MAX_ERROR_CHARS + 100);
        let failed = db
            .transaction(|tx| mark_failed(tx, &item.id, &long_error, None, NOW))
            .expect("fail");
        assert_eq!(failed.status, OutboxStatus::Failed);
        assert_eq!(
            failed.last_error.as_deref().map(str::len),
            Some(MAX_ERROR_CHARS)
        );
        let delay = ms_between(
            NOW,
            failed.next_attempt_at.as_deref().expect("next attempt"),
        );
        assert_eq!(delay, i128::from(MIN_BACKOFF_MS));

        // An explicit short delay is raised to the 30 s floor.
        let failed = db
            .transaction(|tx| mark_failed(tx, &item.id, "rate limited", Some(1_000), NOW))
            .expect("fail again");
        let delay = ms_between(
            NOW,
            failed.next_attempt_at.as_deref().expect("next attempt"),
        );
        assert_eq!(delay, i128::from(MIN_BACKOFF_MS));

        assert!(
            db.transaction(|tx| mark_failed(tx, "missing", "x", None, NOW))
                .expect_err("unknown id")
                .to_string()
                .contains("not found")
        );
    }

    #[test]
    fn backoff_doubles_and_is_capped() {
        assert_eq!(backoff_ms(0), MIN_BACKOFF_MS);
        assert_eq!(backoff_ms(1), MIN_BACKOFF_MS);
        assert_eq!(backoff_ms(2), 2 * MIN_BACKOFF_MS);
        assert_eq!(backoff_ms(3), 4 * MIN_BACKOFF_MS);
        assert_eq!(backoff_ms(10), MAX_BACKOFF_MS);
        assert_eq!(backoff_ms(u32::MAX), MAX_BACKOFF_MS, "no overflow");
    }

    #[test]
    fn retry_requeues_failed_and_refuses_sending_or_sent() {
        let db = store();
        seed(&db);
        let item = db
            .transaction(|tx| enqueue(tx, ACCOUNT, &outgoing("again")))
            .expect("enqueue");
        db.transaction(|tx| claim_next(tx, NOW)).expect("claim");

        let error = db
            .transaction(|tx| retry(tx, &item.id, NOW))
            .expect_err("sending cannot be retried");
        assert!(
            matches!(error, StoreError::Conflict(_)),
            "unexpected: {error}"
        );

        db.transaction(|tx| mark_failed(tx, &item.id, "boom", None, NOW))
            .expect("fail");
        let queued = db
            .transaction(|tx| retry(tx, &item.id, "2026-11-12T00:10:00.000Z"))
            .expect("retry");
        assert_eq!(queued.status, OutboxStatus::Queued);
        assert_eq!(queued.next_attempt_at, None);
        assert_eq!(queued.last_error, None);
        assert_eq!(queued.attempts, 1, "attempts are not reset");

        db.transaction(|tx| mark_sent(tx, &item.id, NOW))
            .expect("sent");
        let error = db
            .transaction(|tx| retry(tx, &item.id, NOW))
            .expect_err("sent cannot be retried");
        assert!(
            matches!(error, StoreError::Conflict(_)),
            "unexpected: {error}"
        );
    }

    #[test]
    fn delete_returns_the_snapshot_and_refuses_a_sending_row() {
        let db = store();
        seed(&db);
        let item = db
            .transaction(|tx| enqueue(tx, ACCOUNT, &outgoing("bye")))
            .expect("enqueue");

        db.transaction(|tx| claim_next(tx, NOW)).expect("claim");
        let error = db
            .transaction(|tx| delete(tx, &item.id))
            .expect_err("sending cannot be deleted");
        assert!(
            matches!(error, StoreError::Conflict(_)),
            "unexpected: {error}"
        );

        db.transaction(|tx| mark_failed(tx, &item.id, "boom", None, NOW))
            .expect("fail");
        db.transaction(|tx| retry(tx, &item.id, NOW))
            .expect("retry");
        let snapshot = db.transaction(|tx| delete(tx, &item.id)).expect("delete");
        assert_eq!(snapshot.id, item.id);
        assert_eq!(snapshot.status, OutboxStatus::Queued);
        assert!(db.read(|conn| get(conn, &item.id)).expect("get").is_none());
        assert_eq!(log(&db).last().expect("log").op, Op::Delete);

        let error = db
            .transaction(|tx| delete(tx, &item.id))
            .expect_err("already gone");
        assert!(
            matches!(error, StoreError::NotFound(_)),
            "unexpected: {error}"
        );
    }

    #[test]
    fn recover_requeues_every_stale_sending_row() {
        let db = store();
        seed(&db);
        db.transaction(|tx| enqueue(tx, ACCOUNT, &outgoing("one")))
            .expect("one");
        db.transaction(|tx| enqueue(tx, ACCOUNT, &outgoing("two")))
            .expect("two");
        db.transaction(|tx| claim_next(tx, NOW)).expect("claim one");
        db.transaction(|tx| claim_next(tx, NOW)).expect("claim two");

        let recovered = db
            .transaction(|tx| recover(tx, "2026-11-12T00:01:00.000Z"))
            .expect("recover");
        assert_eq!(recovered, 2);
        let rows = db.read(|conn| list(conn, None, None)).expect("list");
        assert!(
            rows.iter().all(|item| item.status == OutboxStatus::Queued),
            "a crash-left sending row is due again"
        );
        let entries = log(&db);
        let recovery_rows = entries
            .iter()
            .filter(|entry| entry.payload.contains("\"recovered\":true"))
            .count();
        assert_eq!(recovery_rows, 2);

        assert_eq!(
            db.transaction(|tx| recover(tx, NOW))
                .expect("nothing stuck"),
            0
        );
    }

    #[test]
    fn recovery_clears_the_previous_retry_deadline() {
        let db = store();
        seed(&db);
        let item = db
            .transaction(|tx| enqueue(tx, ACCOUNT, &outgoing("retry")))
            .expect("enqueue");
        let before_deadline = "2026-11-12T00:00:00.000Z";
        let after_deadline = "2026-11-12T01:00:00.000Z";
        db.transaction(|tx| {
            mark_failed(tx, &item.id, "temporary", Some(60_000), before_deadline)?;
            claim_next(tx, after_deadline)
        })
        .expect("resent")
        .expect("claimed");
        db.transaction(|tx| recover(tx, before_deadline))
            .expect("recover");
        let recovered = db
            .transaction(|tx| claim_next(tx, before_deadline))
            .expect("read")
            .expect("immediately due");
        assert_eq!(recovered.id, item.id);
        assert!(recovered.next_attempt_at.is_none());
    }

    #[test]
    fn unknown_ids_are_not_found_for_every_mutation() {
        let db = store();
        seed(&db);
        for error in [
            db.transaction(|tx| mark_sent(tx, "missing", NOW))
                .expect_err("sent"),
            db.transaction(|tx| retry(tx, "missing", NOW))
                .expect_err("retry"),
            db.transaction(|tx| delete(tx, "missing"))
                .expect_err("delete"),
        ] {
            assert!(
                matches!(error, StoreError::NotFound(_)),
                "unexpected: {error}"
            );
        }
        assert!(log(&db).is_empty());
    }
}
