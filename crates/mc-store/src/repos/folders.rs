//! Folder repository with Thunderbird special-use roles.
//!
//! A folder row carries the provider-native path, the special-use role the UI
//! pins (`inbox`, `sent`, `drafts`, `trash`, `junk`, `archive`, `other`) and the
//! server-reported unread count. Writes are idempotent: an upsert that matches
//! the stored role and unread count writes nothing, so a sync that re-reports
//! the same folder leaves both the row and the change log untouched.
//!
//! Deleting a folder is a cascade in the schema (`messages.folder_id ->
//! folders.id`, and onward to attachments / tags / categories / todos); like
//! the account path, every cascaded row is selected first and logged with
//! `op=delete`, so a folder-set shrink can never drop mail off the sync seam
//! (AC-M1-21).
//!
//! The schema accepts two extra role spellings the shared [`FolderRole`] does
//! not model (`templates`, `outbox`) plus `none`; they read back as
//! [`FolderRole::Other`] and are stored as `none` when written.
//!
//! Functions take `&Connection` so they compose with [`Db::read`] and
//! [`Db::transaction`]; a write MUST run inside `Db::transaction`.
//!
//! [`Db::read`]: crate::db::Db::read
//! [`Db::transaction`]: crate::db::Db::transaction

mod management;
mod pending;

pub use management::*;
pub use pending::*;

use jiff::Timestamp;
use std::collections::BTreeMap;

use rusqlite::{Connection, Row, params};
use uuid::Uuid;

use mc_shared::domain::{Folder, FolderRole};

use crate::change_log::{self, Op};
use crate::db::{Result, StoreError};

/// Change-log entity name for folder rows.
const ENTITY: &str = "folders";

const COLUMNS: &str = "id, account_id, path, name, role, unread_count, total_count,
                       is_favorite, search_enabled, uidvalidity, last_sync_at,
                       sort_order, created_at, updated_at, parent_id,
                       hierarchy_delimiter, threaded, search_override";

/// One folder row, including the columns the M1 API does not expose yet
/// (favourites, per-folder search, UIDVALIDITY, sort order).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderRecord {
    /// Stable id.
    pub id: String,
    /// Owning account id.
    pub account_id: String,
    /// Provider-native path.
    pub path: String,
    /// Display name derived from the path on insert.
    pub name: String,
    /// Special-use role.
    pub role: FolderRole,
    /// Server-reported unread count.
    pub unread: u32,
    /// Server-reported total message count (kept by the sync lane).
    pub total: u32,
    /// Thunderbird-style favourite pin.
    pub is_favorite: bool,
    /// Whether the folder participates in search.
    pub search_enabled: bool,
    /// Local id of the provider-reported real parent.
    pub parent_id: Option<String>,
    /// Provider-supplied path separator, when paths encode hierarchy.
    pub hierarchy_delimiter: Option<String>,
    /// Whether the mailbox projects conversation rows by default.
    pub threaded: bool,
    /// Explicit M2 search preference. `None` follows the folder role default.
    pub search_override: Option<bool>,
    /// IMAP UIDVALIDITY, when the provider reported one.
    pub uidvalidity: Option<i64>,
    /// Last successful folder sync stamp.
    pub last_sync_at: Option<String>,
    /// Explicit display order.
    pub sort_order: i64,
    /// ISO 8601 creation stamp.
    pub created_at: String,
    /// ISO 8601 update stamp.
    pub updated_at: String,
}

impl FolderRecord {
    /// The API-facing projection (`GET /api/folders` returns [`Folder`]).
    #[must_use]
    pub fn to_folder(&self) -> Folder {
        Folder {
            account_id: self.account_id.clone(),
            path: self.path.clone(),
            role: self.role,
            unread: self.unread,
        }
    }
}

/// Current UTC time in the store's timestamp format.
fn now_iso() -> String {
    format!("{:.3}", Timestamp::now())
}

/// The schema's `folders.role` spelling for a shared role.
fn role_to_db(role: FolderRole) -> &'static str {
    match role {
        FolderRole::Inbox => "inbox",
        FolderRole::Sent => "sent",
        FolderRole::Drafts => "drafts",
        FolderRole::Trash => "trash",
        FolderRole::Archive => "archive",
        FolderRole::Junk => "junk",
        FolderRole::Other => "none",
    }
}

