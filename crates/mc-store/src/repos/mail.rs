//! Messages repository: the local mail cache, its dedupe keys, flags, paging
//! and the References/In-Reply-To columns thread assembly reads.
//!
//! The canonical dedupe key is `messages.remote_key` (schema comment, frozen in
//! migration 0001):
//!
//! * IMAP  -> `imap:<folder path>:<uidvalidity>:<uid>`
//! * POP3  -> `pop3:<uidl>`
//! * Graph -> `graph:<immutable id>`
//! * EWS   -> `ews:<item id>`
//!
//! [`upsert`] inserts with [`Op::Insert`]; a repeated synchronisation of the
//! same key is a no-op (AC-M1-04, AC-M1-05). When a provider re-issues the
//! locator (folder rename, UIDVALIDITY change, IMAP APPEND, a move re-synced
//! from the new folder) the existing row is re-keyed instead of duplicated;
//! that write appends one [`Op::Update`] row. Every other write here appends
//! exactly one `change_log` row as well (AC-M1-21).
//!
//! Paging is keyset over the frozen `(sent_at DESC, id DESC)` order
//! (`docs/rust/API_CONTRACT.md` §1.5 / §5.2): `base64url("<sentAt>|<id>")`,
//! limit default 50 and hard cap 200, an undecodable cursor is ignored like a
//! first page. `crates/mc-store/src/cursor.rs` is owned by the search lane
//! (T19); this module keeps its own opaque codec so the message list works
//! independently, and either side may unify them later without changing the
//! wire (the cursor is opaque to clients).
//!
//! Functions take `&Connection` so they compose with [`Db::read`] and
//! [`Db::transaction`]. A write MUST run inside `Db::transaction`, otherwise
//! the row and its change-log entry commit separately.
//!
//! [`Db::read`]: crate::db::Db::read
//! [`Db::transaction`]: crate::db::Db::transaction

use jiff::Timestamp;
use std::collections::BTreeMap;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, Row, params, params_from_iter};
use serde_json::{Value as JsonValue, json};

use mc_shared::api::MessageListItem;
use mc_shared::domain::{AttachmentMeta, MessageBody, RawEmail};

use crate::change_log::{self, Op};
use crate::db::{Result, StoreError};
use crate::repos::attachments;

/// Change-log entity name for message rows.
const ENTITY: &str = "messages";

/// Change-log entity name when a read-state change adjusts a folder's unread
/// count (the folder count is derived data but is still a write, AC-M1-21).
const FOLDER_ENTITY: &str = "folders";

/// Default page size of `GET /api/messages` (`docs/rust/API_CONTRACT.md` §5.2).
pub const DEFAULT_PAGE_LIMIT: u32 = 50;

/// Hard cap of `GET /api/messages`; larger requests are clamped, never 400.
pub const MAX_PAGE_LIMIT: u32 = 200;

/// Code points kept in a list snippet before the ellipsis is appended.
pub const SNIPPET_MAX_CHARS: usize = 160;

/// How far apart two sends may be while `Message-ID` still identifies the same
/// physical mail whose server locator changed (one day, matching the v1.1
/// reference implementation).
const MESSAGE_ID_WINDOW_DAYS: f64 = 1.0;

/// Current UTC time in the store's timestamp format.
fn now_iso() -> String {
    format!("{:.3}", Timestamp::now())
}

/* -------------------------------- dedupe keys ------------------------------- */

/// IMAP dedupe key: UIDs are mailbox- and UIDVALIDITY-scoped, so both are part
/// of the key (AC-M1-04).
#[must_use]
pub fn imap_remote_key(folder_path: &str, uid_validity: u32, uid: u32) -> String {
    format!("imap:{folder_path}:{uid_validity}:{uid}")
}

/// POP3 dedupe key: the server-assigned UIDL (AC-M1-05).
#[must_use]
pub fn pop3_remote_key(uidl: &str) -> String {
    format!("pop3:{}", uidl.trim())
}

/// Graph dedupe key: the immutable message id.
#[must_use]
pub fn graph_remote_key(id: &str) -> String {
    format!("graph:{}", id.trim())
}

/// EWS dedupe key: the item id.
#[must_use]
pub fn ews_remote_key(id: &str) -> String {
    format!("ews:{}", id.trim())
}

/// Local Sent copy before the provider exposes its own message locator.
#[must_use]
pub fn sent_remote_key(message_id: &str) -> String {
    format!("sent:{message_id}")
}

fn is_known_remote_key(remote_key: &str) -> bool {
    remote_key.starts_with("imap:")
        || remote_key.starts_with("pop3:")
        || remote_key.starts_with("graph:")
        || remote_key.starts_with("ews:")
        || remote_key.starts_with("sent:")
}

/* ------------------------------- stored shapes ------------------------------ */

/// A message as fetched and normalised, ready to be persisted.
///
/// `thread_id` is `None` until threading assigns one; `references` and
/// `in_reply_to` are the raw RFC 5322 threading headers (thread assembly reads
/// them back through [`get`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewMessage {
    /// Stable local id chosen by the caller (UUID).
    pub id: String,
    /// Owning account.
    pub account_id: String,
    /// Owning folder, when the provider reports one (POP3 rows may omit it).
    pub folder_id: Option<String>,
    /// Assigned conversation thread, when threading has run.
    pub thread_id: Option<String>,
    /// Canonical dedupe key; see the module documentation.
    pub remote_key: String,
    /// Server identity: IMAP UID, Graph message id or EWS item id.
    pub uid: Option<String>,
    /// IMAP UIDVALIDITY at fetch time.
    pub uid_validity: Option<u32>,
    /// POP3 UIDL, when the row came from POP3.
    pub pop3_uidl: Option<String>,
    /// Opaque provider locator snapshot (JSON) kept for adapters that need it.
    pub provider_ref: Option<JsonValue>,
    /// RFC 5322 `Message-ID` (empty when the message had none).
    pub message_id: String,
    /// RFC 5322 `In-Reply-To`.
    pub in_reply_to: Option<String>,
    /// RFC 5322 `References` in order.
    pub references: Vec<String>,
    /// Sender display name.
    pub from_name: Option<String>,
    /// Sender address.
    pub from_email: String,
    /// `To` recipients.
    pub to: Vec<String>,
    /// `Cc` recipients.
    pub cc: Vec<String>,
    /// `Bcc` recipients.
    pub bcc: Vec<String>,
    /// `Reply-To` recipients.
    pub reply_to: Vec<String>,
    /// Subject.
    pub subject: String,
    /// Pre-computed list preview; `None` derives it from `body_text`.
    pub snippet: Option<String>,
    /// Plain-text body with quoted history/signature removed.
    pub body_text: String,
    /// Sanitised HTML body, when the message had one.
    pub body_html: Option<String>,
    /// Provider keywords/labels (JSON array column).
    pub keywords: Vec<String>,
    /// Whether the message carried attachments.
    pub has_attachments: bool,
    /// Local read flag (server `\Seen`, as reported at fetch time).
    pub is_read: bool,
    /// Starred flag.
    pub is_starred: bool,
    /// Junk flag.
    pub is_junk: bool,
    /// Draft flag.
    pub is_draft: bool,
    /// Answered flag.
    pub is_answered: bool,
    /// Forwarded flag.
    pub is_forwarded: bool,
    /// Size in bytes, when reported.
    pub size_bytes: Option<u64>,
    /// Headers the pipeline may reason about.
    pub headers: BTreeMap<String, String>,
    /// RFC 3339 UTC send stamp (frozen page order key).
    pub sent_at: String,
    /// Server arrival stamp, when the provider reported one.
    pub received_at: Option<String>,
}

/// A message row read back from the database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredMessage {
    /// Stable local id.
    pub id: String,
    /// Owning account.
    pub account_id: String,
    /// Owning folder.
    pub folder_id: Option<String>,
    /// Assigned thread.
    pub thread_id: Option<String>,
    /// Canonical dedupe key.
    pub remote_key: String,
    /// Server identity.
    pub uid: Option<String>,
    /// IMAP UIDVALIDITY.
    pub uid_validity: Option<u32>,
    /// POP3 UIDL.
    pub pop3_uidl: Option<String>,
    /// Opaque provider locator snapshot.
    pub provider_ref: Option<JsonValue>,
    /// RFC 5322 `Message-ID`.
    pub message_id: String,
    /// RFC 5322 `In-Reply-To`.
    pub in_reply_to: Option<String>,
    /// RFC 5322 `References`.
    pub references: Vec<String>,
    /// Sender display name.
    pub from_name: Option<String>,
    /// Sender address.
    pub from_email: String,
    /// `To` recipients.
    pub to: Vec<String>,
    /// `Cc` recipients.
    pub cc: Vec<String>,
    /// `Bcc` recipients.
    pub bcc: Vec<String>,
    /// `Reply-To` recipients.
    pub reply_to: Vec<String>,
    /// Subject.
    pub subject: String,
    /// List preview.
    pub snippet: Option<String>,
    /// Plain-text body.
    pub body_text: String,
    /// Sanitised HTML body.
    pub body_html: Option<String>,
    /// Provider keywords.
    pub keywords: Vec<String>,
    /// Attachment marker.
    pub has_attachments: bool,
    /// Read flag.
    pub is_read: bool,
    /// Starred flag.
    pub is_starred: bool,
    /// Junk flag.
    pub is_junk: bool,
    /// Draft flag.
    pub is_draft: bool,
    /// Answered flag.
    pub is_answered: bool,
    /// Forwarded flag.
    pub is_forwarded: bool,
    /// Size in bytes.
    pub size_bytes: Option<u64>,
    /// Pipeline-visible headers.
    pub headers: BTreeMap<String, String>,
    /// Send stamp.
    pub sent_at: String,
    /// Server arrival stamp.
    pub received_at: Option<String>,
    /// Extraction stamp; `None` means the message is still pending extraction.
    pub extracted_at: Option<String>,
    /// Note recorded by the extractor.
    pub extraction_note: Option<String>,
    /// Local insertion stamp.
    pub created_at: String,
    /// Last update stamp.
    pub updated_at: String,
}

