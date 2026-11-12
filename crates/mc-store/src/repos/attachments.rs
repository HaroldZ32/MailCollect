//! Attachments repository: metadata plus the exact bytes, never executed.
//!
//! Attachment content is opaque payload: this module stores bytes unchanged,
//! computes their SHA-256 and hands them back verbatim. It never decodes,
//! renders or executes anything (AC-M1-10); the download route is responsible
//! for the `Content-Type`/`Content-Disposition`/`nosniff` headers.
//!
//! Repeated synchronisation is deduplicated by `(message_id, part_id)` when the
//! provider reports a part id; an attachment without one is inserted as a new
//! row (the schema has no other natural key). Every write appends exactly one
//! `change_log` row with metadata only — never bytes (AC-M1-21, C4).
//!
//! Functions take `&Connection` so they compose with [`Db::read`] and
//! [`Db::transaction`]; a write MUST run inside `Db::transaction`.
//!
//! [`Db::read`]: crate::db::Db::read
//! [`Db::transaction`]: crate::db::Db::transaction

use chrono::{SecondsFormat, Utc};
use rusqlite::{Connection, Row, params};
use sha2::{Digest, Sha256};

use mc_shared::domain::AttachmentMeta;

use crate::change_log::{self, Op};
use crate::db::{Result, StoreError};

/// Change-log entity name for attachment rows.
const ENTITY: &str = "attachments";

/// Default MIME type when the provider reported none (schema default).
const DEFAULT_MIME: &str = "application/octet-stream";

/// Where the part belongs in the rendered message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    /// Referenced by the HTML body (`Content-Disposition: inline`); excluded
    /// from the attachment list the reader renders.
    Inline,
    /// A regular attachment.
    Attachment,
}

impl Disposition {
    /// The value stored in `attachments.disposition` (enforced by its CHECK).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inline => "inline",
            Self::Attachment => "attachment",
        }
    }

    /// Parses a stored disposition; unknown values degrade to
    /// [`Disposition::Attachment`] (the CHECK makes them impossible anyway).
    #[must_use]
    pub fn parse(value: &str) -> Self {
        match value {
            "inline" => Self::Inline,
            _ => Self::Attachment,
        }
    }
}

/// An attachment to persist. `is_inline` is derived from `disposition` so the
/// two schema columns can never disagree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAttachment {
    /// Stable local id (UUID).
    pub id: String,
    /// Owning message.
    pub message_id: String,
    /// MIME part id, when the parser reports one (dedupe key with the message).
    pub part_id: Option<String>,
    /// File name; empty when the part had none.
    pub filename: String,
    /// MIME type; empty falls back to `application/octet-stream`.
    pub mime_type: String,
    /// Size in bytes as reported by the source.
    pub size_bytes: u64,
    /// `Content-ID`, for inline parts.
    pub content_id: Option<String>,
    /// Inline vs regular attachment.
    pub disposition: Disposition,
    /// Pre-computed SHA-256 hex; `None` derives it from `data` when present.
    pub sha256: Option<String>,
    /// Bytes, when already fetched (otherwise [`set_data`] stores them later).
    pub data: Option<Vec<u8>>,
}

impl NewAttachment {
    /// Metadata-only constructor for the common "list first, fetch bytes later"
    /// flow: regular attachment, no bytes, no hash.
    #[must_use]
    pub fn metadata(
        id: impl Into<String>,
        message_id: impl Into<String>,
        filename: impl Into<String>,
        mime_type: impl Into<String>,
        size_bytes: u64,
    ) -> Self {
        Self {
            id: id.into(),
            message_id: message_id.into(),
            part_id: None,
            filename: filename.into(),
            mime_type: mime_type.into(),
            size_bytes,
            content_id: None,
            disposition: Disposition::Attachment,
            sha256: None,
            data: None,
        }
    }
}

/// An attachment row read back from the database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentRecord {
    /// Stable local id.
    pub id: String,
    /// Owning message.
    pub message_id: String,
    /// MIME part id.
    pub part_id: Option<String>,
    /// File name.
    pub filename: String,
    /// MIME type.
    pub mime_type: String,
    /// Size in bytes.
    pub size_bytes: u64,
    /// `Content-ID`.
    pub content_id: Option<String>,
    /// Inline vs regular.
    pub disposition: Disposition,
    /// SHA-256 hex of the stored bytes, when they are present.
    pub sha256: Option<String>,
    /// Stored bytes, when fetched.
    pub data: Option<Vec<u8>>,
    /// Insertion stamp.
    pub created_at: String,
}

