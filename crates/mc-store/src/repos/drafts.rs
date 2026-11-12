//! Drafts repository: one JSON snapshot per draft, overwritten on autosave.
//!
//! The upsert key is `(account_id, draft_id)` (`docs/rust/API_CONTRACT.md`
//! §8.2): a client-generated `draftId` that exists is overwritten in place, a
//! new one is created under that id, and an omitted id gets a server-assigned
//! one the client must send back on the next autosave. A draft id may not move
//! between accounts — that is a [`StoreError::Conflict`].
//!
//! The change-log payload carries identity and stamps only, never the message
//! body or attachment bytes (the `drafts` row itself keeps the snapshot).
//! Every write appends exactly one `change_log` row (AC-M1-21).
//!
//! Functions take `&Connection` so they compose with [`Db::read`] and
//! [`Db::transaction`]; a write MUST run inside `Db::transaction`.
//!
//! [`Db::read`]: crate::db::Db::read
//! [`Db::transaction`]: crate::db::Db::transaction

use chrono::{SecondsFormat, Utc};
use rusqlite::{Connection, Row, params};
use uuid::Uuid;

use mc_shared::domain::{Draft, OutgoingMessage};

use crate::change_log::{self, Op};
use crate::db::{Result, StoreError};

/// Change-log entity name for draft rows.
const ENTITY: &str = "drafts";

/// Current UTC time in the store's timestamp format.
fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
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

fn parse_message(json: &str) -> Result<OutgoingMessage> {
    serde_json::from_str(json)
        .map_err(|error| StoreError::Data(format!("draft message_json is invalid: {error}")))
}

fn from_row(row: &Row<'_>) -> Result<Draft> {
    Ok(Draft {
        id: row.get("id")?,
        account_id: row.get("account_id")?,
        saved_at: row.get("saved_at")?,
        message: parse_message(&row.get::<_, String>("message_json")?)?,
    })
}

fn payload(draft: &Draft) -> String {
    serde_json::json!({
        "id": &draft.id,
        "accountId": &draft.account_id,
        "savedAt": &draft.saved_at,
    })
    .to_string()
}

/// Reads one draft by id.
///
/// # Errors
///
/// Returns [`StoreError::Data`] when the stored JSON is not a valid
/// [`OutgoingMessage`], and [`StoreError::Sqlite`] when the row cannot be read.
pub fn get(conn: &Connection, id: &str) -> Result<Option<Draft>> {
    let mut statement = conn.prepare("SELECT * FROM drafts WHERE id = ?1")?;
    let mut rows = statement.query([id])?;
    match rows.next()? {
        Some(row) => Ok(Some(from_row(row)?)),
        None => Ok(None),
    }
}

/// Lists drafts newest-first (`saved_at DESC, id ASC`), optionally scoped to
/// one account.
///
/// # Errors
///
/// Returns [`StoreError::Data`] for an invalid stored snapshot and
/// [`StoreError::Sqlite`] when the rows cannot be read.
pub fn list(conn: &Connection, account_id: Option<&str>) -> Result<Vec<Draft>> {
    let mut drafts = Vec::new();
    match account_id {
        Some(account_id) => {
            let mut statement = conn.prepare(
                "SELECT * FROM drafts WHERE account_id = ?1 ORDER BY saved_at DESC, id ASC",
            )?;
            let mut rows = statement.query([account_id])?;
            while let Some(row) = rows.next()? {
                drafts.push(from_row(row)?);
            }
        }
        None => {
            let mut statement =
                conn.prepare("SELECT * FROM drafts ORDER BY saved_at DESC, id ASC")?;
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                drafts.push(from_row(row)?);
            }
        }
    }
    Ok(drafts)
}