/// A locator explicitly recorded by a mailbox move.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MessageLocator {
    /// The provider returned a replacement remote identity.
    Resolved {
        /// Provider-native message id.
        id: String,
        /// Provider-native folder path, if supplied by the adapter.
        #[serde(rename = "folderId")]
        folder_id: Option<String>,
    },
    /// The original remote identity must not be reused until a fresh sync.
    Unresolved,
}

impl StoredMessage {
    /// A move's explicit locator, if one was written for this row.
    #[must_use]
    pub fn move_locator(&self) -> Option<MessageLocator> {
        serde_json::from_value(self.provider_ref.clone()?).ok()
    }

    /// The API projection (`MessageDetailResponse.message`, `RawEmail`).
    #[must_use]
    pub fn to_raw_email(&self) -> RawEmail {
        RawEmail {
            id: self.id.clone(),
            account_id: self.account_id.clone(),
            uid: self
                .uid
                .clone()
                .or_else(|| self.pop3_uidl.clone())
                .unwrap_or_default(),
            message_id: self.message_id.clone(),
            thread_id: self.thread_id.clone(),
            from_name: self.from_name.clone(),
            from_email: self.from_email.clone(),
            to: self.to.clone(),
            cc: self.cc.clone(),
            subject: self.subject.clone(),
            sent_at: self.sent_at.clone(),
            body_text: self.body_text.clone(),
            has_attachments: self.has_attachments,
            headers: self.headers.clone(),
            created_at: self.created_at.clone(),
        }
    }

    /// The list projection (`MessageListItem`).
    #[must_use]
    pub fn to_list_item(&self, folder: &str, category_ids: Vec<String>) -> MessageListItem {
        MessageListItem {
            source: self
                .remote_key
                .starts_with(super::eml::PREFIX)
                .then_some(mc_shared::api::MessageSource::LocalEml),
            id: self.id.clone(),
            account_id: self.account_id.clone(),
            folder: folder.to_owned(),
            from_name: self.from_name.clone(),
            from_email: self.from_email.clone(),
            subject: self.subject.clone(),
            snippet: self
                .snippet
                .clone()
                .unwrap_or_else(|| snippet(&self.body_text)),
            sent_at: self.sent_at.clone(),
            is_read: self.is_read,
            is_junk: Some(self.is_junk),
            is_starred: None,
            has_attachments: self.has_attachments,
            category_ids,
        }
    }
}

/// One checkbox-style flag patch; `None` keeps the current value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MessageFlags {
    /// Read state.
    pub read: Option<bool>,
    /// Starred state.
    pub starred: Option<bool>,
    /// Junk state.
    pub junk: Option<bool>,
    /// Answered state.
    pub answered: Option<bool>,
    /// Forwarded state.
    pub forwarded: Option<bool>,
    /// Draft state.
    pub draft: Option<bool>,
}

impl MessageFlags {
    /// Whether the patch would change anything.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.read.is_none()
            && self.starred.is_none()
            && self.junk.is_none()
            && self.answered.is_none()
            && self.forwarded.is_none()
            && self.draft.is_none()
    }
}

/// Outcome of [`upsert`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpsertOutcome {
    /// The row as stored (the existing local id wins on a dedupe hit).
    pub message: StoredMessage,
    /// A new row was inserted.
    pub inserted: bool,
    /// An existing row was re-keyed to a new server locator.
    pub updated: bool,
}

/// The full stored state of one message (`GET /api/messages/:id`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageDetail {
    /// The stored message.
    pub message: StoredMessage,
    /// Bodies for the reader.
    pub body: MessageBody,
    /// Non-inline attachment metadata.
    pub attachments: Vec<AttachmentMeta>,
    /// Folder path, when the row is in a known folder.
    pub folder: Option<String>,
    /// Read flag.
    pub is_read: bool,
    /// Category ids assigned to this message (empty = uncategorized).
    pub category_ids: Vec<String>,
}

/// One page of the mailbox list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessagePage {
    /// Page items in the frozen `(sentAt DESC, id DESC)` order.
    pub items: Vec<MessageListItem>,
    /// Cursor for the next page, or `None` at the end.
    pub next_cursor: Option<String>,
}

/// An opaque `(sentAt, id)` keyset cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageCursor {
    /// Send stamp of the last item on the previous page.
    pub sent_at: String,
    /// Local id of the last item on the previous page.
    pub id: String,
}

/// Encodes the frozen cursor form `base64url("<sentAt>|<id>")` (opaque to
/// clients, so the wire encoding may change).
#[must_use]
pub fn encode_cursor(sent_at: &str, id: &str) -> String {
    URL_SAFE_NO_PAD.encode(format!("{sent_at}|{id}"))
}

/// Decodes a cursor; an undecodable or malformed value yields `None`, which
/// callers treat as "first page" (never an error, API §1.5).
#[must_use]
pub fn decode_cursor(cursor: &str) -> Option<MessageCursor> {
    let bytes = URL_SAFE_NO_PAD.decode(cursor).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let (sent_at, id) = text.split_once('|')?;
    if sent_at.is_empty() || id.is_empty() {
        return None;
    }
    Some(MessageCursor {
        sent_at: sent_at.to_owned(),
        id: id.to_owned(),
    })
}

/// Query for [`list`]; [`Default`] means "every folder of every account".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MessageFilter {
    /// Restrict to one account.
    pub account_id: Option<String>,
    /// Restrict to one folder *path* (resolve a role name first with
    /// [`resolve_folder_path`]).
    pub folder: Option<String>,
    /// Category ids, ANY semantics (empty = no category filter).
    pub category_ids: Vec<String>,
    /// Local subject/sender/body substring; `%` and `_` are literals.
    pub search: Option<String>,
    /// Only unread messages.
    pub unread_only: bool,
    /// Requested page size; `None`/`0` uses [`DEFAULT_PAGE_LIMIT`].
    pub limit: Option<u32>,
    /// Opaque cursor from the previous page.
    pub cursor: Option<String>,
}

/* --------------------------------- helpers ---------------------------------- */

fn parse_string_list(json: &str) -> Vec<String> {
    let Ok(JsonValue::Array(items)) = serde_json::from_str(json) else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter_map(|item| item.as_str().map(str::to_owned))
        .collect()
}

fn parse_headers(json: &str) -> BTreeMap<String, String> {
    let Ok(JsonValue::Object(map)) = serde_json::from_str(json) else {
        return BTreeMap::new();
    };
    map.into_iter()
        .filter_map(|(key, value)| value.as_str().map(|text| (key, text.to_owned())))
        .collect()
}

fn to_json_list(values: &[String]) -> String {
    JsonValue::from(values.to_vec()).to_string()
}

fn headers_to_json(headers: &BTreeMap<String, String>) -> String {
    JsonValue::Object(
        headers
            .iter()
            .map(|(key, value)| (key.clone(), JsonValue::String(value.clone())))
            .collect(),
    )
    .to_string()
}

/// `i64` bound check for a byte count (SQLite integers are signed 64-bit).
fn size_to_i64(size: u64) -> Result<i64> {
    i64::try_from(size).map_err(|_| StoreError::Data(format!("size {size} exceeds i64")))
}

/// Collapses whitespace and truncates to [`SNIPPET_MAX_CHARS`] code points,
/// appending `…` only when something was cut (`docs/rust/API_CONTRACT.md` §5.2).
#[must_use]
pub fn snippet(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let total = collapsed.chars().count();
    let mut out: String = collapsed.chars().take(SNIPPET_MAX_CHARS).collect();
    if total > SNIPPET_MAX_CHARS {
        out.push('…');
    }
    out
}

pub(super) fn from_row(row: &Row<'_>) -> Result<StoredMessage> {
    let provider_ref = row
        .get::<_, Option<String>>("provider_ref_json")?
        .and_then(|raw| serde_json::from_str(&raw).ok());
    let uid_validity = row
        .get::<_, Option<i64>>("uidvalidity")?
        .and_then(|value| u32::try_from(value).ok());
    let size_bytes = row
        .get::<_, Option<i64>>("size_bytes")?
        .and_then(|value| u64::try_from(value).ok());
    Ok(StoredMessage {
        id: row.get("id")?,
        account_id: row.get("account_id")?,
        folder_id: row.get("folder_id")?,
        thread_id: row.get("thread_id")?,
        remote_key: row.get("remote_key")?,
        uid: row.get("uid")?,
        uid_validity,
        pop3_uidl: row.get("pop3_uidl")?,
        provider_ref,
        message_id: row.get("message_id")?,
        in_reply_to: row.get("in_reply_to")?,
        references: parse_string_list(&row.get::<_, String>("references_json")?),
        from_name: row.get("from_name")?,
        from_email: row.get("from_email")?,
        to: parse_string_list(&row.get::<_, String>("to_json")?),
        cc: parse_string_list(&row.get::<_, String>("cc_json")?),
        bcc: parse_string_list(&row.get::<_, String>("bcc_json")?),
        reply_to: parse_string_list(&row.get::<_, String>("reply_to_json")?),
        subject: row.get("subject")?,
        snippet: row.get("snippet")?,
        body_text: row.get("body_text")?,
        body_html: row.get("body_html")?,
        keywords: parse_string_list(&row.get::<_, String>("keywords_json")?),
        has_attachments: row.get::<_, i64>("has_attachments")? == 1,
        is_read: row.get::<_, i64>("is_read")? == 1,
        is_starred: row.get::<_, i64>("is_starred")? == 1,
        is_junk: row.get::<_, i64>("is_junk")? == 1,
        is_draft: row.get::<_, i64>("is_draft")? == 1,
        is_answered: row.get::<_, i64>("is_answered")? == 1,
        is_forwarded: row.get::<_, i64>("is_forwarded")? == 1,
        size_bytes,
        headers: parse_headers(&row.get::<_, String>("headers_json")?),
        sent_at: row.get("sent_at")?,
        received_at: row.get("received_at")?,
        extracted_at: row.get("extracted_at")?,
        extraction_note: row.get("extraction_note")?,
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

fn folder_exists(conn: &Connection, folder_id: &str) -> Result<bool> {
    let present: i64 = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM folders WHERE id = ?1)",
        [folder_id],
        |row| row.get(0),
    )?;
    Ok(present == 1)
}

/// Reads one message by local id.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the row cannot be read.
pub fn get(conn: &Connection, id: &str) -> Result<Option<StoredMessage>> {
    let mut statement = conn.prepare("SELECT * FROM messages WHERE id = ?1")?;
    let mut rows = statement.query([id])?;
    match rows.next()? {
        Some(row) => Ok(Some(from_row(row)?)),
        None => Ok(None),
    }
}

/// Looks up a message by its canonical dedupe key.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the row cannot be read.
pub fn find_by_remote_key(
    conn: &Connection,
    account_id: &str,
    remote_key: &str,
) -> Result<Option<StoredMessage>> {
    let mut statement =
        conn.prepare("SELECT * FROM messages WHERE account_id = ?1 AND remote_key = ?2")?;
    let mut rows = statement.query(params![account_id, remote_key])?;
    match rows.next()? {
        Some(row) => Ok(Some(from_row(row)?)),
        None => Ok(None),
    }
}

/* ---------------------------------- folders --------------------------------- */

/// Splits a requested folder value into a schema role, when it names one.
/// `other` maps to the schema's `none` spelling (the folders lane maps the
/// shared `FolderRole::Other` the same way).
fn role_name(value: &str) -> Option<&'static str> {
    match value.to_ascii_lowercase().as_str() {
        "inbox" => Some("inbox"),
        "sent" => Some("sent"),
        "drafts" => Some("drafts"),
        "trash" => Some("trash"),
        "archive" => Some("archive"),
        "junk" => Some("junk"),
        "other" => Some("none"),
        _ => None,
    }
}