impl AttachmentRecord {
    /// The API projection (`AttachmentMeta`).
    #[must_use]
    pub fn to_meta(&self) -> AttachmentMeta {
        AttachmentMeta {
            id: self.id.clone(),
            filename: self.filename.clone(),
            mime_type: self.mime_type.clone(),
            size: self.size_bytes,
        }
    }
}

/// Current UTC time in the store's timestamp format.
fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Lowercase hex of a SHA-256 digest.
fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        // Both nibbles are masked to four bits, so the indexes are in range.
        hex.push(char::from(HEX[usize::from(byte >> 4)]));
        hex.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    hex
}

fn size_to_i64(size: u64) -> Result<i64> {
    i64::try_from(size).map_err(|_| StoreError::Data(format!("size {size} exceeds i64")))
}

fn from_row(row: &Row<'_>) -> Result<AttachmentRecord> {
    let size_bytes = u64::try_from(row.get::<_, i64>("size_bytes")?).unwrap_or(0);
    Ok(AttachmentRecord {
        id: row.get("id")?,
        message_id: row.get("message_id")?,
        part_id: row.get("part_id")?,
        filename: row.get("filename")?,
        mime_type: row.get("mime_type")?,
        size_bytes,
        content_id: row.get("content_id")?,
        disposition: Disposition::parse(&row.get::<_, String>("disposition")?),
        sha256: row.get("sha256")?,
        data: row.get("data")?,
        created_at: row.get("created_at")?,
    })
}

fn ensure_message(conn: &Connection, message_id: &str) -> Result<()> {
    let present: i64 = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM messages WHERE id = ?1)",
        [message_id],
        |row| row.get(0),
    )?;
    if present == 0 {
        return Err(StoreError::NotFound(format!("message {message_id}")));
    }
    Ok(())
}

fn payload(record: &AttachmentRecord) -> String {
    serde_json::json!({
        "id": &record.id,
        "messageId": &record.message_id,
        "filename": &record.filename,
        "mimeType": &record.mime_type,
        "size": record.size_bytes,
        "disposition": record.disposition.as_str(),
    })
    .to_string()
}

fn select_one(conn: &Connection, id: &str) -> Result<Option<AttachmentRecord>> {
    let mut statement = conn.prepare("SELECT * FROM attachments WHERE id = ?1")?;
    let mut rows = statement.query([id])?;
    match rows.next()? {
        Some(row) => Ok(Some(from_row(row)?)),
        None => Ok(None),
    }
}

/// Stores attachment metadata (and bytes when supplied).
///
/// With a `part_id` the row is upserted by `(message_id, part_id)`, so a
/// repeated synchronisation updates metadata instead of duplicating it; the
/// insert appends one [`Op::Insert`] row and the update one [`Op::Update`] row.
///
/// # Errors
///
/// Returns [`StoreError::Data`] for an empty id, an unknown message id or an
/// oversized byte count; [`StoreError::Sqlite`] when the write fails.
pub fn insert(conn: &Connection, attachment: &NewAttachment) -> Result<AttachmentRecord> {
    if attachment.id.trim().is_empty() {
        return Err(StoreError::Data(
            "attachment id must not be empty".to_owned(),
        ));
    }
    ensure_message(conn, &attachment.message_id)?;
    let size_bytes = size_to_i64(attachment.size_bytes)?;
    let mime_type = if attachment.mime_type.trim().is_empty() {
        DEFAULT_MIME
    } else {
        attachment.mime_type.as_str()
    };
    let is_inline = attachment.disposition == Disposition::Inline;
    let sha256 = match (&attachment.data, &attachment.sha256) {
        (Some(data), _) => Some(sha256_hex(data)),
        (None, Some(hash)) => Some(hash.clone()),
        (None, None) => None,
    };
    let now = now_iso();

    let existing_part = match attachment.part_id.as_deref() {
        Some(part_id) => {
            let mut statement = conn.prepare(
                "SELECT * FROM attachments WHERE message_id = ?1 AND part_id = ?2 LIMIT 1",
            )?;
            let mut rows = statement.query(params![&attachment.message_id, part_id])?;
            match rows.next()? {
                Some(row) => Some(from_row(row)?),
                None => None,
            }
        }
        None => None,
    };

    if let Some(existing) = existing_part {
        let data = attachment.data.clone().or_else(|| existing.data.clone());
        conn.execute(
            "UPDATE attachments
                SET filename = ?1, mime_type = ?2, size_bytes = ?3, content_id = ?4,
                    disposition = ?5, is_inline = ?6, sha256 = ?7, data = ?8
              WHERE id = ?9",
            params![
                &attachment.filename,
                mime_type,
                size_bytes,
                attachment.content_id.as_deref(),
                attachment.disposition.as_str(),
                is_inline,
                sha256,
                data,
                &existing.id
            ],
        )?;
        let record = select_one(conn, &existing.id)?.ok_or_else(|| {
            StoreError::Data(format!("attachment {} vanished after update", existing.id))
        })?;
        change_log::append(conn, ENTITY, &record.id, Op::Update, &payload(&record))?;
        return Ok(record);
    }

    conn.execute(
        "INSERT INTO attachments
             (id, message_id, part_id, filename, mime_type, size_bytes, content_id,
              disposition, is_inline, sha256, data, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            &attachment.id,
            &attachment.message_id,
            attachment.part_id.as_deref(),
            &attachment.filename,
            mime_type,
            size_bytes,
            attachment.content_id.as_deref(),
            attachment.disposition.as_str(),
            is_inline,
            sha256,
            attachment.data,
            &now,
        ],
    )?;
    let record = select_one(conn, &attachment.id)?.ok_or_else(|| {
        StoreError::Data(format!("attachment {} missing after insert", attachment.id))
    })?;
    change_log::append(conn, ENTITY, &record.id, Op::Insert, &payload(&record))?;
    Ok(record)
}

