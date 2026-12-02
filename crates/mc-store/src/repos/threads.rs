//! Conversation threads repository: thread rows, membership, cached counts and
//! the join point for `References`/`In-Reply-To` assembly.
//!
//! A thread row is created once per root `Message-ID` ([`ensure`]); each message
//! points at it through `messages.thread_id` (the `References`/`In-Reply-To`
//! columns themselves live on `messages` and are read back with
//! [`crate::repos::mail::get`]). Assembly resolves the parent through
//! [`find_by_message_id`], assigns the child through [`assign_message`], and
//! the cached counters are refreshed by [`recount`].
//!
//! Every write appends exactly one `change_log` row (AC-M1-21); an unchanged
//! recount writes nothing so a repeated assembly pass is idempotent.
//!
//! Functions take `&Connection` so they compose with [`Db::read`] and
//! [`Db::transaction`]; a write MUST run inside `Db::transaction`.
//!
//! [`Db::read`]: crate::db::Db::read
//! [`Db::transaction`]: crate::db::Db::transaction

mod rfc;

pub use rfc::{attach_rfc, initialize_rfc};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use jiff::Timestamp;
use rusqlite::{Connection, Row, params};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::change_log::{self, Op};
use crate::db::{Result, StoreError};

/// Change-log entity name for thread rows.
const ENTITY: &str = "threads";

/// Change-log entity name for message membership updates.
const MESSAGE_ENTITY: &str = "messages";

/// Default row cap for [`list`].
pub const DEFAULT_LIST_LIMIT: u32 = 100;

/// A conversation thread with its cached counters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadRecord {
    /// Stable local id.
    pub id: String,
    /// Owning account.
    pub account_id: String,
    /// Root `Message-ID`, when assembly knew one.
    pub root_message_id: Option<String>,
    /// Display subject (the root message's subject).
    pub subject: String,
    /// Number of messages currently pointing at this thread.
    pub message_count: u32,
    /// Number of those messages still unread.
    pub unread_count: u32,
    /// Newest member's send stamp.
    pub last_message_at: Option<String>,
    /// User ignored the conversation.
    pub ignored: bool,
    /// Local insertion stamp.
    pub created_at: String,
    /// Last update stamp.
    pub updated_at: String,
}

/// Current UTC time in the store's timestamp format.
fn now_iso() -> String {
    format!("{:.3}", Timestamp::now())
}

fn to_u32(value: i64) -> u32 {
    u32::try_from(value).unwrap_or(0)
}