fn folder_path(conn: &Connection, folder_id: &str) -> Result<Option<String>> {
    let mut statement = conn.prepare("SELECT path FROM folders WHERE id = ?1")?;
    let mut rows = statement.query([folder_id])?;
    match rows.next()? {
        Some(row) => Ok(Some(row.get(0)?)),
        None => Ok(None),
    }
}

fn path_for_role(conn: &Connection, account_id: &str, role: &str) -> Result<Option<String>> {
    let mut statement = conn.prepare(
        "SELECT path FROM folders
          WHERE account_id = ?1 AND role = ?2
          ORDER BY sort_order ASC, created_at ASC, path ASC
          LIMIT 1",
    )?;
    let mut rows = statement.query(params![account_id, role])?;
    match rows.next()? {
        Some(row) => Ok(Some(row.get(0)?)),
        None => Ok(None),
    }
}

fn path_case_insensitive(
    conn: &Connection,
    account_id: &str,
    requested: &str,
) -> Result<Option<String>> {
    let mut statement = conn.prepare(
        "SELECT path FROM folders
          WHERE account_id = ?1 AND lower(path) = lower(?2)
          ORDER BY path ASC
          LIMIT 1",
    )?;
    let mut rows = statement.query(params![account_id, requested])?;
    match rows.next()? {
        Some(row) => Ok(Some(row.get(0)?)),
        None => Ok(None),
    }
}

/// Resolves the `folder` query parameter of `GET /api/messages` exactly as
/// frozen in `docs/rust/API_CONTRACT.md` §5.2:
///
/// 1. no account: the literal value, `INBOX` when omitted;
/// 2. exact folder path of that account;
/// 3. a role name (`inbox|sent|drafts|trash|archive|junk|other`,
///    case-insensitive); an unmatched `inbox` falls back to the literal
///    `INBOX`, every other role to the requested value;
/// 4. a case-insensitive path match;
/// 5. otherwise the requested literal (which yields an empty page).
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the folder table cannot be read.
pub fn resolve_folder_path(
    conn: &Connection,
    account_id: Option<&str>,
    folder: Option<&str>,
) -> Result<String> {
    let requested = folder.map(str::trim).filter(|value| !value.is_empty());
    let Some(account_id) = account_id else {
        return Ok(requested.unwrap_or("INBOX").to_owned());
    };
    let Some(requested) = requested else {
        return Ok("INBOX".to_owned());
    };

    let mut statement =
        conn.prepare("SELECT path FROM folders WHERE account_id = ?1 AND path = ?2")?;
    let mut rows = statement.query(params![account_id, requested])?;
    if let Some(row) = rows.next()? {
        return Ok(row.get(0)?);
    }

    if let Some(role) = role_name(requested) {
        if let Some(path) = path_for_role(conn, account_id, role)? {
            return Ok(path);
        }
        return Ok(if role == "inbox" {
            "INBOX".to_owned()
        } else {
            requested.to_owned()
        });
    }

    if let Some(path) = path_case_insensitive(conn, account_id, requested)? {
        return Ok(path);
    }
    Ok(requested.to_owned())
}

/* ---------------------------------- writes ---------------------------------- */

/// Inserts a fetched message, or treats it as the same mail when the dedupe key
/// already exists (AC-M1-04/05).
///
/// Dedupe is three-staged, all scoped to the account:
///
/// 1. `remote_key` equality — the normal repeated-sync path (no write);
/// 2. the provider locator `(folder, uid, uidvalidity)` for IMAP, or `pop3_uidl`
///    for POP3 — a folder rename or UIDVALIDITY re-issue re-keys the row;
/// 3. `Message-ID` + same folder + send time within one day — an adapter that
///    re-issues ids re-keys the row instead of duplicating it.
///
/// A new row appends one [`Op::Insert`] `change_log` entry; a re-key appends one
/// [`Op::Update`] entry. An untouched duplicate writes nothing.
///
/// # Errors
///
/// Returns [`StoreError::Data`] for an empty id/account/remote key or an
/// unknown remote-key prefix; [`StoreError::NotFound`] for an unknown account
/// or folder; [`StoreError::Sqlite`] on a driver error.
pub fn upsert(conn: &Connection, message: &NewMessage) -> Result<UpsertOutcome> {
    if message.id.trim().is_empty() {
        return Err(StoreError::Data("message id must not be empty".to_owned()));
    }
    if message.account_id.trim().is_empty() {
        return Err(StoreError::Data(
            "message account id must not be empty".to_owned(),
        ));
    }
    let is_local_eml = message.remote_key.starts_with(super::eml::PREFIX);
    if !is_local_eml && !is_known_remote_key(&message.remote_key) {
        return Err(StoreError::Data(format!(
            "unknown remote key prefix: {}",
            message.remote_key
        )));
    }
    if message.sent_at.trim().is_empty() {
        return Err(StoreError::Data(
            "message sent_at must not be empty".to_owned(),
        ));
    }
    ensure_account(conn, &message.account_id)?;
    if let Some(folder_id) = &message.folder_id
        && !folder_exists(conn, folder_id)?
    {
        return Err(StoreError::NotFound(format!("folder {folder_id}")));
    }

    let reidentified = match find_by_remote_key(conn, &message.account_id, &message.remote_key)? {
        Some(existing)
            if existing.move_locator() == Some(MessageLocator::Unresolved)
                && existing.folder_id == message.folder_id
                && (message.uid.is_some() || message.pop3_uidl.is_some()) =>
        {
            Some(existing)
        }
        Some(existing) => {
            return Ok(UpsertOutcome {
                message: existing,
                inserted: false,
                updated: false,
            });
        }
        None if is_local_eml => None,
        None => find_reidentifiable(conn, message)?,
    };
    if let Some(existing) = reidentified {
        let now = now_iso();
        conn.execute(
            "UPDATE messages
                SET remote_key = ?1, folder_id = ?2, uid = ?3, uidvalidity = ?4,
                    pop3_uidl = ?5, updated_at = ?6, provider_ref_json = ?7
              WHERE id = ?8",
            params![
                &message.remote_key,
                message.folder_id.as_deref(),
                message.uid.as_deref(),
                message.uid_validity.map(i64::from),
                message.pop3_uidl.as_deref(),
                &now,
                message.provider_ref.as_ref().map(ToString::to_string),
                &existing.id
            ],
        )?;
        change_log::append(
            conn,
            ENTITY,
            &existing.id,
            Op::Update,
            &json!({
                "id": &existing.id,
                "accountId": &message.account_id,
                "remoteKey": &message.remote_key,
                "folderId": &message.folder_id,
                "reidentified": true,
            })
            .to_string(),
        )?;
        let stored = get(conn, &existing.id)?.ok_or_else(|| {
            StoreError::Data(format!("message {} vanished after re-key", existing.id))
        })?;
        return Ok(UpsertOutcome {
            message: stored,
            inserted: false,
            updated: true,
        });
    }

    let now = now_iso();
    let snippet_text = message
        .snippet
        .clone()
        .unwrap_or_else(|| snippet(&message.body_text));
    let provider_ref_json = message.provider_ref.as_ref().map(ToString::to_string);
    let size_bytes = message.size_bytes.map(size_to_i64).transpose()?;
    conn.execute(
        "INSERT INTO messages (
             id, account_id, folder_id, thread_id, remote_key, uid, uidvalidity,
             pop3_uidl, provider_ref_json, message_id, in_reply_to, references_json,
             from_name, from_email, to_json, cc_json, bcc_json, reply_to_json,
             subject, snippet, body_text, body_html, keywords_json, has_attachments,
             is_read, is_starred, is_junk, is_draft, is_answered, is_forwarded,
             size_bytes, headers_json, sent_at, received_at, created_at, updated_at
         ) VALUES (
             ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
             ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30,
             ?31, ?32, ?33, ?34, ?35, ?35
         )",
        params![
            &message.id,
            &message.account_id,
            message.folder_id.as_deref(),
            message.thread_id.as_deref(),
            &message.remote_key,
            message.uid.as_deref(),
            message.uid_validity.map(i64::from),
            message.pop3_uidl.as_deref(),
            provider_ref_json,
            &message.message_id,
            message.in_reply_to.as_deref(),
            to_json_list(&message.references),
            message.from_name.as_deref(),
            &message.from_email,
            to_json_list(&message.to),
            to_json_list(&message.cc),
            to_json_list(&message.bcc),
            to_json_list(&message.reply_to),
            &message.subject,
            &snippet_text,
            &message.body_text,
            message.body_html.as_deref(),
            to_json_list(&message.keywords),
            message.has_attachments,
            message.is_read,
            message.is_starred,
            message.is_junk,
            message.is_draft,
            message.is_answered,
            message.is_forwarded,
            size_bytes,
            headers_to_json(&message.headers),
            &message.sent_at,
            message.received_at.as_deref(),
            &now,
        ],
    )?;
    change_log::append(
        conn,
        ENTITY,
        &message.id,
        Op::Insert,
        &json!({
            "id": &message.id,
            "accountId": &message.account_id,
            "remoteKey": &message.remote_key,
            "folderId": &message.folder_id,
        })
        .to_string(),
    )?;
    let stored = get(conn, &message.id)
        .map_err(|error| StoreError::Data(format!("message {} unreadable: {error}", message.id)))?
        .ok_or_else(|| StoreError::Data(format!("message {} missing after insert", message.id)))?;
    Ok(UpsertOutcome {
        message: stored,
        inserted: true,
        updated: false,
    })
}