/// Reads one attachment, bytes included.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the row cannot be read.
pub fn get(conn: &Connection, id: &str) -> Result<Option<AttachmentRecord>> {
    select_one(conn, id)
}

/// The stored bytes of one attachment, or `None` when the row is unknown or
/// its bytes have not been fetched yet.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the bytes cannot be read.
pub fn get_bytes(conn: &Connection, id: &str) -> Result<Option<Vec<u8>>> {
    let mut statement = conn.prepare("SELECT data FROM attachments WHERE id = ?1")?;
    let mut rows = statement.query([id])?;
    match rows.next()? {
        Some(row) => Ok(row.get(0)?),
        None => Ok(None),
    }
}

/// Stores (or replaces) an attachment's bytes, updating its SHA-256 and size to
/// the actual payload; the metadata fields stay untouched.
///
/// Returns `false` for an unknown id.
///
/// # Errors
///
/// Returns [`StoreError::Data`] when the byte count exceeds `i64`, and
/// [`StoreError::Sqlite`] when the update fails.
pub fn set_data(conn: &Connection, id: &str, bytes: &[u8]) -> Result<bool> {
    let size_bytes = size_to_i64(u64::try_from(bytes.len()).unwrap_or(u64::MAX))?;
    let sha256 = sha256_hex(bytes);
    let changed = conn.execute(
        "UPDATE attachments SET data = ?1, sha256 = ?2, size_bytes = ?3 WHERE id = ?4",
        params![bytes, &sha256, size_bytes, id],
    )?;
    if changed == 0 {
        return Ok(false);
    }
    let record = select_one(conn, id)?
        .ok_or_else(|| StoreError::Data(format!("attachment {id} vanished after data write")))?;
    change_log::append(conn, ENTITY, id, Op::Update, &payload(&record))?;
    Ok(true)
}