/// Creates or overwrites one draft snapshot (API §8.2 last-write-wins).
///
/// `draft_id` is the client-generated stable key; `None` assigns a new id.
/// A known id owned by another account is refused with
/// [`StoreError::Conflict`], and an unknown account with
/// [`StoreError::NotFound`].
///
/// # Errors
///
/// Returns [`StoreError::Data`] for a blank draft id or an unserialisable
/// message, [`StoreError::NotFound`] for an unknown account,
/// [`StoreError::Conflict`] for a cross-account overwrite, and
/// [`StoreError::Sqlite`] when the write fails.
pub fn save(
    conn: &Connection,
    account_id: &str,
    draft_id: Option<&str>,
    message: &OutgoingMessage,
) -> Result<Draft> {
    ensure_account(conn, account_id)?;
    let draft_id = draft_id.map(str::trim).filter(|value| !value.is_empty());
    let message_json = serde_json::to_string(message).map_err(|error| {
        StoreError::Data(format!("draft message cannot be serialised: {error}"))
    })?;
    let now = now_iso();

    let existing = match draft_id {
        Some(id) => get(conn, id)?,
        None => None,
    };
    if let Some(current) = &existing
        && current.account_id != account_id
    {
        return Err(StoreError::Conflict(format!(
            "draft {} belongs to another account",
            current.id
        )));
    }

    let id = match (&existing, draft_id) {
        (Some(current), _) => current.id.clone(),
        (None, Some(id)) => id.to_owned(),
        (None, None) => Uuid::new_v4().to_string(),
    };
    match &existing {
        Some(current) => {
            conn.execute(
                "UPDATE drafts SET message_json = ?1, saved_at = ?2 WHERE id = ?3",
                params![&message_json, &now, &current.id],
            )?;
            let draft = Draft {
                id: current.id.clone(),
                account_id: current.account_id.clone(),
                saved_at: now,
                message: message.clone(),
            };
            change_log::append(conn, ENTITY, &id, Op::Update, &payload(&draft))?;
            Ok(draft)
        }
        None => {
            conn.execute(
                "INSERT INTO drafts (id, account_id, message_json, saved_at, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?4)",
                params![&id, account_id, &message_json, &now],
            )?;
            let draft = Draft {
                id: id.clone(),
                account_id: account_id.to_owned(),
                saved_at: now,
                message: message.clone(),
            };
            change_log::append(conn, ENTITY, &id, Op::Insert, &payload(&draft))?;
            Ok(draft)
        }
    }
}