/// Finds an existing row whose provider locator or `Message-ID` identifies the
/// same physical mail (see [`upsert`] stages 2 and 3).
fn find_reidentifiable(conn: &Connection, message: &NewMessage) -> Result<Option<StoredMessage>> {
    if let (Some(folder_id), Some(uid), Some(uid_validity)) = (
        message.folder_id.as_deref(),
        message.uid.as_deref(),
        message.uid_validity,
    ) {
        let mut statement = conn.prepare(
            "SELECT * FROM messages
              WHERE account_id = ?1 AND folder_id = ?2 AND uid = ?3 AND uidvalidity = ?4
                AND COALESCE(json_extract(provider_ref_json, '$.kind'), '') <> 'unresolved'
              LIMIT 1",
        )?;
        let mut rows = statement.query(params![
            &message.account_id,
            folder_id,
            uid,
            i64::from(uid_validity)
        ])?;
        if let Some(row) = rows.next()? {
            return Ok(Some(from_row(row)?));
        }
    }

    if let Some(uidl) = message.pop3_uidl.as_deref() {
        let mut statement = conn
            .prepare("SELECT * FROM messages WHERE account_id = ?1 AND pop3_uidl = ?2 LIMIT 1")?;
        let mut rows = statement.query(params![&message.account_id, uidl])?;
        if let Some(row) = rows.next()? {
            return Ok(Some(from_row(row)?));
        }
    }

    if message.message_id.trim().is_empty() {
        return Ok(None);
    }
    let Some(folder_id) = message.folder_id.as_deref() else {
        return Ok(None);
    };
    let mut statement = conn.prepare(
        "SELECT * FROM messages
          WHERE account_id = ?1 AND folder_id = ?2 AND message_id = ?3
            AND remote_key NOT GLOB 'localEml:*'
            AND ABS(julianday(sent_at) - julianday(?4)) <= ?5
          ORDER BY ABS(julianday(sent_at) - julianday(?4)) ASC
          LIMIT 1",
    )?;
    let mut rows = statement.query(params![
        &message.account_id,
        folder_id,
        &message.message_id,
        &message.sent_at,
        MESSAGE_ID_WINDOW_DAYS
    ])?;
    match rows.next()? {
        Some(row) => Ok(Some(from_row(row)?)),
        None => Ok(None),
    }
}

/// Applies a flag patch; an unchanged value is not a write (no `change_log`
/// row). A read-state change also adjusts the owning folder's unread count in
/// the same transaction (API §5.6), logged as a `folders` update.
///
/// Returns `None` for an unknown message.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the row or folder cannot be written.
pub fn update_flags(
    conn: &Connection,
    id: &str,
    flags: &MessageFlags,
) -> Result<Option<StoredMessage>> {
    let Some(current) = get(conn, id)? else {
        return Ok(None);
    };
    if flags.is_empty() {
        return Ok(Some(current));
    }

    let read = flags.read.unwrap_or(current.is_read);
    let starred = flags.starred.unwrap_or(current.is_starred);
    let junk = flags.junk.unwrap_or(current.is_junk);
    let answered = flags.answered.unwrap_or(current.is_answered);
    let forwarded = flags.forwarded.unwrap_or(current.is_forwarded);
    let draft = flags.draft.unwrap_or(current.is_draft);
    let read_changed = read != current.is_read;
    let changed = read_changed
        || starred != current.is_starred
        || junk != current.is_junk
        || answered != current.is_answered
        || forwarded != current.is_forwarded
        || draft != current.is_draft;
    if !changed {
        return Ok(Some(current));
    }

    let now = now_iso();
    conn.execute(
        "UPDATE messages
            SET is_read = ?1, is_starred = ?2, is_junk = ?3, is_answered = ?4,
                is_forwarded = ?5, is_draft = ?6, updated_at = ?7
          WHERE id = ?8",
        params![read, starred, junk, answered, forwarded, draft, &now, id],
    )?;
    change_log::append(
        conn,
        ENTITY,
        id,
        Op::Update,
        &json!({
            "id": id,
            "isRead": read,
            "isStarred": starred,
            "isJunk": junk,
            "isAnswered": answered,
            "isForwarded": forwarded,
            "isDraft": draft,
        })
        .to_string(),
    )?;

    if read_changed {
        if let Some(folder_id) = current.folder_id.as_deref() {
            let delta: i64 = if read { -1 } else { 1 };
            adjust_folder_unread(conn, folder_id, delta, &now)?;
        }
        if let Some(thread_id) = current.thread_id.as_deref() {
            super::threads::recount(conn, thread_id)?;
        }
    }
    get(conn, id)
}

/// Sets one message's read flag ([`update_flags`] convenience).
///
/// # Errors
///
/// See [`update_flags`].
pub fn set_read(conn: &Connection, id: &str, is_read: bool) -> Result<Option<StoredMessage>> {
    update_flags(
        conn,
        id,
        &MessageFlags {
            read: Some(is_read),
            ..MessageFlags::default()
        },
    )
}

/// Updates unread counts after an account-scoped bulk move or delete.
///
/// # Errors
/// Returns a store error if a folder count or its change-log row cannot be updated.
pub fn reflect_unread_relocation(
    conn: &Connection,
    before: Option<&str>,
    after: Option<&str>,
) -> Result<()> {
    if before != after {
        let now = now_iso();
        if let Some(id) = before {
            adjust_folder_unread(conn, id, -1, &now)?;
        }
        if let Some(id) = after {
            adjust_folder_unread(conn, id, 1, &now)?;
        }
    }
    Ok(())
}