fn from_row(row: &Row<'_>) -> Result<ThreadRecord> {
    Ok(ThreadRecord {
        id: row.get("id")?,
        account_id: row.get("account_id")?,
        root_message_id: row.get("root_message_id")?,
        subject: row.get("subject")?,
        message_count: to_u32(row.get("message_count")?),
        unread_count: to_u32(row.get("unread_count")?),
        last_message_at: row.get("last_message_at")?,
        ignored: row.get::<_, i64>("ignored")? == 1,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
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

fn select_one(conn: &Connection, id: &str) -> Result<Option<ThreadRecord>> {
    let mut statement = conn.prepare("SELECT * FROM threads WHERE id = ?1")?;
    let mut rows = statement.query([id])?;
    match rows.next()? {
        Some(row) => Ok(Some(from_row(row)?)),
        None => Ok(None),
    }
}

fn payload(record: &ThreadRecord) -> String {
    serde_json::json!({
        "id": &record.id,
        "accountId": &record.account_id,
        "rootMessageId": &record.root_message_id,
        "subject": &record.subject,
        "messageCount": record.message_count,
        "unreadCount": record.unread_count,
        "lastMessageAt": &record.last_message_at,
        "ignored": record.ignored,
    })
    .to_string()
}

/// Reads one thread by id.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the row cannot be read.
pub fn get(conn: &Connection, id: &str) -> Result<Option<ThreadRecord>> {
    select_one(conn, id)
}

/// Finds a thread by its root `Message-ID` (the natural key used by
/// [`ensure`]).
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the row cannot be read.
pub fn find_by_root(
    conn: &Connection,
    account_id: &str,
    root_message_id: &str,
) -> Result<Option<ThreadRecord>> {
    let mut statement = conn.prepare(
        "SELECT * FROM threads
          WHERE account_id = ?1 AND root_message_id = ?2
          ORDER BY created_at ASC, id ASC
          LIMIT 1",
    )?;
    let mut rows = statement.query(params![account_id, root_message_id])?;
    match rows.next()? {
        Some(row) => Ok(Some(from_row(row)?)),
        None => Ok(None),
    }
}

/// Finds the thread that contains a message with `message_id` (or a thread
/// whose root is that id) — the lookup `References`/`In-Reply-To` assembly uses
/// to attach a reply to its parent conversation.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the rows cannot be read.
pub fn find_by_message_id(
    conn: &Connection,
    account_id: &str,
    message_id: &str,
) -> Result<Option<ThreadRecord>> {
    let message_id = message_id.trim();
    if message_id.is_empty() {
        return Ok(None);
    }
    let mut statement = conn.prepare(
        "SELECT t.* FROM threads t
          WHERE t.account_id = ?1
            AND (t.root_message_id = ?2
                 OR EXISTS (SELECT 1 FROM messages m
                             WHERE m.thread_id = t.id AND m.message_id = ?2))
          ORDER BY t.created_at ASC, t.id ASC
          LIMIT 1",
    )?;
    let mut rows = statement.query(params![account_id, message_id])?;
    match rows.next()? {
        Some(row) => Ok(Some(from_row(row)?)),
        None => Ok(None),
    }
}

/// Resolves the thread a message belongs to from its own threading headers:
/// `References` (RFC 5322 order, newest last) and `In-Reply-To`.
///
/// `In-Reply-To` is tried first and the `References` chain is walked
/// newest-to-oldest, so the nearest known ancestor wins even when older
/// references belong to a thread this store has not seen. `None` means the
/// message starts a conversation.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the lookups fail.
pub fn thread_for_references(
    conn: &Connection,
    account_id: &str,
    in_reply_to: Option<&str>,
    references: &[String],
) -> Result<Option<ThreadRecord>> {
    if let Some(parent) = in_reply_to
        && let Some(thread) = find_by_message_id(conn, account_id, parent)?
    {
        return Ok(Some(thread));
    }
    for parent in references.iter().rev() {
        if let Some(thread) = find_by_message_id(conn, account_id, parent)? {
            return Ok(Some(thread));
        }
    }
    Ok(None)
}

/// Returns the thread whose root is `root_message_id`, creating it when absent.
///
/// With a root id the call is idempotent (one thread per root per account);
/// with `None` a fresh thread is always created, because there is no natural
/// key to deduplicate against.
///
/// # Errors
///
/// Returns [`StoreError::NotFound`] for an unknown account and
/// [`StoreError::Sqlite`] when the write fails.
pub fn ensure(
    conn: &Connection,
    account_id: &str,
    root_message_id: Option<&str>,
    subject: &str,
) -> Result<ThreadRecord> {
    ensure_account(conn, account_id)?;
    let root_message_id = root_message_id
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let Some(root) = root_message_id
        && let Some(existing) = find_by_root(conn, account_id, root)?
    {
        return Ok(existing);
    }

    insert_thread(
        conn,
        Uuid::new_v4().to_string(),
        account_id,
        root_message_id,
        subject,
    )
}

/// Resolves an RFC reply to an existing ancestor thread or creates its root thread.
///
/// # Errors
/// Returns a store error if the thread lookup or creation fails.
pub fn ensure_for_reply(
    conn: &Connection,
    account_id: &str,
    parent_id: &str,
    references: &[String],
    subject: &str,
) -> Result<ThreadRecord> {
    if let Some(existing) = thread_for_references(conn, account_id, Some(parent_id), references)? {
        return Ok(existing);
    }
    let root = references.first().map_or(parent_id, String::as_str);
    ensure(conn, account_id, Some(root), subject)
}

/// Resolves an opaque provider conversation to a stable local thread per account.
/// The provider identifier does not occupy the RFC Message-ID namespace.
///
/// # Errors
/// Returns a store error for an unknown account, an identity conflict, or a failed write.
pub fn ensure_provider(
    conn: &Connection,
    account_id: &str,
    provider: &str,
    conversation_id: &str,
    subject: &str,
) -> Result<ThreadRecord> {
    let mut key = Sha256::new();
    for part in [account_id, provider, conversation_id] {
        key.update(part.len().to_string());
        key.update(b":");
        key.update(part);
    }
    let id = format!("provider-thread:{}", URL_SAFE_NO_PAD.encode(key.finalize()));
    if let Some(existing) = select_one(conn, &id)? {
        if existing.account_id != account_id {
            return Err(StoreError::Conflict(
                "provider thread account mismatch".to_owned(),
            ));
        }
        return Ok(existing);
    }
    ensure_account(conn, account_id)?;
    insert_thread(conn, id, account_id, None, subject)
}

fn insert_thread(
    conn: &Connection,
    id: String,
    account_id: &str,
    root_message_id: Option<&str>,
    subject: &str,
) -> Result<ThreadRecord> {
    let record = ThreadRecord {
        id,
        account_id: account_id.to_owned(),
        root_message_id: root_message_id.map(str::to_owned),
        subject: subject.trim().to_owned(),
        message_count: 0,
        unread_count: 0,
        last_message_at: None,
        ignored: false,
        created_at: now_iso(),
        updated_at: now_iso(),
    };
    conn.execute(
        "INSERT INTO threads
             (id, account_id, root_message_id, subject, message_count, unread_count,
              last_message_at, ignored, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, 0, 0, NULL, 0, ?5, ?5)",
        params![
            &record.id,
            &record.account_id,
            record.root_message_id.as_deref(),
            &record.subject,
            &record.created_at,
        ],
    )?;
    change_log::append(conn, ENTITY, &record.id, Op::Insert, &payload(&record))?;
    Ok(record)
}

/// Points one message at a thread and refreshes the thread's cached counters.
///
/// Returns `false` for an unknown message or thread; an already-assigned
/// message is a no-op.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the write fails.
pub fn assign_message(conn: &Connection, thread_id: &str, message_id: &str) -> Result<bool> {
    let Some(thread) = select_one(conn, thread_id)? else {
        return Ok(false);
    };
    let mut statement =
        conn.prepare("SELECT thread_id FROM messages WHERE id = ?1 AND account_id = ?2")?;
    let mut rows = statement.query(params![message_id, thread.account_id])?;
    let Some(row) = rows.next()? else {
        return Ok(false);
    };
    let current: Option<String> = row.get(0)?;
    if current.as_deref() == Some(thread_id) {
        return Ok(true);
    }
    let now = now_iso();
    conn.execute(
        "UPDATE messages SET thread_id = ?1, updated_at = ?2 WHERE id = ?3",
        params![thread_id, &now, message_id],
    )?;
    change_log::append(
        conn,
        MESSAGE_ENTITY,
        message_id,
        Op::Update,
        &serde_json::json!({ "id": message_id, "threadId": thread_id }).to_string(),
    )?;
    recount(conn, thread_id)?;
    if let Some(previous) = current {
        recount(conn, &previous)?;
    }
    Ok(true)
}

/// Recomputes `message_count`, `unread_count` and `last_message_at` from the
/// messages currently pointing at the thread; an unchanged result writes
/// nothing, so repeated assembly is idempotent.
///
/// Returns `None` for an unknown thread.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the aggregate or write fails.
pub fn recount(conn: &Connection, thread_id: &str) -> Result<Option<ThreadRecord>> {
    let Some(current) = select_one(conn, thread_id)? else {
        return Ok(None);
    };
    let (count, unread, last): (i64, i64, Option<String>) = conn.query_row(
        "SELECT COUNT(*),
                COALESCE(SUM(CASE WHEN is_read = 0 THEN 1 ELSE 0 END), 0),
                MAX(sent_at)
           FROM messages WHERE thread_id = ?1",
        [thread_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let message_count = to_u32(count);
    let unread_count = to_u32(unread);
    if message_count == current.message_count
        && unread_count == current.unread_count
        && last == current.last_message_at
    {
        return Ok(Some(current));
    }

    let now = now_iso();
    conn.execute(
        "UPDATE threads
            SET message_count = ?1, unread_count = ?2, last_message_at = ?3, updated_at = ?4
          WHERE id = ?5",
        params![
            i64::from(message_count),
            i64::from(unread_count),
            &last,
            &now,
            thread_id
        ],
    )?;
    let updated = ThreadRecord {
        message_count,
        unread_count,
        last_message_at: last,
        updated_at: now,
        ..current
    };
    change_log::append(conn, ENTITY, thread_id, Op::Update, &payload(&updated))?;
    Ok(Some(updated))
}

/// Sets the user's ignored marker; an unchanged value writes nothing.
///
/// Returns `None` for an unknown thread.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the write fails.
pub fn set_ignored(
    conn: &Connection,
    thread_id: &str,
    ignored: bool,
) -> Result<Option<ThreadRecord>> {
    let Some(current) = select_one(conn, thread_id)? else {
        return Ok(None);
    };
    if current.ignored == ignored {
        return Ok(Some(current));
    }
    let now = now_iso();
    conn.execute(
        "UPDATE threads SET ignored = ?1, updated_at = ?2 WHERE id = ?3",
        params![ignored, &now, thread_id],
    )?;
    let updated = ThreadRecord {
        ignored,
        updated_at: now,
        ..current
    };
    change_log::append(conn, ENTITY, thread_id, Op::Update, &payload(&updated))?;
    Ok(Some(updated))
}

/// Lists threads, newest activity first (`NULL` last activity sorts last).
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the rows cannot be read.
pub fn list(
    conn: &Connection,
    account_id: Option<&str>,
    limit: Option<u32>,
) -> Result<Vec<ThreadRecord>> {
    let limit = i64::from(limit.unwrap_or(DEFAULT_LIST_LIMIT).clamp(1, 1_000));
    let mut records = Vec::new();
    match account_id {
        Some(account_id) => {
            let mut statement = conn.prepare(
                "SELECT * FROM threads WHERE account_id = ?1
                  ORDER BY last_message_at DESC, id ASC LIMIT ?2",
            )?;
            let mut rows = statement.query(params![account_id, limit])?;
            while let Some(row) = rows.next()? {
                records.push(from_row(row)?);
            }
        }
        None => {
            let mut statement = conn
                .prepare("SELECT * FROM threads ORDER BY last_message_at DESC, id ASC LIMIT ?1")?;
            let mut rows = statement.query([limit])?;
            while let Some(row) = rows.next()? {
                records.push(from_row(row)?);
            }
        }
    }
    Ok(records)
}

/// Deletes a thread row; its messages keep existing with `thread_id = NULL`
/// (the schema's `ON DELETE SET NULL`).
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the delete fails.
pub fn delete(conn: &Connection, thread_id: &str) -> Result<bool> {
    let changed = conn.execute("DELETE FROM threads WHERE id = ?1", [thread_id])?;
    if changed == 0 {
        return Ok(false);
    }
    change_log::append(
        conn,
        ENTITY,
        thread_id,
        Op::Delete,
        &serde_json::json!({ "id": thread_id }).to_string(),
    )?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::change_log::Entry;
    use crate::db::Db;
    use rusqlite::params;

    const ACCOUNT: &str = "acc-1";
    const OTHER_ACCOUNT: &str = "acc-2";
    const FOLDER: &str = "fld-inbox";
    const NOW: &str = "2026-11-12T00:00:00.000Z";

    fn store() -> Db {
        Db::open_in_memory().expect("in-memory store")
    }

    fn seed(db: &Db) {
        db.transaction(|tx| {
            tx.execute(
                "INSERT INTO accounts (id, provider, label, email, config_json, created_at, updated_at)
                 VALUES (?1, 'imap', 'work', 'me@example.com', '{}', ?2, ?2)",
                params![ACCOUNT, NOW],
            )?;
            tx.execute(
                "INSERT INTO accounts (id, provider, label, email, config_json, created_at, updated_at)
                 VALUES (?1, 'imap', 'other', 'other@example.com', '{}', ?2, ?2)",
                params![OTHER_ACCOUNT, NOW],
            )?;
            tx.execute(
                "INSERT INTO folders
                     (id, account_id, path, name, role, created_at, updated_at)
                 VALUES (?1, ?2, 'INBOX', 'INBOX', 'inbox', ?3, ?3)",
                params![FOLDER, ACCOUNT, NOW],
            )?;
            Ok(())
        })
        .expect("seed account and folder");
    }

    /// Inserts a bare message row; the repository under test only needs the
    /// thread membership and the columns [`recount`] aggregates.
    fn insert_message(
        db: &Db,
        id: &str,
        message_id: &str,
        sent_at: &str,
        is_read: bool,
        thread_id: Option<&str>,
    ) {
        db.transaction(|tx| {
            tx.execute(
                "INSERT INTO messages
                     (id, account_id, folder_id, thread_id, remote_key, message_id,
                      sent_at, is_read, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
                params![
                    id,
                    ACCOUNT,
                    FOLDER,
                    thread_id,
                    format!("imap:INBOX:1:{id}"),
                    message_id,
                    sent_at,
                    is_read,
                    NOW
                ],
            )?;
            Ok(())
        })
        .expect("insert message");
    }

    fn log(db: &Db) -> Vec<Entry> {
        db.read(|conn| change_log::entries_since(conn, 0, 500))
            .expect("change log")
    }

    #[test]
    fn ensure_is_idempotent_per_root_message_id() {
        let db = store();
        seed(&db);
        let first = db
            .transaction(|tx| ensure(tx, ACCOUNT, Some("<root@example.com>"), "Weekly sync"))
            .expect("first ensure");
        let again = db
            .transaction(|tx| {
                ensure(
                    tx,
                    ACCOUNT,
                    Some(" <root@example.com> "),
                    "A subject cannot change the thread",
                )
            })
            .expect("second ensure");

        assert_eq!(again.id, first.id, "one thread per root per account");
        let threads: i64 = db
            .read(|conn| Ok(conn.query_row("SELECT COUNT(*) FROM threads", [], |row| row.get(0))?))
            .expect("count");
        assert_eq!(threads, 1);
        assert_eq!(log(&db).len(), 1);
        assert_eq!(log(&db)[0].entity, "threads");
        assert_eq!(log(&db)[0].op, Op::Insert);
    }

    #[test]
    fn ensure_without_a_root_always_creates_a_thread() {
        let db = store();
        seed(&db);
        let first = db
            .transaction(|tx| ensure(tx, ACCOUNT, None, "no root"))
            .expect("first");
        let second = db
            .transaction(|tx| ensure(tx, ACCOUNT, None, "no root"))
            .expect("second");
        assert_ne!(first.id, second.id);
        assert_eq!(first.root_message_id, None);
    }

    #[test]
    fn an_unknown_account_is_not_found() {
        let db = store();
        seed(&db);
        let error = db
            .transaction(|tx| ensure(tx, "missing", Some("<root@example.com>"), "x"))
            .expect_err("unknown account");
        assert!(
            matches!(error, StoreError::NotFound(_)),
            "unexpected: {error}"
        );
    }

    #[test]
    fn assign_message_links_the_child_and_refreshes_the_counts() {
        let db = store();
        seed(&db);
        insert_message(
            &db,
            "m1",
            "<a@example.com>",
            "2026-11-12T01:00:00.000Z",
            false,
            None,
        );
        insert_message(
            &db,
            "m2",
            "<b@example.com>",
            "2026-11-12T02:00:00.000Z",
            true,
            None,
        );
        let thread = db
            .transaction(|tx| ensure(tx, ACCOUNT, Some("<a@example.com>"), "Thread"))
            .expect("thread");

        assert!(
            db.transaction(|tx| assign_message(tx, &thread.id, "m1"))
                .expect("assign first")
        );
        assert!(
            db.transaction(|tx| assign_message(tx, &thread.id, "m2"))
                .expect("assign second")
        );
        let stored = db
            .read(|conn| get(conn, &thread.id))
            .expect("get")
            .expect("thread");
        assert_eq!(stored.message_count, 2);
        assert_eq!(stored.unread_count, 1);
        assert_eq!(
            stored.last_message_at.as_deref(),
            Some("2026-11-12T02:00:00.000Z")
        );

        // Re-assigning the same message is a no-op.
        let before = log(&db).len();
        assert!(
            db.transaction(|tx| assign_message(tx, &thread.id, "m2"))
                .expect("idempotent assign")
        );
        assert_eq!(log(&db).len(), before);

        let entries = log(&db);
        assert!(
            entries
                .iter()
                .any(|entry| entry.entity == "messages" && entry.entity_id == "m1")
        );
        assert!(
            entries
                .iter()
                .any(|entry| entry.entity == "threads" && entry.op == Op::Update)
        );
    }

    #[test]
    fn assign_message_returns_false_for_unknown_inputs() {
        let db = store();
        seed(&db);
        insert_message(&db, "m1", "<a@example.com>", NOW, false, None);
        let thread = db
            .transaction(|tx| ensure(tx, ACCOUNT, Some("<root@example.com>"), "t"))
            .expect("thread");
        assert!(
            !db.transaction(|tx| assign_message(tx, "missing-thread", "m1"))
                .expect("unknown thread")
        );
        assert!(
            !db.transaction(|tx| assign_message(tx, &thread.id, "missing-message"))
                .expect("unknown message")
        );
    }

    #[test]
    fn recount_is_idempotent_and_reads_unread_members() {
        let db = store();
        seed(&db);
        let thread = db
            .transaction(|tx| ensure(tx, ACCOUNT, Some("<root@example.com>"), "t"))
            .expect("thread");
        insert_message(
            &db,
            "m1",
            "<a@example.com>",
            "2026-11-12T01:00:00.000Z",
            false,
            Some(&thread.id),
        );
        insert_message(
            &db,
            "m2",
            "<b@example.com>",
            "2026-11-12T03:00:00.000Z",
            false,
            Some(&thread.id),
        );
        insert_message(
            &db,
            "m3",
            "<c@example.com>",
            "2026-11-12T02:00:00.000Z",
            true,
            Some(&thread.id),
        );

        let recounted = db
            .transaction(|tx| recount(tx, &thread.id))
            .expect("recount")
            .expect("thread");
        assert_eq!(recounted.message_count, 3);
        assert_eq!(recounted.unread_count, 2);
        assert_eq!(
            recounted.last_message_at.as_deref(),
            Some("2026-11-12T03:00:00.000Z")
        );

        let before = log(&db).len();
        let again = db
            .transaction(|tx| recount(tx, &thread.id))
            .expect("recount again")
            .expect("thread");
        assert_eq!(again.message_count, 3);
        assert_eq!(
            log(&db).len(),
            before,
            "an unchanged recount writes nothing"
        );

        assert!(
            db.transaction(|tx| recount(tx, "missing"))
                .expect("unknown thread")
                .is_none()
        );
    }

    #[test]
    fn find_by_message_id_resolves_the_containing_thread() {
        let db = store();
        seed(&db);
        insert_message(&db, "parent", "<parent@example.com>", NOW, false, None);
        let thread = db
            .transaction(|tx| ensure(tx, ACCOUNT, Some("<parent@example.com>"), "t"))
            .expect("thread");
        db.transaction(|tx| assign_message(tx, &thread.id, "parent"))
            .expect("assign");

        let by_root = db
            .read(|conn| find_by_message_id(conn, ACCOUNT, "<parent@example.com>"))
            .expect("by root")
            .expect("thread");
        assert_eq!(by_root.id, thread.id);

        // A reply that names the parent in In-Reply-To resolves through the
        // member's Message-ID as well.
        insert_message(&db, "reply", "<reply@example.com>", NOW, false, None);
        db.transaction(|tx| assign_message(tx, &thread.id, "reply"))
            .expect("assign reply");
        let by_member = db
            .read(|conn| find_by_message_id(conn, ACCOUNT, "<reply@example.com>"))
            .expect("by member")
            .expect("thread");
        assert_eq!(by_member.id, thread.id);

        assert!(
            db.read(|conn| find_by_message_id(conn, OTHER_ACCOUNT, "<reply@example.com>"))
                .expect("wrong account")
                .is_none()
        );
        assert!(
            db.read(|conn| find_by_message_id(conn, ACCOUNT, "  "))
                .expect("blank id")
                .is_none()
        );
    }

    #[test]
    fn set_ignored_writes_only_on_change() {
        let db = store();
        seed(&db);
        let thread = db
            .transaction(|tx| ensure(tx, ACCOUNT, Some("<root@example.com>"), "t"))
            .expect("thread");

        let ignored = db
            .transaction(|tx| set_ignored(tx, &thread.id, true))
            .expect("ignore")
            .expect("thread");
        assert!(ignored.ignored);
        assert_eq!(log(&db).len(), 2);

        db.transaction(|tx| set_ignored(tx, &thread.id, true))
            .expect("ignore again");
        assert_eq!(log(&db).len(), 2, "unchanged marker writes nothing");

        assert!(
            db.transaction(|tx| set_ignored(tx, "missing", true))
                .expect("unknown")
                .is_none()
        );
    }

    #[test]
    fn list_orders_by_recent_activity_and_filters_the_account() {
        let db = store();
        seed(&db);
        let quiet = db
            .transaction(|tx| ensure(tx, ACCOUNT, Some("<quiet@example.com>"), "quiet"))
            .expect("quiet");
        let busy = db
            .transaction(|tx| ensure(tx, ACCOUNT, Some("<busy@example.com>"), "busy"))
            .expect("busy");
        let other = db
            .transaction(|tx| ensure(tx, OTHER_ACCOUNT, Some("<other@example.com>"), "other"))
            .expect("other");
        insert_message(
            &db,
            "m1",
            "<a@example.com>",
            "2026-11-12T01:00:00.000Z",
            false,
            Some(&quiet.id),
        );
        insert_message(
            &db,
            "m2",
            "<b@example.com>",
            "2026-11-12T05:00:00.000Z",
            false,
            Some(&busy.id),
        );
        db.transaction(|tx| recount(tx, &quiet.id))
            .expect("recount quiet");
        db.transaction(|tx| recount(tx, &busy.id))
            .expect("recount busy");

        let rows = db
            .read(|conn| list(conn, Some(ACCOUNT), Some(10)))
            .expect("list");
        assert_eq!(
            rows.iter().map(|row| &row.id).collect::<Vec<_>>(),
            [&busy.id, &quiet.id]
        );

        let all = db
            .read(|conn| list(conn, None, Some(10)))
            .expect("list all");
        assert_eq!(all.len(), 3);
        assert!(all.iter().any(|row| row.id == other.id));

        let capped = db
            .read(|conn| list(conn, Some(ACCOUNT), Some(1)))
            .expect("capped");
        assert_eq!(capped.len(), 1);
    }

    #[test]
    fn references_resolve_the_nearest_known_parent_thread() {
        let db = store();
        seed(&db);
        insert_message(&db, "parent", "<parent@example.com>", NOW, false, None);
        let thread = db
            .transaction(|tx| ensure(tx, ACCOUNT, Some("<parent@example.com>"), "t"))
            .expect("thread");
        db.transaction(|tx| assign_message(tx, &thread.id, "parent"))
            .expect("assign");

        let references = vec![
            "<unknown-root@example.com>".to_owned(),
            "<parent@example.com>".to_owned(),
        ];
        let by_in_reply_to = db
            .read(|conn| thread_for_references(conn, ACCOUNT, Some("<parent@example.com>"), &[]))
            .expect("by in-reply-to")
            .expect("thread");
        assert_eq!(by_in_reply_to.id, thread.id);

        let by_references = db
            .read(|conn| thread_for_references(conn, ACCOUNT, None, &references))
            .expect("by references")
            .expect("thread");
        assert_eq!(by_references.id, thread.id);

        assert!(
            db.read(|conn| {
                thread_for_references(
                    conn,
                    ACCOUNT,
                    Some("<nobody@example.com>"),
                    &references[..1],
                )
            })
            .expect("unknown parents")
            .is_none()
        );
    }

    #[test]
    fn delete_clears_the_members_membership() {
        let db = store();
        seed(&db);
        insert_message(&db, "m1", "<a@example.com>", NOW, false, None);
        let thread = db
            .transaction(|tx| ensure(tx, ACCOUNT, Some("<root@example.com>"), "t"))
            .expect("thread");
        db.transaction(|tx| assign_message(tx, &thread.id, "m1"))
            .expect("assign");

        assert!(
            db.transaction(|tx| super::delete(tx, &thread.id))
                .expect("delete")
        );
        assert!(
            !db.transaction(|tx| super::delete(tx, &thread.id))
                .expect("delete again")
        );

        let thread_id: Option<String> = db
            .read(|conn| {
                Ok(conn.query_row(
                    "SELECT thread_id FROM messages WHERE id = 'm1'",
                    [],
                    |row| row.get(0),
                )?)
            })
            .expect("message row");
        assert_eq!(thread_id, None, "messages survive with a null thread");
        assert_eq!(log(&db).last().expect("log").op, Op::Delete);
    }
}