/// The shared role for a stored spelling; unknown values degrade to `Other`.
fn role_from_db(role: &str) -> FolderRole {
    match role {
        "inbox" => FolderRole::Inbox,
        "sent" => FolderRole::Sent,
        "drafts" => FolderRole::Drafts,
        "trash" => FolderRole::Trash,
        "archive" => FolderRole::Archive,
        "junk" => FolderRole::Junk,
        _ => FolderRole::Other,
    }
}

/// The wire spelling of a role (the change-log payload keeps API vocabulary).
fn role_wire(role: FolderRole) -> &'static str {
    match role {
        FolderRole::Inbox => "inbox",
        FolderRole::Sent => "sent",
        FolderRole::Drafts => "drafts",
        FolderRole::Trash => "trash",
        FolderRole::Archive => "archive",
        FolderRole::Junk => "junk",
        FolderRole::Other => "other",
    }
}

/// Display name for a provider path: its last `/` segment, or the whole path
/// when that segment is empty.
fn name_from_path(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path).trim();
    if name.is_empty() {
        path.to_owned()
    } else {
        name.to_owned()
    }
}

fn from_row(row: &Row<'_>) -> Result<FolderRecord> {
    Ok(FolderRecord {
        id: row.get("id")?,
        account_id: row.get("account_id")?,
        path: row.get("path")?,
        name: row.get("name")?,
        role: role_from_db(&row.get::<_, String>("role")?),
        unread: u32::try_from(row.get::<_, i64>("unread_count")?).unwrap_or(0),
        total: u32::try_from(row.get::<_, i64>("total_count")?).unwrap_or(0),
        is_favorite: row.get::<_, i64>("is_favorite")? == 1,
        search_enabled: row.get::<_, i64>("search_enabled")? == 1,
        parent_id: row.get("parent_id")?,
        hierarchy_delimiter: row.get("hierarchy_delimiter")?,
        threaded: row.get("threaded")?,
        search_override: row.get("search_override")?,
        uidvalidity: row.get("uidvalidity")?,
        last_sync_at: row.get("last_sync_at")?,
        sort_order: row.get("sort_order")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

/// Change-log payload for a shared folder: no secrets, API vocabulary.
fn payload(folder: &Folder) -> String {
    serde_json::json!({
        "accountId": &folder.account_id,
        "path": &folder.path,
        "role": role_wire(folder.role),
        "unread": folder.unread,
    })
    .to_string()
}

fn record_payload(record: &FolderRecord) -> String {
    payload(&record.to_folder())
}

/// Reads one folder by its natural key (`account_id`, `path`).
fn query_one(conn: &Connection, account_id: &str, path: &str) -> Result<Option<FolderRecord>> {
    let sql = format!("SELECT {COLUMNS} FROM folders WHERE account_id = ?1 AND path = ?2");
    let mut statement = conn.prepare(&sql)?;
    let mut rows = statement.query(params![account_id, path])?;
    match rows.next()? {
        Some(row) => Ok(Some(from_row(row)?)),
        None => Ok(None),
    }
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

/// Lists an account's folders in provider-path order (`GET /api/folders`).
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the rows cannot be read.
pub fn list(conn: &Connection, account_id: &str) -> Result<Vec<Folder>> {
    Ok(list_records(conn, account_id)?
        .into_iter()
        .map(|record| record.to_folder())
        .collect())
}

/// Lists an account's folders as full rows, in provider-path order.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the rows cannot be read.
pub fn list_records(conn: &Connection, account_id: &str) -> Result<Vec<FolderRecord>> {
    let sql = format!("SELECT {COLUMNS} FROM folders WHERE account_id = ?1 ORDER BY path ASC");
    let mut statement = conn.prepare(&sql)?;
    let mut rows = statement.query([account_id])?;
    let mut records = Vec::new();
    while let Some(row) = rows.next()? {
        records.push(from_row(row)?);
    }
    Ok(records)
}

/// Reads one folder row by natural key.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the row cannot be read.
pub fn get(conn: &Connection, account_id: &str, path: &str) -> Result<Option<FolderRecord>> {
    query_one(conn, account_id, path)
}

/// Inserts a folder the store has not seen, or updates role/unread in place.
///
/// An upsert that matches the stored role and unread count is a no-op: it
/// writes no row and appends no change-log entry. Mutable display state that M1
/// does not model yet (`is_favorite`, `search_enabled`, `sort_order`, `total`,
/// `uidvalidity`) is preserved on update.
///
/// # Errors
///
/// Returns [`StoreError::NotFound`] when the account does not exist, and
/// [`StoreError::Sqlite`] when the write fails.
pub fn upsert(conn: &Connection, folder: &Folder) -> Result<FolderRecord> {
    ensure_account(conn, &folder.account_id)?;

    if let Some(existing) = query_one(conn, &folder.account_id, &folder.path)? {
        if existing.role == folder.role && existing.unread == folder.unread {
            return Ok(existing);
        }
        let now = now_iso();
        conn.execute(
            "UPDATE folders
                SET role = ?1, unread_count = ?2, updated_at = ?3
              WHERE id = ?4",
            params![
                role_to_db(folder.role),
                i64::from(folder.unread),
                &now,
                &existing.id
            ],
        )?;
        let updated = FolderRecord {
            role: folder.role,
            unread: folder.unread,
            updated_at: now,
            ..existing
        };
        change_log::append(conn, ENTITY, &updated.id, Op::Update, &payload(folder))?;
        return Ok(updated);
    }

    let id = Uuid::new_v4().to_string();
    let now = now_iso();
    conn.execute(
        "INSERT INTO folders
                (id, account_id, path, name, role, unread_count, total_count,
                 is_favorite, search_enabled, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0, 1, ?7, ?7)",
        params![
            &id,
            &folder.account_id,
            &folder.path,
            name_from_path(&folder.path),
            role_to_db(folder.role),
            i64::from(folder.unread),
            &now
        ],
    )?;
    change_log::append(conn, ENTITY, &id, Op::Insert, &payload(folder))?;

    Ok(FolderRecord {
        id,
        account_id: folder.account_id.clone(),
        path: folder.path.clone(),
        name: name_from_path(&folder.path),
        role: folder.role,
        unread: folder.unread,
        total: 0,
        is_favorite: false,
        search_enabled: true,
        parent_id: None,
        hierarchy_delimiter: None,
        threaded: true,
        search_override: None,
        uidvalidity: None,
        last_sync_at: None,
        sort_order: 0,
        created_at: now.clone(),
        updated_at: now,
    })
}

/// Change-log payload for a row removed by the folder cascade.
fn cascade_payload(id: &str, folder: &FolderRecord) -> String {
    serde_json::json!({
        "id": id,
        "accountId": &folder.account_id,
        "folderId": &folder.id,
        "path": &folder.path,
    })
    .to_string()
}

/// Appends one `delete` row per id produced by `sql` (whose single `?1` is the
/// folder id being removed).
fn log_ids(conn: &Connection, entity: &str, sql: &str, folder: &FolderRecord) -> Result<()> {
    let mut statement = conn.prepare(sql)?;
    let mut rows = statement.query([&folder.id])?;
    let mut ids = Vec::new();
    while let Some(row) = rows.next()? {
        ids.push(row.get::<_, String>(0)?);
    }
    for id in ids {
        change_log::append(conn, entity, &id, Op::Delete, &cascade_payload(&id, folder))?;
    }
    Ok(())
}

/// Appends one `delete` row per `(a, b)` pair produced by `sql`, using `a:b`
/// as the entity id (composite primary keys).
fn log_pairs(conn: &Connection, entity: &str, sql: &str, folder: &FolderRecord) -> Result<()> {
    let mut statement = conn.prepare(sql)?;
    let mut rows = statement.query([&folder.id])?;
    let mut pairs = Vec::new();
    while let Some(row) = rows.next()? {
        pairs.push((row.get::<_, String>(0)?, row.get::<_, String>(1)?));
    }
    for (first, second) in pairs {
        let id = format!("{first}:{second}");
        change_log::append(conn, entity, &id, Op::Delete, &cascade_payload(&id, folder))?;
    }
    Ok(())
}

/// Logs every row the `messages.folder_id` cascade is about to remove: the
/// messages first, then the attachments / tags / categories / todos that hang
/// off them. A folder-set shrink is a write on the sync seam, never a silent
/// discard (AC-M1-21).
fn log_cascade(conn: &Connection, folder: &FolderRecord) -> Result<()> {
    log_ids(
        conn,
        "attachments",
        "SELECT a.id FROM attachments a
           JOIN messages m ON m.id = a.message_id
          WHERE m.folder_id = ?1",
        folder,
    )?;
    log_pairs(
        conn,
        "mail_tags",
        "SELECT message_id, tag_id FROM mail_tags
          WHERE message_id IN (SELECT id FROM messages WHERE folder_id = ?1)",
        folder,
    )?;
    log_pairs(
        conn,
        "mail_categories",
        "SELECT message_id, category_id FROM mail_categories
          WHERE message_id IN (SELECT id FROM messages WHERE folder_id = ?1)",
        folder,
    )?;
    log_ids(
        conn,
        "todos",
        "SELECT id FROM todos
          WHERE source_message_id IN (SELECT id FROM messages WHERE folder_id = ?1)",
        folder,
    )?;
    log_ids(
        conn,
        "messages",
        "SELECT id FROM messages WHERE folder_id = ?1",
        folder,
    )?;
    Ok(())
}

/// Replaces one account's folder set with the server's current answer.
///
/// Paths the server no longer reports are deleted (and logged with `op=delete`).
/// Because the schema cascades `messages.folder_id -> folders.id`, every
/// message in a removed folder — plus its attachments, tags, categories and
/// todos — is selected first and logged too, so the sync seam replays the whole
/// removal instead of silently losing mail (AC-M1-21). Known paths are upserted
/// idempotently, so a no-op replace writes nothing. Returns the resulting folder
/// list.
///
/// # Errors
///
/// Returns [`StoreError::NotFound`] when the account does not exist,
/// [`StoreError::Data`] when a folder belongs to a different account, and
/// [`StoreError::Sqlite`] when a write fails.
pub fn replace(conn: &Connection, account_id: &str, folders: &[Folder]) -> Result<Vec<Folder>> {
    ensure_account(conn, account_id)?;
    let mut desired: BTreeMap<&str, &Folder> = BTreeMap::new();
    for folder in folders {
        if folder.account_id != account_id {
            return Err(StoreError::Data(
                "folder belongs to another account".to_owned(),
            ));
        }
        desired.insert(folder.path.as_str(), folder);
    }

    for existing in list_records(conn, account_id)? {
        if desired.contains_key(existing.path.as_str())
            || super::eml::preserve_local_folder(conn, &existing.id)?
        {
            continue;
        }
        log_cascade(conn, &existing)?;
        conn.execute("DELETE FROM folders WHERE id = ?1", [&existing.id])?;
        super::task_labels::prune_deleted_tasks(conn)?;
        change_log::append(
            conn,
            ENTITY,
            &existing.id,
            Op::Delete,
            &record_payload(&existing),
        )?;
    }
    for folder in desired.values() {
        upsert(conn, folder)?;
    }
    list(conn, account_id)
}

/// Stores a server-reported unread count; an unchanged count writes nothing.
///
/// Returns `false` when the folder is not known locally.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the read or write fails.
pub fn set_unread(conn: &Connection, account_id: &str, path: &str, unread: u32) -> Result<bool> {
    let Some(existing) = query_one(conn, account_id, path)? else {
        return Ok(false);
    };
    if existing.unread == unread {
        return Ok(true);
    }
    let now = now_iso();
    conn.execute(
        "UPDATE folders SET unread_count = ?1, updated_at = ?2 WHERE id = ?3",
        params![i64::from(unread), &now, &existing.id],
    )?;
    let updated = FolderRecord {
        unread,
        updated_at: now,
        ..existing
    };
    change_log::append(
        conn,
        ENTITY,
        &updated.id,
        Op::Update,
        &record_payload(&updated),
    )?;
    Ok(true)
}

/// Stamps a folder's last successful sync time (sync bookkeeping, still logged
/// so the change stream sees every write); returns `false` for an unknown
/// folder.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the read or write fails.
pub fn mark_synced(conn: &Connection, account_id: &str, path: &str, at: &str) -> Result<bool> {
    let Some(existing) = query_one(conn, account_id, path)? else {
        return Ok(false);
    };
    conn.execute(
        "UPDATE folders SET last_sync_at = ?1, updated_at = ?1 WHERE id = ?2",
        params![at, &existing.id],
    )?;
    change_log::append(
        conn,
        ENTITY,
        &existing.id,
        Op::Update,
        &serde_json::json!({
            "accountId": &existing.account_id,
            "path": &existing.path,
            "lastSyncAt": at,
        })
        .to_string(),
    )?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::change_log::Entry;
    use crate::db::Db;

    const ACCOUNT: &str = "acc-1";

    fn store() -> Db {
        Db::open_in_memory().expect("in-memory store")
    }

    fn seed_account(db: &Db) {
        db.transaction(|tx| {
            tx.execute(
                "INSERT INTO accounts (id, provider, label, email, config_json, created_at, updated_at)
                 VALUES (?1, 'imap', 'work', 'me@example.com', '{}',
                         '2026-11-12T00:00:00.000Z', '2026-11-12T00:00:00.000Z')",
                [ACCOUNT],
            )?;
            Ok(())
        })
        .expect("seed account");
    }

    fn folder(path: &str, role: FolderRole, unread: u32) -> Folder {
        Folder {
            account_id: ACCOUNT.to_owned(),
            path: path.to_owned(),
            role,
            unread,
        }
    }

    fn log(db: &Db) -> Vec<Entry> {
        db.read(|conn| change_log::entries_since(conn, 0, 100))
            .expect("change log")
    }

    #[test]
    fn upsert_inserts_then_writes_nothing_when_unchanged() {
        let db = store();
        seed_account(&db);
        let inbox = folder("INBOX", FolderRole::Inbox, 3);

        let inserted = db.transaction(|tx| upsert(tx, &inbox)).expect("insert");
        assert_eq!(inserted.role, FolderRole::Inbox);
        assert_eq!(inserted.unread, 3);
        assert_eq!(inserted.name, "INBOX");
        assert!(inserted.search_enabled);
        assert_eq!(log(&db).len(), 1);
        assert_eq!(log(&db)[0].entity, "folders");
        assert_eq!(log(&db)[0].op, Op::Insert);

        let again = db
            .transaction(|tx| upsert(tx, &inbox))
            .expect("idempotent upsert");
        assert_eq!(again.id, inserted.id);
        assert_eq!(
            log(&db).len(),
            1,
            "an unchanged folder writes no change row"
        );

        let changed = db
            .transaction(|tx| upsert(tx, &folder("INBOX", FolderRole::Inbox, 7)))
            .expect("unread change");
        assert_eq!(changed.id, inserted.id);
        assert_eq!(changed.unread, 7);
        assert_eq!(log(&db).len(), 2);
        assert_eq!(log(&db)[1].op, Op::Update);
    }

    #[test]
    fn special_use_roles_round_trip_through_their_schema_spelling() {
        let db = store();
        seed_account(&db);
        let roles = [
            (FolderRole::Inbox, "inbox"),
            (FolderRole::Sent, "sent"),
            (FolderRole::Drafts, "drafts"),
            (FolderRole::Trash, "trash"),
            (FolderRole::Archive, "archive"),
            (FolderRole::Junk, "junk"),
            (FolderRole::Other, "none"),
        ];
        for (role, stored) in roles {
            let path = format!("folder-{}", role_wire(role));
            let record = db
                .transaction(|tx| upsert(tx, &folder(&path, role, 0)))
                .expect("upsert role");
            assert_eq!(record.role, role);
            let row: String = db
                .read(|conn| {
                    Ok(conn.query_row(
                        "SELECT role FROM folders WHERE path = ?1",
                        [&path],
                        |row| row.get(0),
                    )?)
                })
                .expect("stored role");
            assert_eq!(row, stored);
        }
    }

    #[test]
    fn replace_deletes_folders_the_server_no_longer_reports() {
        let db = store();
        seed_account(&db);
        db.transaction(|tx| {
            upsert(tx, &folder("INBOX", FolderRole::Inbox, 2))?;
            upsert(tx, &folder("Sent", FolderRole::Sent, 0))?;
            upsert(tx, &folder("Trash", FolderRole::Trash, 0))
        })
        .expect("seed folders");

        let remaining = db
            .transaction(|tx| replace(tx, ACCOUNT, &[folder("INBOX", FolderRole::Inbox, 5)]))
            .expect("replace");
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].path, "INBOX");
        assert_eq!(remaining[0].unread, 5);

        let deletes: Vec<_> = log(&db)
            .into_iter()
            .filter(|entry| entry.op == Op::Delete)
            .collect();
        assert_eq!(deletes.len(), 2, "each removed folder is logged");
        assert!(deletes.iter().all(|entry| entry.entity == "folders"));
    }

    #[test]
    fn replace_logs_every_cascaded_message_row() {
        let db = store();
        seed_account(&db);
        db.transaction(|tx| upsert(tx, &folder("INBOX", FolderRole::Inbox, 1)))
            .expect("seed folder");
        let folder_id: String = db
            .read(|conn| {
                Ok(
                    conn.query_row("SELECT id FROM folders WHERE path = 'INBOX'", [], |row| {
                        row.get(0)
                    })?,
                )
            })
            .expect("folder id");

        db.transaction(|tx| {
            tx.execute(
                "INSERT INTO messages (id, account_id, folder_id, remote_key, sent_at,
                                       created_at, updated_at)
                 VALUES ('m1', ?1, ?2, 'imap:INBOX:1:1',
                         '2026-11-12T00:00:00.000Z', 't', 't')",
                rusqlite::params![ACCOUNT, folder_id],
            )?;
            tx.execute(
                "INSERT INTO attachments (id, message_id, created_at) VALUES ('a1', 'm1', 't')",
                [],
            )?;
            tx.execute(
                "INSERT INTO tags (id, name, created_at, updated_at)
                 VALUES ('tg1', 'work', 't', 't')",
                [],
            )?;
            tx.execute(
                "INSERT INTO mail_tags (message_id, tag_id, created_at)
                 VALUES ('m1', 'tg1', 't')",
                [],
            )?;
            tx.execute(
                "INSERT INTO categories (id, name, created_at, updated_at)
                 VALUES ('c1', '工作', 't', 't')",
                [],
            )?;
            tx.execute(
                "INSERT INTO mail_categories (message_id, category_id, created_at)
                 VALUES ('m1', 'c1', 't')",
                [],
            )?;
            tx.execute(
                "INSERT INTO todos (id, title, owner, kind, evidence_quote,
                                    source_message_id, created_at, updated_at)
                 VALUES ('td1', 'plan', 'me', 'action', 'plan', 'm1', 't', 't')",
                [],
            )?;
            Ok(())
        })
        .expect("seed message and its dependants");

        let remaining = db
            .transaction(|tx| replace(tx, ACCOUNT, &[folder("Archive", FolderRole::Archive, 0)]))
            .expect("replace");
        assert_eq!(remaining.len(), 1, "only Archive survives");

        let deletes: Vec<Entry> = log(&db)
            .into_iter()
            .filter(|entry| entry.op == Op::Delete)
            .collect();
        for (entity, id) in [
            ("messages", "m1"),
            ("attachments", "a1"),
            ("mail_tags", "m1:tg1"),
            ("mail_categories", "m1:c1"),
            ("todos", "td1"),
            ("folders", folder_id.as_str()),
        ] {
            assert!(
                deletes
                    .iter()
                    .any(|entry| entry.entity == entity && entry.entity_id == id),
                "missing delete row for {entity} {id}"
            );
        }
        assert!(
            deletes
                .iter()
                .filter(|entry| entry.entity != "folders")
                .all(|entry| entry.payload.contains("\"folderId\"")),
            "cascaded rows carry the folder context"
        );

        for table in [
            "messages",
            "attachments",
            "mail_tags",
            "mail_categories",
            "todos",
        ] {
            let count: i64 = db
                .read(|conn| {
                    Ok(
                        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                            row.get(0)
                        })?,
                    )
                })
                .expect("count");
            assert_eq!(count, 0, "{table} rows really cascaded away");
        }
    }

    #[test]
    fn a_no_op_replace_writes_nothing() {
        let db = store();
        seed_account(&db);
        db.transaction(|tx| upsert(tx, &folder("INBOX", FolderRole::Inbox, 1)))
            .expect("seed");
        let before = log(&db).len();

        let remaining = db
            .transaction(|tx| replace(tx, ACCOUNT, &[folder("INBOX", FolderRole::Inbox, 1)]))
            .expect("no-op replace");
        assert_eq!(remaining.len(), 1);
        assert_eq!(
            log(&db).len(),
            before,
            "a no-op replace writes neither rows nor change entries"
        );
    }

    #[test]
    fn stored_template_and_outbox_roles_read_back_as_other() {
        let db = store();
        seed_account(&db);
        db.transaction(|tx| {
            for (id, path, role) in [
                ("f-templates", "Templates", "templates"),
                ("f-outbox", "Outbox", "outbox"),
            ] {
                tx.execute(
                    "INSERT INTO folders
                            (id, account_id, path, name, role, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?3, ?4, 't', 't')",
                    rusqlite::params![id, ACCOUNT, path, role],
                )?;
            }
            Ok(())
        })
        .expect("raw role rows");

        for path in ["Templates", "Outbox"] {
            let record = db
                .read(|conn| get(conn, ACCOUNT, path))
                .expect("get")
                .expect("row");
            assert_eq!(record.role, FolderRole::Other, "{path}");
        }
        let listed = db.read(|conn| list(conn, ACCOUNT)).expect("list");
        assert!(listed.iter().all(|entry| entry.role == FolderRole::Other));
    }

    #[test]
    fn replace_rejects_a_folder_from_another_account() {
        let db = store();
        seed_account(&db);
        let mut foreign = folder("INBOX", FolderRole::Inbox, 0);
        foreign.account_id = "other".to_owned();
        let error = db
            .transaction(|tx| replace(tx, ACCOUNT, &[foreign]))
            .expect_err("foreign folder");
        assert!(matches!(error, StoreError::Data(_)), "unexpected: {error}");
    }

    #[test]
    fn list_is_ordered_by_provider_path() {
        let db = store();
        seed_account(&db);
        db.transaction(|tx| {
            upsert(tx, &folder("INBOX/Sub", FolderRole::Other, 1))?;
            upsert(tx, &folder("Archive", FolderRole::Archive, 0))
        })
        .expect("seed");

        let listed = db.read(|conn| list(conn, ACCOUNT)).expect("list");
        let paths: Vec<&str> = listed.iter().map(|folder| folder.path.as_str()).collect();
        assert_eq!(paths, ["Archive", "INBOX/Sub"]);
        assert_eq!(listed[1].role, FolderRole::Other);
    }

    #[test]
    fn set_unread_writes_once_and_ignores_unknown_folders() {
        let db = store();
        seed_account(&db);
        db.transaction(|tx| upsert(tx, &folder("INBOX", FolderRole::Inbox, 0)))
            .expect("seed");

        assert!(
            db.transaction(|tx| set_unread(tx, ACCOUNT, "INBOX", 4))
                .expect("set"),
        );
        assert_eq!(log(&db).len(), 2);

        assert!(
            db.transaction(|tx| set_unread(tx, ACCOUNT, "INBOX", 4))
                .expect("same")
        );
        assert_eq!(log(&db).len(), 2, "an unchanged count writes nothing");

        assert!(
            !db.transaction(|tx| set_unread(tx, ACCOUNT, "Missing", 1))
                .expect("missing")
        );
    }

    #[test]
    fn an_unknown_account_is_not_found() {
        let db = store();
        let error = db
            .transaction(|tx| upsert(tx, &folder("INBOX", FolderRole::Inbox, 0)))
            .expect_err("missing account");
        assert!(
            matches!(error, StoreError::NotFound(_)),
            "unexpected: {error}"
        );
    }

    #[test]
    fn mark_synced_stamps_the_row() {
        let db = store();
        seed_account(&db);
        db.transaction(|tx| upsert(tx, &folder("INBOX", FolderRole::Inbox, 0)))
            .expect("seed");

        assert!(
            db.transaction(|tx| mark_synced(tx, ACCOUNT, "INBOX", "2026-11-12T03:00:00.000Z"))
                .expect("mark")
        );
        let record = db
            .read(|conn| get(conn, ACCOUNT, "INBOX"))
            .expect("get")
            .expect("row");
        assert_eq!(
            record.last_sync_at.as_deref(),
            Some("2026-11-12T03:00:00.000Z")
        );
        assert!(
            !db.transaction(|tx| mark_synced(tx, ACCOUNT, "Missing", "2026-11-12T03:00:00.000Z"))
                .expect("missing")
        );
    }
}