/// Applies `delta` to a folder's unread count (never below zero) and logs it.
fn adjust_folder_unread(conn: &Connection, folder_id: &str, delta: i64, now: &str) -> Result<()> {
    let changed = conn.execute(
        "UPDATE folders
            SET unread_count = MAX(0, unread_count + ?1), updated_at = ?2
          WHERE id = ?3",
        params![delta, now, folder_id],
    )?;
    if changed == 0 {
        return Ok(());
    }
    let (account_id, path, unread): (String, String, i64) = conn.query_row(
        "SELECT account_id, path, unread_count FROM folders WHERE id = ?1",
        [folder_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    change_log::append(
        conn,
        FOLDER_ENTITY,
        folder_id,
        Op::Update,
        &json!({
            "id": folder_id,
            "accountId": account_id,
            "path": path,
            "unread": unread,
            "reason": "read-state",
        })
        .to_string(),
    )?;
    Ok(())
}

/// Moves a message to another folder (local mirror of a server move).
///
/// Returns `None` for an unknown message; an already-current folder is a no-op.
///
/// # Errors
///
/// Returns [`StoreError::Data`] for a blank folder id and
/// [`StoreError::NotFound`] when the target folder does not exist.
pub fn move_to_folder(
    conn: &Connection,
    id: &str,
    folder_id: &str,
) -> Result<Option<StoredMessage>> {
    move_with_locator(conn, id, folder_id, None)
}

/// Moves a message and records the adapter's new locator in the same write.
///
/// # Errors
///
/// See [`move_to_folder`]. Call in a transaction with any folder creation.
pub fn move_with_locator(
    conn: &Connection,
    id: &str,
    folder_id: &str,
    locator: Option<&MessageLocator>,
) -> Result<Option<StoredMessage>> {
    let folder_id = folder_id.trim();
    if folder_id.is_empty() {
        return Err(StoreError::Data(
            "target folder id must not be empty".to_owned(),
        ));
    }
    let Some(current) = get(conn, id)? else {
        return Ok(None);
    };
    if !folder_exists(conn, folder_id)? {
        return Err(StoreError::NotFound(format!("folder {folder_id}")));
    }
    if current.folder_id.as_deref() == Some(folder_id) && locator.is_none() {
        return Ok(Some(current));
    }
    let provider_ref = locator.map(|value| json!(value).to_string());
    let mut remote_key = None;
    let mut uid = None;
    if let Some(MessageLocator::Resolved { id, .. }) = locator {
        uid = Some(id.as_str());
        if current.remote_key.starts_with("graph:") {
            remote_key = Some(graph_remote_key(id));
        } else if current.remote_key.starts_with("ews:") {
            remote_key = Some(ews_remote_key(id));
        }
    }
    let now = now_iso();
    conn.execute(
        "UPDATE messages SET folder_id = ?1, updated_at = ?2,
                provider_ref_json = COALESCE(?3, provider_ref_json),
                remote_key = COALESCE(?4, remote_key), uid = COALESCE(?5, uid)
          WHERE id = ?6",
        params![folder_id, &now, provider_ref, remote_key, uid, id],
    )?;
    change_log::append(
        conn,
        ENTITY,
        id,
        Op::Update,
        &json!({ "id": id, "folderId": folder_id }).to_string(),
    )?;
    get(conn, id)
}

/// Moves the junk mirror and adjusts both unread counts inside the caller's transaction.
///
/// # Errors
/// Returns an error if the move or either unread count cannot be stored.
pub fn move_junk(
    conn: &Connection,
    current: &StoredMessage,
    folder_id: &str,
    locator: Option<&MessageLocator>,
) -> Result<()> {
    move_with_locator(conn, &current.id, folder_id, locator)?;
    if !current.is_read && current.folder_id.as_deref() != Some(folder_id) {
        let now = now_iso();
        if let Some(source) = current.folder_id.as_deref() {
            adjust_folder_unread(conn, source, -1, &now)?;
        }
        adjust_folder_unread(conn, folder_id, 1, &now)?;
    }
    Ok(())
}

/// Deletes a message row (cascades attachments, tags, categories and tasks).
///
/// Returns `false` for an unknown id.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the delete fails.
pub fn delete(conn: &Connection, id: &str) -> Result<bool> {
    let Some(message) = get(conn, id)? else {
        return Ok(false);
    };
    conn.execute("DELETE FROM messages WHERE id = ?1", [id])?;
    if let Some(thread_id) = message.thread_id.as_deref() {
        super::threads::recount(conn, thread_id)?;
    }
    super::task_labels::prune_deleted_tasks(conn)?;
    change_log::append(
        conn,
        ENTITY,
        id,
        Op::Delete,
        &json!({ "id": id }).to_string(),
    )?;
    Ok(true)
}

/// Records the provider arrival time reported by a fetch pass.
///
/// Returns `false` for an unknown id.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the update fails.
pub fn set_received_at(conn: &Connection, id: &str, received_at: &str) -> Result<bool> {
    let now = now_iso();
    let changed = conn.execute(
        "UPDATE messages SET received_at = ?1, updated_at = ?2 WHERE id = ?3",
        params![received_at, &now, id],
    )?;
    if changed == 0 {
        return Ok(false);
    }
    change_log::append(
        conn,
        ENTITY,
        id,
        Op::Update,
        &json!({ "id": id, "receivedAt": received_at }).to_string(),
    )?;
    Ok(true)
}

/// Messages still waiting for extraction, with first attempts before retries.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the rows cannot be read.
pub fn pending_extraction(conn: &Connection, limit: u32) -> Result<Vec<StoredMessage>> {
    let limit = i64::from(limit.clamp(1, 1_000));
    let mut statement = conn.prepare(
        "SELECT * FROM messages WHERE extracted_at IS NULL
         ORDER BY extraction_note IS NOT NULL ASC,
                  CASE WHEN extraction_note IS NOT NULL THEN updated_at END ASC,
                  sent_at ASC, id ASC LIMIT ?1",
    )?;
    let mut rows = statement.query([limit])?;
    let mut messages = Vec::new();
    while let Some(row) = rows.next()? {
        messages.push(from_row(row)?);
    }
    Ok(messages)
}

/// Records a failed attempt while keeping the message eligible for later retry.
pub fn defer_extraction(conn: &Connection, id: &str) -> Result<()> {
    let now = now_iso();
    let changed = conn.execute(
        "UPDATE messages SET extraction_note = 'retry', updated_at = ?1
          WHERE id = ?2 AND extracted_at IS NULL",
        params![&now, id],
    )?;
    if changed > 0 {
        change_log::append(
            conn,
            ENTITY,
            id,
            Op::Update,
            &json!({ "id": id, "extractionDeferred": true }).to_string(),
        )?;
    }
    Ok(())
}

/// Stamps a message as extracted, with an optional note.
///
/// Returns `false` for an unknown id.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the update fails.
pub fn mark_extracted(conn: &Connection, id: &str, note: Option<&str>) -> Result<bool> {
    let now = now_iso();
    let changed = conn.execute(
        "UPDATE messages SET extracted_at = ?1, extraction_note = ?2, updated_at = ?1
          WHERE id = ?3",
        params![&now, note, id],
    )?;
    if changed == 0 {
        return Ok(false);
    }
    change_log::append(
        conn,
        ENTITY,
        id,
        Op::Update,
        &json!({ "id": id, "extractedAt": now, "note": note }).to_string(),
    )?;
    Ok(true)
}

/* ---------------------------------- reads ----------------------------------- */

/// Reads the category ids of a set of messages, ordered by category id.
pub(super) fn category_ids_for(
    conn: &Connection,
    message_ids: &[String],
) -> Result<BTreeMap<String, Vec<String>>> {
    let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if message_ids.is_empty() {
        return Ok(grouped);
    }
    let placeholders = vec!["?"; message_ids.len()].join(",");
    let sql = format!(
        "SELECT message_id, category_id FROM mail_categories
          WHERE message_id IN ({placeholders})
          ORDER BY message_id ASC, category_id ASC"
    );
    let mut statement = conn.prepare(&sql)?;
    let mut rows = statement.query(params_from_iter(message_ids.iter()))?;
    while let Some(row) = rows.next()? {
        let message_id: String = row.get(0)?;
        let category_id: String = row.get(1)?;
        grouped.entry(message_id).or_default().push(category_id);
    }
    Ok(grouped)
}

/// Escapes `\`, `%` and `_` so a user search term matches literally
/// (`docs/rust/API_CONTRACT.md` §5.2).
fn escape_like(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        if matches!(character, '\\' | '%' | '_') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

fn page_limit(requested: Option<u32>) -> u32 {
    match requested {
        Some(limit) if limit > 0 => limit.min(MAX_PAGE_LIMIT),
        _ => DEFAULT_PAGE_LIMIT,
    }
}

/// One page of `GET /api/messages`: folder/account/category/unread/search
/// filters, frozen `(sentAt DESC, id DESC)` keyset order, next-page cursor.
///
/// An unknown folder or an undecodable cursor yields an empty/first page
/// instead of an error (API §1.5, §5.2).
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the page cannot be read.
pub fn list(conn: &Connection, filter: &MessageFilter) -> Result<MessagePage> {
    let limit = page_limit(filter.limit);
    let limit_rows = usize::try_from(limit).unwrap_or(usize::MAX);
    let mut conditions: Vec<String> = Vec::new();
    let mut values: Vec<SqlValue> = Vec::new();

    if let Some(account_id) = &filter.account_id {
        conditions.push("m.account_id = ?".to_owned());
        values.push(SqlValue::Text(account_id.clone()));
    }
    if let Some(folder) = filter
        .folder
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        conditions.push("f.path = ?".to_owned());
        values.push(SqlValue::Text(folder.to_owned()));
    }
    if filter.unread_only {
        conditions.push("m.is_read = 0".to_owned());
    }
    if let Some(search) = filter
        .search
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        conditions.push(
            "(m.subject LIKE ? ESCAPE '\\' OR m.from_email LIKE ? ESCAPE '\\'
               OR m.body_text LIKE ? ESCAPE '\\')"
                .to_owned(),
        );
        let pattern = format!("%{}%", escape_like(search));
        for _ in 0..3 {
            values.push(SqlValue::Text(pattern.clone()));
        }
    }
    let mut category_ids: Vec<&str> = filter
        .category_ids
        .iter()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .collect();
    category_ids.sort_unstable();
    category_ids.dedup();
    if !category_ids.is_empty() {
        let placeholders = vec!["?"; category_ids.len()].join(",");
        conditions.push(format!(
            "m.id IN (SELECT message_id FROM mail_categories WHERE category_id IN ({placeholders}))"
        ));
        for category_id in category_ids {
            values.push(SqlValue::Text(category_id.to_owned()));
        }
    }
    if let Some(cursor) = filter.cursor.as_deref().and_then(decode_cursor) {
        conditions.push("(m.sent_at < ? OR (m.sent_at = ? AND m.id < ?))".to_owned());
        values.push(SqlValue::Text(cursor.sent_at.clone()));
        values.push(SqlValue::Text(cursor.sent_at));
        values.push(SqlValue::Text(cursor.id));
    }

    let mut sql = String::from(
        "SELECT m.*, f.path AS folder_path FROM messages m
           LEFT JOIN folders f ON f.id = m.folder_id",
    );
    if !conditions.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&conditions.join(" AND "));
    }
    sql.push_str(" ORDER BY m.sent_at DESC, m.id DESC LIMIT ?");
    values.push(SqlValue::Integer(i64::from(limit) + 1));

    let mut statement = conn.prepare(&sql)?;
    let mut rows = statement.query(params_from_iter(values))?;
    let mut page: Vec<(StoredMessage, String)> = Vec::new();
    while let Some(row) = rows.next()? {
        let message = from_row(row)?;
        let folder_path: Option<String> = row.get("folder_path")?;
        page.push((message, folder_path.unwrap_or_default()));
    }
    let has_more = page.len() > limit_rows;
    if has_more {
        page.truncate(limit_rows);
    }
    let next_cursor = if has_more {
        page.last()
            .map(|(message, _)| encode_cursor(&message.sent_at, &message.id))
    } else {
        None
    };

    let ids: Vec<String> = page.iter().map(|(message, _)| message.id.clone()).collect();
    let mut categories = category_ids_for(conn, &ids)?;
    let items = page
        .into_iter()
        .map(|(message, folder)| {
            let assigned = categories.remove(&message.id).unwrap_or_default();
            message.to_list_item(&folder, assigned)
        })
        .collect();
    Ok(MessagePage { items, next_cursor })
}