/// Deletes a draft; the id becomes free for a later save (API §8.2).
///
/// Returns `false` for an unknown id.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the delete fails.
pub fn delete(conn: &Connection, id: &str) -> Result<bool> {
    let changed = conn.execute("DELETE FROM drafts WHERE id = ?1", [id])?;
    if changed == 0 {
        return Ok(false);
    }
    change_log::append(
        conn,
        ENTITY,
        id,
        Op::Delete,
        &serde_json::json!({ "id": id }).to_string(),
    )?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::change_log::Entry;
    use crate::db::Db;
    use mc_shared::domain::{AttachmentPayload, ComposeMode};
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
            mode: ComposeMode::Reply,
            to: vec!["alice@example.com".to_owned()],
            cc: vec!["carol@example.com".to_owned()],
            bcc: Vec::new(),
            subject: subject.to_owned(),
            body_text: "正文".to_owned(),
            body_html: Some("<p>正文</p>".to_owned()),
            attachments: vec![AttachmentPayload {
                filename: "a.txt".to_owned(),
                mime_type: "text/plain".to_owned(),
                size: 3,
                data_base64: "aGk=".to_owned(),
            }],
            include_signature: true,
            reply_to_email_id: Some("m1".to_owned()),
        }
    }

    #[test]
    fn save_assigns_an_id_then_overwrites_the_same_row() {
        let db = store();
        seed(&db);
        let created = db
            .transaction(|tx| save(tx, ACCOUNT, None, &outgoing("first")))
            .expect("create");
        assert_eq!(created.account_id, ACCOUNT);
        assert_eq!(created.message.subject, "first");
        assert_eq!(created.id.len(), 36, "a UUID was assigned");

        let saved = db
            .transaction(|tx| save(tx, ACCOUNT, Some(&created.id), &outgoing("second")))
            .expect("overwrite");
        assert_eq!(saved.id, created.id, "the client key keeps its identity");
        assert_eq!(saved.message.subject, "second");

        let rows: i64 = db
            .read(|conn| Ok(conn.query_row("SELECT COUNT(*) FROM drafts", [], |row| row.get(0))?))
            .expect("count");
        assert_eq!(rows, 1);
        let stored = db
            .read(|conn| get(conn, &created.id))
            .expect("get")
            .expect("draft");
        assert_eq!(stored.message.subject, "second");

        let entries = log(&db);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].op, Op::Insert);
        assert_eq!(entries[1].op, Op::Update);
        assert!(
            !entries[1].payload.contains("正文"),
            "the change log never carries the body"
        );
        assert!(entries[1].payload.contains("\"id\""));
    }

    #[test]
    fn an_omitted_id_creates_an_independent_draft() {
        let db = store();
        seed(&db);
        let first = db
            .transaction(|tx| save(tx, ACCOUNT, None, &outgoing("one")))
            .expect("first");
        let second = db
            .transaction(|tx| save(tx, ACCOUNT, None, &outgoing("two")))
            .expect("second");
        assert_ne!(first.id, second.id);
        let rows = db.read(|conn| list(conn, None)).expect("list");
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn a_draft_id_from_another_account_is_a_conflict() {
        let db = store();
        seed(&db);
        let created = db
            .transaction(|tx| save(tx, ACCOUNT, None, &outgoing("mine")))
            .expect("create");

        let error = db
            .transaction(|tx| save(tx, OTHER_ACCOUNT, Some(&created.id), &outgoing("theirs")))
            .expect_err("cross-account overwrite");
        assert!(
            matches!(error, StoreError::Conflict(_)),
            "unexpected: {error}"
        );

        let stored = db
            .read(|conn| get(conn, &created.id))
            .expect("get")
            .expect("draft");
        assert_eq!(stored.account_id, ACCOUNT);
        assert_eq!(stored.message.subject, "mine");
    }

    #[test]
    fn an_unknown_account_is_not_found() {
        let db = store();
        seed(&db);
        let error = db
            .transaction(|tx| save(tx, "missing", None, &outgoing("x")))
            .expect_err("unknown account");
        assert!(
            matches!(error, StoreError::NotFound(_)),
            "unexpected: {error}"
        );
        assert!(log(&db).is_empty());
    }

    #[test]
    fn list_orders_by_saved_at_then_id_and_filters_accounts() {
        let db = store();
        seed(&db);
        let first = db
            .transaction(|tx| save(tx, ACCOUNT, None, &outgoing("first")))
            .expect("first");
        let second = db
            .transaction(|tx| save(tx, ACCOUNT, None, &outgoing("second")))
            .expect("second");
        db.transaction(|tx| {
            tx.execute(
                "UPDATE drafts SET saved_at = '2026-11-12T01:00:00.000Z' WHERE id = ?1",
                [&first.id],
            )?;
            tx.execute(
                "UPDATE drafts SET saved_at = '2026-11-12T02:00:00.000Z' WHERE id = ?1",
                [&second.id],
            )?;
            Ok(())
        })
        .expect("pin stamps");
        let other = db
            .transaction(|tx| save(tx, OTHER_ACCOUNT, None, &outgoing("other")))
            .expect("other account");

        let mine = db
            .read(|conn| list(conn, Some(ACCOUNT)))
            .expect("list mine");
        assert_eq!(
            mine.iter().map(|draft| &draft.id).collect::<Vec<_>>(),
            [&second.id, &first.id]
        );
        let all = db.read(|conn| list(conn, None)).expect("list all");
        assert_eq!(all.len(), 3);
        assert!(all.iter().any(|draft| draft.id == other.id));
    }

    #[test]
    fn delete_removes_the_row_and_logs_it() {
        let db = store();
        seed(&db);
        let created = db
            .transaction(|tx| save(tx, ACCOUNT, None, &outgoing("bye")))
            .expect("create");
        assert!(
            db.transaction(|tx| delete(tx, &created.id))
                .expect("delete")
        );
        assert!(
            !db.transaction(|tx| delete(tx, &created.id))
                .expect("delete again")
        );
        assert!(
            db.read(|conn| get(conn, &created.id))
                .expect("get")
                .is_none()
        );
        assert_eq!(log(&db).last().expect("log").op, Op::Delete);
    }

    #[test]
    fn the_message_snapshot_round_trips_through_json() {
        let db = store();
        seed(&db);
        let message = outgoing("round trip");
        let created = db
            .transaction(|tx| save(tx, ACCOUNT, None, &message))
            .expect("create");
        assert_eq!(created.message, message);
        assert_eq!(created.message.attachments[0].data_base64, "aGk=");
        assert_eq!(created.message.mode, ComposeMode::Reply);
    }

    #[test]
    fn an_invalid_stored_snapshot_is_a_data_error() {
        let db = store();
        seed(&db);
        let created = db
            .transaction(|tx| save(tx, ACCOUNT, None, &outgoing("x")))
            .expect("create");
        db.transaction(|tx| {
            tx.execute(
                "UPDATE drafts SET message_json = '{\"mode\":\"bogus\"}' WHERE id = ?1",
                [&created.id],
            )?;
            Ok(())
        })
        .expect("corrupt row");
        let error = db
            .read(|conn| get(conn, &created.id))
            .expect_err("invalid snapshot");
        assert!(matches!(error, StoreError::Data(_)), "unexpected: {error}");
    }
}