/// Deletes one attachment row.
///
/// Returns `false` for an unknown id.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the delete fails.
pub fn delete(conn: &Connection, id: &str) -> Result<bool> {
    let changed = conn.execute("DELETE FROM attachments WHERE id = ?1", [id])?;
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

/// Lists a message's attachments in insertion order.
///
/// Inline parts are excluded unless `include_inline` is set; that is the rule
/// of `MessageDetailResponse.attachments` and the attachment-list endpoint
/// (`docs/rust/API_CONTRACT.md` §5.3/§5.4).
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the rows cannot be read.
pub fn list(
    conn: &Connection,
    message_id: &str,
    include_inline: bool,
) -> Result<Vec<AttachmentRecord>> {
    let sql = if include_inline {
        "SELECT * FROM attachments WHERE message_id = ?1 ORDER BY created_at ASC, id ASC"
    } else {
        "SELECT * FROM attachments
          WHERE message_id = ?1 AND is_inline = 0
          ORDER BY created_at ASC, id ASC"
    };
    let mut statement = conn.prepare(sql)?;
    let mut rows = statement.query([message_id])?;
    let mut records = Vec::new();
    while let Some(row) = rows.next()? {
        records.push(from_row(row)?);
    }
    Ok(records)
}

/// Lists a message's attachment metadata (the API projection); inline parts
/// are excluded unless `include_inline` is set.
///
/// # Errors
///
/// See [`list`].
pub fn list_meta(
    conn: &Connection,
    message_id: &str,
    include_inline: bool,
) -> Result<Vec<AttachmentMeta>> {
    Ok(list(conn, message_id, include_inline)?
        .iter()
        .map(AttachmentRecord::to_meta)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::change_log::Entry;
    use crate::db::Db;
    use rusqlite::params;

    const ACCOUNT: &str = "acc-1";
    const MESSAGE: &str = "msg-1";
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
                "INSERT INTO messages
                     (id, account_id, remote_key, sent_at, created_at, updated_at)
                 VALUES (?1, ?2, 'imap:INBOX:1:1', ?3, ?3, ?3)",
                params![MESSAGE, ACCOUNT, NOW],
            )?;
            Ok(())
        })
        .expect("seed message");
    }

    fn log(db: &Db) -> Vec<Entry> {
        db.read(|conn| change_log::entries_since(conn, 0, 500))
            .expect("change log")
    }

    #[test]
    fn insert_stores_metadata_and_the_exact_bytes() {
        let db = store();
        seed(&db);
        let bytes = b"hello attachment".to_vec();
        let attachment = NewAttachment {
            part_id: Some("2".to_owned()),
            data: Some(bytes.clone()),
            sha256: Some("ignored when bytes are present".to_owned()),
            ..NewAttachment::metadata(
                "att-1",
                MESSAGE,
                "note.txt",
                "text/plain",
                u64::try_from(bytes.len()).expect("length"),
            )
        };
        let record = db
            .transaction(|tx| insert(tx, &attachment))
            .expect("insert");
        assert_eq!(record.filename, "note.txt");
        assert_eq!(record.mime_type, "text/plain");
        assert_eq!(record.disposition, Disposition::Attachment);
        assert_eq!(record.data.as_deref(), Some(bytes.as_slice()));
        assert_eq!(
            record.sha256.as_deref(),
            Some("7fa36b95d5c98859ed72b4787f3c28b29eaa103970786755c9711cbb19be631c"),
            "sha256 of b\"hello attachment\""
        );

        let stored = db
            .read(|conn| get(conn, "att-1"))
            .expect("get")
            .expect("row");
        assert_eq!(stored, record);
        let bytes_back = db
            .read(|conn| get_bytes(conn, "att-1"))
            .expect("bytes")
            .expect("present");
        assert_eq!(bytes_back, bytes);

        let entries = log(&db);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].entity, "attachments");
        assert_eq!(entries[0].op, Op::Insert);
        assert!(
            !entries[0].payload.contains("hello attachment"),
            "the change log never carries bytes"
        );
    }

    #[test]
    fn an_empty_mime_type_falls_back_to_octet_stream() {
        let db = store();
        seed(&db);
        let record = db
            .transaction(|tx| {
                insert(
                    tx,
                    &NewAttachment::metadata("att-1", MESSAGE, "file.bin", "", 3),
                )
            })
            .expect("insert");
        assert_eq!(record.mime_type, DEFAULT_MIME);
    }

    #[test]
    fn inline_parts_are_hidden_from_the_attachment_list() {
        let db = store();
        seed(&db);
        db.transaction(|tx| {
            insert(
                tx,
                &NewAttachment::metadata("att-1", MESSAGE, "report.pdf", "application/pdf", 10),
            )?;
            insert(
                tx,
                &NewAttachment {
                    part_id: Some("1.1".to_owned()),
                    content_id: Some("logo@example.com".to_owned()),
                    disposition: Disposition::Inline,
                    ..NewAttachment::metadata("att-2", MESSAGE, "logo.png", "image/png", 4)
                },
            )?;
            Ok(())
        })
        .expect("insert both");

        let visible = db
            .read(|conn| list_meta(conn, MESSAGE, false))
            .expect("visible");
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].filename, "report.pdf");

        let all = db.read(|conn| list(conn, MESSAGE, true)).expect("all");
        assert_eq!(all.len(), 2);
        assert_eq!(all[1].disposition, Disposition::Inline);
        assert_eq!(all[1].content_id.as_deref(), Some("logo@example.com"));
    }

    #[test]
    fn a_repeated_part_id_updates_instead_of_duplicating() {
        let db = store();
        seed(&db);
        let first = NewAttachment {
            part_id: Some("2".to_owned()),
            ..NewAttachment::metadata("att-1", MESSAGE, "old.txt", "text/plain", 3)
        };
        let updated = NewAttachment {
            part_id: Some("2".to_owned()),
            ..NewAttachment::metadata("att-2", MESSAGE, "new.txt", "text/markdown", 9)
        };
        let inserted = db.transaction(|tx| insert(tx, &first)).expect("first");
        let replaced = db.transaction(|tx| insert(tx, &updated)).expect("second");
        assert_eq!(
            replaced.id, inserted.id,
            "the existing row wins so the id stays stable"
        );
        assert_eq!(replaced.filename, "new.txt");
        assert_eq!(replaced.mime_type, "text/markdown");
        assert_eq!(replaced.size_bytes, 9);

        let rows: i64 = db
            .read(|conn| {
                Ok(conn.query_row("SELECT COUNT(*) FROM attachments", [], |row| row.get(0))?)
            })
            .expect("count");
        assert_eq!(rows, 1);
        assert_eq!(log(&db).len(), 2);
        assert_eq!(log(&db)[1].op, Op::Update);
    }

    #[test]
    fn set_data_stores_the_fetched_bytes_hash_and_actual_size() {
        let db = store();
        seed(&db);
        db.transaction(|tx| {
            insert(
                tx,
                &NewAttachment::metadata("att-1", MESSAGE, "report.pdf", "application/pdf", 999),
            )
        })
        .expect("insert metadata");
        assert!(
            db.read(|conn| get_bytes(conn, "att-1"))
                .expect("bytes")
                .is_none(),
            "bytes are fetched later"
        );

        let bytes = b"abc".to_vec();
        assert!(
            db.transaction(|tx| set_data(tx, "att-1", &bytes))
                .expect("set data")
        );
        let record = db
            .read(|conn| get(conn, "att-1"))
            .expect("get")
            .expect("row");
        assert_eq!(record.size_bytes, 3, "the real payload is the truth");
        assert_eq!(
            record.sha256.as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        assert_eq!(
            db.read(|conn| get_bytes(conn, "att-1"))
                .expect("bytes")
                .expect("present"),
            bytes
        );
        let entries = log(&db);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].entity, "attachments");
        assert_eq!(entries[1].op, Op::Update);
        assert!(entries[1].payload.contains("\"size\":3"));
    }

    #[test]
    fn an_unknown_message_is_not_found_and_writes_nothing() {
        let db = store();
        seed(&db);
        let error = db
            .transaction(|tx| {
                insert(
                    tx,
                    &NewAttachment::metadata("att-1", "missing", "x", "text/plain", 1),
                )
            })
            .expect_err("unknown message");
        assert!(
            matches!(error, StoreError::NotFound(_)),
            "unexpected: {error}"
        );
        assert!(log(&db).is_empty());
    }

    #[test]
    fn delete_removes_the_row_and_logs_it() {
        let db = store();
        seed(&db);
        db.transaction(|tx| {
            insert(
                tx,
                &NewAttachment::metadata("att-1", MESSAGE, "x.bin", "application/octet-stream", 1),
            )
        })
        .expect("insert");
        assert!(db.transaction(|tx| delete(tx, "att-1")).expect("delete"));
        assert!(
            !db.transaction(|tx| delete(tx, "att-1"))
                .expect("delete again")
        );
        assert!(db.read(|conn| get(conn, "att-1")).expect("get").is_none());
        assert_eq!(log(&db).last().expect("log").op, Op::Delete);
    }

    #[test]
    fn unknown_ids_read_as_none_or_false() {
        let db = store();
        seed(&db);
        assert!(db.read(|conn| get(conn, "missing")).expect("get").is_none());
        assert!(
            db.read(|conn| get_bytes(conn, "missing"))
                .expect("bytes")
                .is_none()
        );
        assert!(
            !db.transaction(|tx| set_data(tx, "missing", b"x"))
                .expect("set data")
        );
        assert!(!db.transaction(|tx| delete(tx, "missing")).expect("delete"));
        assert!(log(&db).is_empty());
    }

    #[test]
    fn payloads_are_stored_verbatim_and_never_executed() {
        let db = store();
        seed(&db);
        // A hostile HTML/SVG payload must survive byte-for-byte: the store is
        // not a sanitiser and never renders or runs attachment content.
        let hostile = b"<svg onload=\"alert(1)\"><script>alert(2)</script></svg>\0tail".to_vec();
        let attachment = NewAttachment {
            data: Some(hostile.clone()),
            ..NewAttachment::metadata(
                "att-1",
                MESSAGE,
                "evil.svg",
                "image/svg+xml",
                u64::try_from(hostile.len()).expect("length"),
            )
        };
        db.transaction(|tx| insert(tx, &attachment))
            .expect("insert hostile payload");
        let back = db
            .read(|conn| get_bytes(conn, "att-1"))
            .expect("bytes")
            .expect("present");
        assert_eq!(back, hostile);
    }
}