/// Reads one message with its bodies, attachments, folder and categories.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the detail cannot be read.
pub fn detail(conn: &Connection, id: &str) -> Result<Option<MessageDetail>> {
    let Some(message) = get(conn, id)? else {
        return Ok(None);
    };
    let folder = match message.folder_id.as_deref() {
        Some(folder_id) => folder_path(conn, folder_id)?,
        None => None,
    };
    let attachments = attachments::list_meta(conn, id, false)?;
    let category_ids = category_ids_for(conn, std::slice::from_ref(&message.id))?
        .remove(&message.id)
        .unwrap_or_default();
    Ok(Some(MessageDetail {
        body: MessageBody {
            text: message.body_text.clone(),
            html: message.body_html.clone(),
        },
        is_read: message.is_read,
        attachments,
        folder,
        category_ids,
        message,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::change_log::Entry;
    use crate::db::Db;
    use crate::repos::attachments::{self, Disposition, NewAttachment};
    use mc_shared::api::MessageListResponse;
    use rusqlite::params;

    const ACCOUNT: &str = "acc-1";
    const OTHER_ACCOUNT: &str = "acc-2";
    const INBOX: &str = "fld-inbox";
    const ARCHIVE: &str = "fld-archive";
    const NOW: &str = "2026-11-12T00:00:00.000Z";

    fn store() -> Db {
        Db::open_in_memory().expect("in-memory store")
    }

    fn seed_account(db: &Db, id: &str, email: &str) {
        db.transaction(|tx| {
            tx.execute(
                "INSERT INTO accounts (id, provider, label, email, config_json, created_at, updated_at)
                 VALUES (?1, 'imap', 'work', ?2, '{}', ?3, ?3)",
                params![id, email, NOW],
            )?;
            Ok(())
        })
        .expect("seed account");
    }

    fn seed_folder(db: &Db, id: &str, path: &str, role: &str, unread: i64) {
        db.transaction(|tx| {
            tx.execute(
                "INSERT INTO folders
                     (id, account_id, path, name, role, unread_count, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?3, ?4, ?5, ?6, ?6)",
                params![id, ACCOUNT, path, role, unread, NOW],
            )?;
            Ok(())
        })
        .expect("seed folder");
    }

    fn seed_imap_account(db: &Db) {
        seed_account(db, ACCOUNT, "me@example.com");
        seed_folder(db, INBOX, "INBOX", "inbox", 0);
        seed_folder(db, ARCHIVE, "Archive", "archive", 0);
    }

    fn log(db: &Db) -> Vec<Entry> {
        db.read(|conn| change_log::entries_since(conn, 0, 500))
            .expect("change log")
    }

    fn message(id: &str, uid: u32, sent_at: &str) -> NewMessage {
        NewMessage {
            id: id.to_owned(),
            account_id: ACCOUNT.to_owned(),
            folder_id: Some(INBOX.to_owned()),
            thread_id: None,
            remote_key: imap_remote_key("INBOX", 7, uid),
            uid: Some(uid.to_string()),
            uid_validity: Some(7),
            pop3_uidl: None,
            provider_ref: None,
            message_id: format!("<{id}@example.com>"),
            in_reply_to: None,
            references: Vec::new(),
            from_name: Some("Alice".to_owned()),
            from_email: "alice@example.com".to_owned(),
            to: vec!["me@example.com".to_owned()],
            cc: Vec::new(),
            bcc: Vec::new(),
            reply_to: Vec::new(),
            subject: format!("Subject {id}"),
            snippet: None,
            body_text: "请在本周五前提交项目计划".to_owned(),
            body_html: None,
            keywords: Vec::new(),
            has_attachments: false,
            is_read: false,
            is_starred: false,
            is_junk: false,
            is_draft: false,
            is_answered: false,
            is_forwarded: false,
            size_bytes: Some(42),
            headers: BTreeMap::new(),
            sent_at: sent_at.to_owned(),
            received_at: None,
        }
    }

    fn insert(db: &Db, message: &NewMessage) -> UpsertOutcome {
        db.transaction(|tx| upsert(tx, message)).expect("upsert")
    }

    fn message_count(db: &Db) -> i64 {
        db.read(|conn| Ok(conn.query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))?))
            .expect("count messages")
    }

    fn seed_category(db: &Db, category_id: &str, message_id: &str) {
        db.transaction(|tx| {
            tx.execute(
                "INSERT INTO categories (id, name, created_at, updated_at)
                 VALUES (?1, ?1, ?2, ?2)",
                params![category_id, NOW],
            )?;
            tx.execute(
                "INSERT INTO mail_categories (message_id, category_id, created_at)
                 VALUES (?1, ?2, ?3)",
                params![message_id, category_id, NOW],
            )?;
            Ok(())
        })
        .expect("seed category");
    }

    #[test]
    fn remote_keys_match_the_frozen_provider_shapes() {
        assert_eq!(imap_remote_key("INBOX", 7, 42), "imap:INBOX:7:42");
        assert_eq!(pop3_remote_key(" 0001abc\r\n"), "pop3:0001abc");
        assert_eq!(graph_remote_key(" AAMkAD="), "graph:AAMkAD=");
        assert_eq!(ews_remote_key(" item-9 "), "ews:item-9");
    }

    #[test]
    fn an_unknown_remote_key_prefix_is_rejected_without_writing() {
        let db = store();
        seed_imap_account(&db);
        let mut broken = message("m1", 1, NOW);
        broken.remote_key = "carrier-pigeon:1".to_owned();

        let error = db
            .transaction(|tx| upsert(tx, &broken))
            .expect_err("unknown prefix");
        assert!(matches!(error, StoreError::Data(_)), "unexpected: {error}");
        assert_eq!(message_count(&db), 0);
        assert!(log(&db).is_empty());
    }

    #[test]
    fn unknown_account_and_folder_are_not_found() {
        let db = store();
        seed_imap_account(&db);

        let mut no_account = message("m1", 1, NOW);
        no_account.account_id = "missing".to_owned();
        let error = db
            .transaction(|tx| upsert(tx, &no_account))
            .expect_err("unknown account");
        assert!(
            matches!(error, StoreError::NotFound(_)),
            "unexpected: {error}"
        );

        let mut no_folder = message("m1", 1, NOW);
        no_folder.folder_id = Some("missing-folder".to_owned());
        let error = db
            .transaction(|tx| upsert(tx, &no_folder))
            .expect_err("unknown folder");
        assert!(
            matches!(error, StoreError::NotFound(_)),
            "unexpected: {error}"
        );
    }

    #[test]
    fn a_repeated_sync_of_the_same_remote_key_writes_nothing() {
        let db = store();
        seed_imap_account(&db);
        let first = insert(&db, &message("m1", 1, NOW));
        assert!(first.inserted && !first.updated);
        assert_eq!(message_count(&db), 1);

        let again = insert(&db, &message("m1", 1, NOW));
        assert!(!again.inserted && !again.updated, "a duplicate is a no-op");
        assert_eq!(again.message.id, first.message.id);
        assert_eq!(message_count(&db), 1);
        assert_eq!(log(&db).len(), 1, "only the first insert was logged");
        assert_eq!(log(&db)[0].entity, "messages");
        assert_eq!(log(&db)[0].op, Op::Insert);
    }

    #[test]
    fn pop3_uidl_dedupes_repeated_synchronisation() {
        let db = store();
        seed_account(&db, ACCOUNT, "me@example.com");
        let mut row = message("m1", 1, NOW);
        row.remote_key = pop3_remote_key("UIDL-1");
        row.uid = None;
        row.uid_validity = None;
        row.pop3_uidl = Some("UIDL-1".to_owned());
        row.folder_id = None;

        assert!(insert(&db, &row).inserted);
        assert!(!insert(&db, &row).inserted);
        assert_eq!(message_count(&db), 1);

        let stored = db
            .read(|conn| get(conn, "m1"))
            .expect("read back")
            .expect("row");
        assert_eq!(stored.pop3_uidl.as_deref(), Some("UIDL-1"));
    }

    #[test]
    fn an_imap_folder_rename_rekeys_the_existing_row() {
        let db = store();
        seed_imap_account(&db);
        assert!(insert(&db, &message("m1", 1, NOW)).inserted);

        let mut renamed = message("m1-new-id", 1, NOW);
        renamed.remote_key = imap_remote_key("INBOX (renamed)", 7, 1);
        let outcome = insert(&db, &renamed);

        assert!(
            !outcome.inserted && outcome.updated,
            "re-keyed, not duplicated"
        );
        assert_eq!(message_count(&db), 1);
        assert_eq!(
            outcome.message.remote_key,
            imap_remote_key("INBOX (renamed)", 7, 1)
        );
        let entries = log(&db);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].op, Op::Update);
        assert!(entries[1].payload.contains("\"reidentified\":true"));
    }

    #[test]
    fn a_reissued_provider_id_rekeys_by_message_id_and_folder() {
        let db = store();
        seed_imap_account(&db);
        assert!(insert(&db, &message("m1", 1, NOW)).inserted);

        // Same mail, new UID and UIDVALIDITY an hour later: only Message-ID,
        // folder and send time still identify it.
        let mut moved = message("m1-new-id", 2, "2026-11-12T01:00:00.000Z");
        moved.remote_key = imap_remote_key("INBOX", 8, 2);
        moved.uid_validity = Some(8);
        moved.message_id = "<m1@example.com>".to_owned();
        let outcome = insert(&db, &moved);

        assert!(!outcome.inserted && outcome.updated);
        assert_eq!(message_count(&db), 1);
        assert_eq!(outcome.message.remote_key, imap_remote_key("INBOX", 8, 2));
        assert_eq!(outcome.message.uid.as_deref(), Some("2"));
    }

    #[test]
    fn list_pages_by_keyset_without_gaps_or_duplicates() {
        let db = store();
        seed_imap_account(&db);
        let times = [
            "2026-11-12T01:00:00.000Z",
            "2026-11-12T02:00:00.000Z",
            "2026-11-12T03:00:00.000Z",
            "2026-11-12T04:00:00.000Z",
            "2026-11-12T05:00:00.000Z",
        ];
        for (index, sent_at) in times.iter().enumerate() {
            let uid = u32::try_from(index + 1).expect("small uid");
            insert(&db, &message(&format!("m{index}"), uid, sent_at));
        }

        let first = db
            .read(|conn| {
                list(
                    conn,
                    &MessageFilter {
                        limit: Some(2),
                        ..MessageFilter::default()
                    },
                )
            })
            .expect("first page");
        assert_eq!(first.items.len(), 2);
        assert_eq!(first.items[0].id, "m4");
        assert_eq!(first.items[1].id, "m3");
        let cursor = first.next_cursor.expect("more pages");

        let second = db
            .read(|conn| {
                list(
                    conn,
                    &MessageFilter {
                        limit: Some(2),
                        cursor: Some(cursor),
                        ..MessageFilter::default()
                    },
                )
            })
            .expect("second page");
        assert_eq!(
            second.items.iter().map(|item| &item.id).collect::<Vec<_>>(),
            ["m2", "m1"]
        );
        let cursor = second.next_cursor.expect("one more item");

        let third = db
            .read(|conn| {
                list(
                    conn,
                    &MessageFilter {
                        limit: Some(2),
                        cursor: Some(cursor),
                        ..MessageFilter::default()
                    },
                )
            })
            .expect("third page");
        assert_eq!(third.items.len(), 1);
        assert_eq!(third.items[0].id, "m0");
        assert!(third.next_cursor.is_none());

        // An undecodable cursor is ignored, never an error (API §1.5).
        let broken = db
            .read(|conn| {
                list(
                    conn,
                    &MessageFilter {
                        limit: Some(2),
                        cursor: Some("not-a-cursor".to_owned()),
                        ..MessageFilter::default()
                    },
                )
            })
            .expect("broken cursor");
        let wire = MessageListResponse {
            items: broken.items,
            next_cursor: broken.next_cursor,
        };
        assert_eq!(wire.items.len(), 2);
        assert_eq!(wire.items[0].id, "m4", "the first page is returned again");
        assert!(wire.next_cursor.is_some());

        // A zero limit falls back to the default (50), not to zero rows.
        let all = db
            .read(|conn| {
                list(
                    conn,
                    &MessageFilter {
                        limit: Some(0),
                        ..MessageFilter::default()
                    },
                )
            })
            .expect("default limit");
        assert_eq!(all.items.len(), 5);
    }

    #[test]
    fn keyset_paging_handles_equal_send_stamps_by_id() {
        let db = store();
        seed_imap_account(&db);
        for (uid, id) in [(1_u32, "m1"), (2, "m2"), (3, "m3")] {
            insert(&db, &message(id, uid, NOW));
        }

        let first = db
            .read(|conn| {
                list(
                    conn,
                    &MessageFilter {
                        limit: Some(2),
                        ..MessageFilter::default()
                    },
                )
            })
            .expect("first page");
        assert_eq!(
            first.items.iter().map(|item| &item.id).collect::<Vec<_>>(),
            ["m3", "m2"],
            "equal send stamps fall back to id DESC"
        );

        let second = db
            .read(|conn| {
                list(
                    conn,
                    &MessageFilter {
                        limit: Some(2),
                        cursor: first.next_cursor.clone(),
                        ..MessageFilter::default()
                    },
                )
            })
            .expect("second page");
        assert_eq!(
            second.items.iter().map(|item| &item.id).collect::<Vec<_>>(),
            ["m1"],
            "the cursor neither repeats nor skips a tied row"
        );
        assert!(second.next_cursor.is_none());
    }

    #[test]
    fn list_filters_by_account_folder_unread_and_search() {
        let db = store();
        seed_imap_account(&db);
        let mut inbox_alpha = message("m1", 1, "2026-11-12T01:00:00.000Z");
        inbox_alpha.subject = "Invoice from ACME".to_owned();
        insert(&db, &inbox_alpha);
        let mut read_cjk = message("m2", 2, "2026-11-12T02:00:00.000Z");
        read_cjk.subject = "季度报告".to_owned();
        read_cjk.is_read = true;
        insert(&db, &read_cjk);
        let mut percent = message("m3", 3, "2026-11-12T03:00:00.000Z");
        percent.folder_id = Some(ARCHIVE.to_owned());
        percent.remote_key = imap_remote_key("Archive", 9, 3);
        percent.uid_validity = Some(9);
        percent.subject = "100% done".to_owned();
        insert(&db, &percent);
        let mut bob = message("m4", 4, "2026-11-12T04:00:00.000Z");
        bob.from_email = "bob@example.com".to_owned();
        insert(&db, &bob);

        let ids = |filter: MessageFilter| -> Vec<String> {
            db.read(|conn| list(conn, &filter))
                .expect("list")
                .items
                .into_iter()
                .map(|item| item.id)
                .collect()
        };

        assert_eq!(
            ids(MessageFilter {
                search: Some("invoice".to_owned()),
                ..MessageFilter::default()
            }),
            ["m1"]
        );
        assert_eq!(
            ids(MessageFilter {
                search: Some("季度".to_owned()),
                ..MessageFilter::default()
            }),
            ["m2"],
            "CJK matches by substring"
        );
        assert_eq!(
            ids(MessageFilter {
                search: Some("%".to_owned()),
                ..MessageFilter::default()
            }),
            ["m3"],
            "a wildcard in the query is a literal"
        );
        assert_eq!(
            ids(MessageFilter {
                unread_only: true,
                ..MessageFilter::default()
            }),
            ["m4", "m3", "m1"]
        );
        assert_eq!(
            ids(MessageFilter {
                folder: Some("INBOX".to_owned()),
                ..MessageFilter::default()
            }),
            ["m4", "m2", "m1"]
        );
        assert_eq!(
            ids(MessageFilter {
                folder: Some("Archive".to_owned()),
                ..MessageFilter::default()
            }),
            ["m3"]
        );
        assert!(
            ids(MessageFilter {
                account_id: Some(OTHER_ACCOUNT.to_owned()),
                ..MessageFilter::default()
            })
            .is_empty(),
            "an unknown account filters to an empty page, never 404"
        );
        assert_eq!(
            ids(MessageFilter {
                search: Some("bob@example.com".to_owned()),
                ..MessageFilter::default()
            }),
            ["m4"],
            "the sender address is searched too"
        );
    }

    #[test]
    fn list_filters_by_any_category() {
        let db = store();
        seed_imap_account(&db);
        insert(&db, &message("m1", 1, "2026-11-12T01:00:00.000Z"));
        insert(&db, &message("m2", 2, "2026-11-12T02:00:00.000Z"));
        insert(&db, &message("m3", 3, "2026-11-12T03:00:00.000Z"));
        seed_category(&db, "cat-work", "m1");
        seed_category(&db, "cat-notice", "m2");

        let page = db
            .read(|conn| {
                list(
                    conn,
                    &MessageFilter {
                        category_ids: vec!["cat-work".to_owned(), "cat-notice".to_owned()],
                        ..MessageFilter::default()
                    },
                )
            })
            .expect("list");
        assert_eq!(
            page.items.iter().map(|item| &item.id).collect::<Vec<_>>(),
            ["m2", "m1"]
        );
        assert_eq!(page.items[0].category_ids, ["cat-notice"]);
        assert_eq!(page.items[1].category_ids, ["cat-work"]);

        let only_work = db
            .read(|conn| {
                list(
                    conn,
                    &MessageFilter {
                        category_ids: vec!["cat-work".to_owned()],
                        ..MessageFilter::default()
                    },
                )
            })
            .expect("list");
        assert_eq!(only_work.items.len(), 1);
        assert_eq!(only_work.items[0].id, "m1");
    }

    #[test]
    fn snippet_collapses_whitespace_and_truncates_by_code_point() {
        assert_eq!(snippet("  hello \n\t world  "), "hello world");
        let exact: String = "a".repeat(SNIPPET_MAX_CHARS);
        assert_eq!(snippet(&exact), exact, "no ellipsis when nothing was cut");
        let long: String = "字".repeat(SNIPPET_MAX_CHARS + 10);
        let cut = snippet(&long);
        assert_eq!(cut.chars().count(), SNIPPET_MAX_CHARS + 1);
        assert!(cut.ends_with('…'));
    }

    #[test]
    fn detail_returns_bodies_attachments_folder_and_categories() {
        let db = store();
        seed_imap_account(&db);
        let mut row = message("m1", 1, NOW);
        row.body_html = Some("<p>sanitised</p>".to_owned());
        row.has_attachments = true;
        insert(&db, &row);
        seed_category(&db, "cat-work", "m1");
        db.transaction(|tx| {
            attachments::insert(
                tx,
                &NewAttachment {
                    disposition: Disposition::Attachment,
                    ..NewAttachment::metadata("att-1", "m1", "report.pdf", "application/pdf", 12)
                },
            )?;
            attachments::insert(
                tx,
                &NewAttachment {
                    part_id: Some("1.1".to_owned()),
                    disposition: Disposition::Inline,
                    ..NewAttachment::metadata("att-2", "m1", "logo.png", "image/png", 4)
                },
            )?;
            Ok(())
        })
        .expect("attachments");

        let stored_detail = db
            .read(|conn| detail(conn, "m1"))
            .expect("detail")
            .expect("known message");
        assert_eq!(stored_detail.folder.as_deref(), Some("INBOX"));
        assert!(!stored_detail.is_read);
        assert_eq!(stored_detail.body.text, "请在本周五前提交项目计划");
        assert_eq!(stored_detail.body.html.as_deref(), Some("<p>sanitised</p>"));
        assert_eq!(stored_detail.category_ids, ["cat-work"]);
        assert_eq!(
            stored_detail.attachments.len(),
            1,
            "inline parts are excluded"
        );
        assert_eq!(stored_detail.attachments[0].filename, "report.pdf");
        assert_eq!(stored_detail.attachments[0].size, 12);
        assert_eq!(stored_detail.message.id, "m1");

        assert!(
            db.read(|conn| detail(conn, "nope"))
                .expect("unknown detail")
                .is_none()
        );
    }

    #[test]
    fn read_state_changes_the_flag_the_folder_count_and_the_log() {
        let db = store();
        seed_account(&db, ACCOUNT, "me@example.com");
        seed_folder(&db, INBOX, "INBOX", "inbox", 2);
        insert(&db, &message("m1", 1, NOW));

        let read = db
            .transaction(|tx| set_read(tx, "m1", true))
            .expect("mark read")
            .expect("known message");
        assert!(read.is_read);
        let unread: i64 = db
            .read(|conn| {
                Ok(conn.query_row(
                    "SELECT unread_count FROM folders WHERE id = ?1",
                    [INBOX],
                    |row| row.get(0),
                )?)
            })
            .expect("folder count");
        assert_eq!(unread, 1, "the local folder count follows the read flag");

        let entries = log(&db);
        assert_eq!(entries.len(), 3, "insert + message update + folder update");
        assert_eq!(entries[0].entity, "messages");
        assert_eq!(entries[0].op, Op::Insert);
        assert_eq!(entries[1].entity, "messages");
        assert_eq!(entries[1].op, Op::Update);
        assert_eq!(entries[2].entity, "folders");
        assert_eq!(entries[2].op, Op::Update);

        let again = db
            .transaction(|tx| set_read(tx, "m1", true))
            .expect("idempotent read")
            .expect("known message");
        assert!(again.is_read);
        assert_eq!(log(&db).len(), 3, "an unchanged flag writes nothing");

        let unread_again = db
            .transaction(|tx| set_read(tx, "m1", false))
            .expect("mark unread")
            .expect("known message");
        assert!(!unread_again.is_read);
        let unread: i64 = db
            .read(|conn| {
                Ok(conn.query_row(
                    "SELECT unread_count FROM folders WHERE id = ?1",
                    [INBOX],
                    |row| row.get(0),
                )?)
            })
            .expect("folder count");
        assert_eq!(unread, 2);
        assert_eq!(log(&db).len(), 5);
    }

    #[test]
    fn unknown_messages_yield_none_and_never_a_log_row() {
        let db = store();
        seed_imap_account(&db);
        assert!(
            db.transaction(|tx| set_read(tx, "missing", true))
                .expect("set read")
                .is_none()
        );
        assert!(
            db.transaction(|tx| move_to_folder(tx, "missing", ARCHIVE))
                .expect("move")
                .is_none()
        );
        assert!(!db.transaction(|tx| delete(tx, "missing")).expect("delete"));
        assert!(log(&db).is_empty());
    }

    #[test]
    fn move_and_delete_write_one_log_row_each() {
        let db = store();
        seed_imap_account(&db);
        insert(&db, &message("m1", 1, NOW));

        let moved = db
            .transaction(|tx| move_to_folder(tx, "m1", ARCHIVE))
            .expect("move")
            .expect("known message");
        assert_eq!(moved.folder_id.as_deref(), Some(ARCHIVE));
        assert_eq!(log(&db).len(), 2);
        assert_eq!(log(&db)[1].op, Op::Update);

        let moved_again = db
            .transaction(|tx| move_to_folder(tx, "m1", ARCHIVE))
            .expect("move again")
            .expect("known message");
        assert_eq!(moved_again.folder_id.as_deref(), Some(ARCHIVE));
        assert_eq!(
            log(&db).len(),
            2,
            "moving to the same folder writes nothing"
        );

        assert!(db.transaction(|tx| delete(tx, "m1")).expect("delete"));
        assert_eq!(message_count(&db), 0);
        assert_eq!(log(&db).len(), 3);
        assert_eq!(log(&db)[2].op, Op::Delete);
        assert!(!db.transaction(|tx| delete(tx, "m1")).expect("delete again"));
    }

    #[test]
    fn fetching_a_moved_message_replaces_only_its_unresolved_locator() {
        let db = store();
        seed_imap_account(&db);
        let original = message("m1", 1, NOW);
        insert(&db, &original);
        db.transaction(|tx| {
            move_with_locator(tx, "m1", ARCHIVE, Some(&MessageLocator::Unresolved))
        })
        .expect("record unresolved move");

        let stale = insert(&db, &original);
        assert_eq!(
            stale.message.move_locator(),
            Some(MessageLocator::Unresolved)
        );
        assert_eq!(stale.message.folder_id.as_deref(), Some(ARCHIVE));

        let archive_path = db
            .read(|conn| folder_path(conn, ARCHIVE))
            .expect("lookup folder")
            .expect("archive path");
        let mut fetched = original.clone();
        fetched.id = "rediscovered".to_owned();
        fetched.folder_id = Some(ARCHIVE.to_owned());
        fetched.uid = Some("19".to_owned());
        fetched.remote_key = imap_remote_key(&archive_path, 7, 19);
        let refreshed = insert(&db, &fetched);
        assert!(refreshed.updated);
        assert_eq!(refreshed.message.id, "m1");
        assert_eq!(refreshed.message.uid.as_deref(), Some("19"));
        assert_eq!(refreshed.message.move_locator(), None);
        assert_eq!(message_count(&db), 1);
    }

    #[test]
    fn extraction_queue_is_oldest_first_and_marking_stamps_the_row() {
        let db = store();
        seed_imap_account(&db);
        insert(&db, &message("m2", 2, "2026-11-12T02:00:00.000Z"));
        insert(&db, &message("m1", 1, "2026-11-12T01:00:00.000Z"));

        let pending = db
            .read(|conn| pending_extraction(conn, 10))
            .expect("pending");
        assert_eq!(
            pending.iter().map(|row| &row.id).collect::<Vec<_>>(),
            ["m1", "m2"]
        );

        assert!(
            db.transaction(|tx| mark_extracted(tx, "m1", Some("no tasks")))
                .expect("mark extracted")
        );
        let pending = db
            .read(|conn| pending_extraction(conn, 10))
            .expect("pending");
        assert_eq!(
            pending.iter().map(|row| &row.id).collect::<Vec<_>>(),
            ["m2"]
        );

        let stored = db.read(|conn| get(conn, "m1")).expect("get").expect("row");
        assert!(stored.extracted_at.is_some());
        assert_eq!(stored.extraction_note.as_deref(), Some("no tasks"));
        assert!(
            !db.transaction(|tx| mark_extracted(tx, "missing", None))
                .expect("unknown")
        );
    }

    #[test]
    fn received_at_and_flags_round_trip() {
        let db = store();
        seed_imap_account(&db);
        insert(&db, &message("m1", 1, NOW));

        assert!(
            db.transaction(|tx| set_received_at(tx, "m1", "2026-11-12T00:00:01.000Z"))
                .expect("received at")
        );
        let stored = db.read(|conn| get(conn, "m1")).expect("get").expect("row");
        assert_eq!(
            stored.received_at.as_deref(),
            Some("2026-11-12T00:00:01.000Z")
        );

        let flagged = db
            .transaction(|tx| {
                update_flags(
                    tx,
                    "m1",
                    &MessageFlags {
                        starred: Some(true),
                        junk: Some(true),
                        ..MessageFlags::default()
                    },
                )
            })
            .expect("flags")
            .expect("row");
        assert!(flagged.is_starred && flagged.is_junk && !flagged.is_read);
        assert_eq!(log(&db).len(), 3);
    }

    #[test]
    fn raw_email_projection_carries_threading_headers_and_recipients() {
        let db = store();
        seed_imap_account(&db);
        let mut row = message("m1", 9, NOW);
        row.in_reply_to = Some("<parent@example.com>".to_owned());
        row.references = vec![
            "<root@example.com>".to_owned(),
            "<parent@example.com>".to_owned(),
        ];
        row.cc = vec!["carol@example.com".to_owned()];
        row.headers
            .insert("list-id".to_owned(), "news.example.com".to_owned());
        insert(&db, &row);

        let stored = db.read(|conn| get(conn, "m1")).expect("get").expect("row");
        assert_eq!(stored.in_reply_to.as_deref(), Some("<parent@example.com>"));
        assert_eq!(stored.references.len(), 2);
        let projected = stored.to_raw_email();
        assert_eq!(projected.uid, "9");
        assert_eq!(projected.cc, ["carol@example.com"]);
        assert_eq!(
            projected.headers.get("list-id").map(String::as_str),
            Some("news.example.com")
        );
        assert_eq!(projected.thread_id, None);
    }

    #[test]
    fn folder_resolution_follows_the_frozen_rules() {
        let db = store();
        seed_imap_account(&db);
        seed_folder(&db, "fld-sent", "Sent Items", "sent", 0);
        let resolve = |account: Option<&str>, folder: Option<&str>| -> String {
            db.read(|conn| resolve_folder_path(conn, account, folder))
                .expect("resolve")
        };

        assert_eq!(resolve(None, None), "INBOX");
        assert_eq!(resolve(Some(ACCOUNT), None), "INBOX");
        assert_eq!(resolve(Some(ACCOUNT), Some("Sent Items")), "Sent Items");
        assert_eq!(resolve(Some(ACCOUNT), Some("sent")), "Sent Items");
        assert_eq!(resolve(Some(ACCOUNT), Some("SENT")), "Sent Items");
        assert_eq!(
            resolve(Some(ACCOUNT), Some("sent items")),
            "Sent Items",
            "a case-insensitive path matches last"
        );
        assert_eq!(
            resolve(Some(ACCOUNT), Some("junk")),
            "junk",
            "an unmatched non-inbox role stays literal"
        );
        assert_eq!(
            resolve(Some(OTHER_ACCOUNT), Some("inbox")),
            "INBOX",
            "an unmatched inbox falls back to the literal INBOX"
        );
        assert_eq!(
            resolve(None, Some("sent")),
            "sent",
            "without an account there is no role resolution"
        );
    }

    #[test]
    fn an_explicit_snippet_wins_over_the_body() {
        let db = store();
        seed_imap_account(&db);
        let mut row = message("m1", 1, NOW);
        row.snippet = Some("custom preview".to_owned());
        insert(&db, &row);
        let page = db
            .read(|conn| list(conn, &MessageFilter::default()))
            .expect("list");
        assert_eq!(page.items[0].snippet, "custom preview");
    }
}
