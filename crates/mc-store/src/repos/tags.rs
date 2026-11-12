//! Tags repository: user labels and the rule-produced category projection.
//!
//! Two many-to-many families live here because they answer the same question —
//! "what is attached to this message?" — and both are recomputed in bulk:
//!
//! * **user labels** (`tags` + `mail_tags`, Thunderbird's tags): a named,
//!   optionally coloured label the user attaches by hand. [`replace_tags`]
//!   applies a target set idempotently: it compares the desired set with the
//!   stored one and writes only the difference, so re-running a sync produces no
//!   writes and no `change_log` rows.
//! * **classification projection** (`mail_categories`, the wire's
//!   `domain::Tag`): the categories a rule matched for one message, plus the
//!   first rule that produced each category (`rule_id` has no foreign key on
//!   purpose — a rule deleted mid-recompute must not abort the recompute).
//!   [`replace_mail_categories`] is the idempotent apply step the classification
//!   lane calls per message: unchanged results write nothing (AC-M1-12's
//!   "重算幂等").
//!
//! `domain::Tag` carries an `id`; the projection table uses the composite
//! primary key instead, so [`MailCategory`] exposes the pair honestly rather
//! than inventing an id. The label side does have a real id ([`Tag`]).
//!
//! Every write appends one `change_log` row inside the caller's transaction
//! (AC-M1-21). Functions take `&Connection` so they compose with [`Db::read`]
//! and [`Db::transaction`]; a write MUST run inside `Db::transaction`.
//!
//! [`Db::read`]: crate::db::Db::read
//! [`Db::transaction`]: crate::db::Db::transaction

use chrono::{SecondsFormat, Utc};
use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};
use serde_json::json;
use uuid::Uuid;

use crate::change_log::{self, Op};
use crate::db::{Result, StoreError};
use crate::repos::categories;

/// Change-log entity name for label definition rows.
const TAG_ENTITY: &str = "tags";

/// Change-log entity name for message↔label links.
const MAIL_TAG_ENTITY: &str = "mail_tags";

/// Change-log entity name for the rule-produced category projection.
const MAIL_CATEGORY_ENTITY: &str = "mail_categories";

/// One user label (the `tags` row), including its write timestamps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tag {
    /// Stable id.
    pub id: String,
    /// Unique label name.
    pub name: String,
    /// Optional `#RRGGBB`-style colour; free text, as stored.
    pub color: Option<String>,
    /// ISO 8601 creation stamp.
    pub created_at: String,
    /// ISO 8601 update stamp.
    pub updated_at: String,
}

impl Tag {
    fn from_row(row: &Row<'_>) -> Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            name: row.get("name")?,
            color: row.get("color")?,
            created_at: row.get("created_at")?,
            updated_at: row.get("updated_at")?,
        })
    }
}

/// One message↔label link with the label it points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageTag {
    /// Local message id.
    pub message_id: String,
    /// The attached label.
    pub tag: Tag,
}

/// One message↔category classification row (`domain::Tag` without the id the
/// table does not have).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailCategory {
    /// Local message id.
    pub message_id: String,
    /// Matched category id.
    pub category_id: String,
    /// First rule that matched this category, when a rule produced it.
    pub rule_id: Option<String>,
    /// ISO 8601 stamp of the first classification.
    pub created_at: String,
}

/// One classification hit: the category plus the rule that matched it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategoryHit {
    /// Matched category id.
    pub category_id: String,
    /// The rule that produced the hit (`None` for a manual assignment).
    pub rule_id: Option<String>,
}

/// The mutable fields of a label (`PATCH`-style): `None` keeps the stored
/// value, `Some(None)` clears the nullable colour, `Some(Some(_))` replaces it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TagPatch {
    /// New name, when present.
    pub name: Option<String>,
    /// New colour: absent keeps, `Some(None)` clears.
    pub color: Option<Option<String>>,
}

/// Current UTC time in the store's timestamp format.
fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn tag_payload(tag: &Tag) -> String {
    json!({"id": tag.id, "name": tag.name, "color": tag.color}).to_string()
}

fn mail_tag_payload(message_id: &str, tag_id: &str) -> String {
    json!({"messageId": message_id, "tagId": tag_id}).to_string()
}

fn mail_category_payload(message_id: &str, category_id: &str, rule_id: Option<&str>) -> String {
    json!({
        "messageId": message_id,
        "categoryId": category_id,
        "ruleId": rule_id,
    })
    .to_string()
}

/// Builds `?, ?, ...` for an `IN (...)` list of `params.len()` bindings.
fn placeholders(len: usize) -> String {
    let mut sql = String::new();
    for index in 0..len {
        if index > 0 {
            sql.push_str(", ");
        }
        sql.push('?');
    }
    sql
}

fn require_message(conn: &Connection, message_id: &str) -> Result<()> {
    let found: Option<String> = conn
        .query_row(
            "SELECT id FROM messages WHERE id = ?1",
            [message_id],
            |row| row.get(0),
        )
        .optional()?;
    if found.is_none() {
        return Err(StoreError::NotFound(format!("message {message_id}")));
    }
    Ok(())
}

fn require_tag(conn: &Connection, tag_id: &str) -> Result<()> {
    let found: Option<String> = conn
        .query_row("SELECT id FROM tags WHERE id = ?1", [tag_id], |row| {
            row.get(0)
        })
        .optional()?;
    if found.is_none() {
        return Err(StoreError::NotFound(format!("tag {tag_id}")));
    }
    Ok(())
}

fn validate_tag_name(conn: &Connection, name: &str, except: Option<&str>) -> Result<String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(StoreError::Data("tag name must not be empty".to_owned()));
    }
    let clash: Option<String> = conn
        .query_row("SELECT id FROM tags WHERE name = ?1", [name], |row| {
            row.get(0)
        })
        .optional()?;
    if clash.is_some_and(|clash| Some(clash.as_str()) != except) {
        return Err(StoreError::Conflict(format!(
            "a tag named `{name}` already exists"
        )));
    }
    Ok(name.to_owned())
}

fn normalise_color(color: Option<&str>) -> Option<String> {
    color
        .map(str::trim)
        .filter(|color| !color.is_empty())
        .map(str::to_owned)
}

fn query_tags(conn: &Connection, sql: &str, bindings: &[String]) -> Result<Vec<(String, Tag)>> {
    let mut statement = conn.prepare(sql)?;
    let mut rows = statement.query(params_from_iter(bindings.iter()))?;
    let mut tags = Vec::new();
    while let Some(row) = rows.next()? {
        tags.push((row.get("message_id")?, Tag::from_row(row)?));
    }
    Ok(tags)
}

/// Lists every label in name order.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when rows cannot be read.
pub fn list_tags(conn: &Connection) -> Result<Vec<Tag>> {
    let mut statement = conn.prepare(
        "SELECT id, name, color, created_at, updated_at FROM tags ORDER BY name ASC, id ASC",
    )?;
    let mut rows = statement.query([])?;
    let mut tags = Vec::new();
    while let Some(row) = rows.next()? {
        tags.push(Tag::from_row(row)?);
    }
    Ok(tags)
}

/// Reads one label; `None` when the id is unknown.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the row cannot be read.
pub fn get_tag(conn: &Connection, id: &str) -> Result<Option<Tag>> {
    let mut statement =
        conn.prepare("SELECT id, name, color, created_at, updated_at FROM tags WHERE id = ?1")?;
    let mut rows = statement.query([id])?;
    match rows.next()? {
        Some(row) => Ok(Some(Tag::from_row(row)?)),
        None => Ok(None),
    }
}

/// Creates a label: trims the name, normalises an empty colour to `None`,
/// enforces uniqueness and appends the insert change row.
///
/// # Errors
///
/// Returns [`StoreError::Data`] for a blank name, [`StoreError::Conflict`] for a
/// duplicate name, and [`StoreError::Sqlite`] when the insert fails.
pub fn create_tag(conn: &Connection, name: &str, color: Option<&str>) -> Result<Tag> {
    let name = validate_tag_name(conn, name, None)?;
    let color = normalise_color(color);
    let id = Uuid::new_v4().to_string();
    let now = now_iso();
    conn.execute(
        "INSERT INTO tags (id, name, color, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?4)",
        params![&id, &name, color, &now],
    )?;
    let tag = get_tag(conn, &id)?
        .ok_or_else(|| StoreError::Data("the created tag could not be read back".to_owned()))?;
    change_log::append(conn, TAG_ENTITY, &tag.id, Op::Insert, &tag_payload(&tag))?;
    Ok(tag)
}

/// Applies a label patch; a patch that changes nothing writes nothing (and logs
/// nothing). Returns `None` when the id is unknown.
///
/// # Errors
///
/// Returns [`StoreError::Data`] for a blank name, [`StoreError::Conflict`] for a
/// duplicate name, and [`StoreError::Sqlite`] when the update fails.
pub fn update_tag(conn: &Connection, id: &str, patch: &TagPatch) -> Result<Option<Tag>> {
    let Some(existing) = get_tag(conn, id)? else {
        return Ok(None);
    };
    let name = match &patch.name {
        Some(name) => validate_tag_name(conn, name, Some(id))?,
        None => existing.name.clone(),
    };
    let color = match &patch.color {
        Some(color) => normalise_color(color.as_deref()),
        None => existing.color.clone(),
    };
    if name == existing.name && color == existing.color {
        return Ok(Some(existing));
    }
    conn.execute(
        "UPDATE tags SET name = ?1, color = ?2, updated_at = ?3 WHERE id = ?4",
        params![&name, color, now_iso(), id],
    )?;
    let updated = get_tag(conn, id)?
        .ok_or_else(|| StoreError::Data("the updated tag could not be read back".to_owned()))?;
    change_log::append(
        conn,
        TAG_ENTITY,
        &updated.id,
        Op::Update,
        &tag_payload(&updated),
    )?;
    Ok(Some(updated))
}

/// Deletes a label and its links; every link removed by the cascade is logged
/// before the label row itself. Returns `false` when the id is unknown.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when a read or write fails.
pub fn delete_tag(conn: &Connection, id: &str) -> Result<bool> {
    let Some(existing) = get_tag(conn, id)? else {
        return Ok(false);
    };
    let mut statement = conn.prepare("SELECT message_id FROM mail_tags WHERE tag_id = ?1")?;
    let mut rows = statement.query([id])?;
    let mut message_ids = Vec::new();
    while let Some(row) = rows.next()? {
        message_ids.push(row.get::<_, String>(0)?);
    }
    drop(rows);
    drop(statement);

    for message_id in message_ids {
        change_log::append(
            conn,
            MAIL_TAG_ENTITY,
            &format!("{message_id}:{id}"),
            Op::Delete,
            &mail_tag_payload(&message_id, id),
        )?;
    }
    conn.execute("DELETE FROM tags WHERE id = ?1", [id])?;
    change_log::append(
        conn,
        TAG_ENTITY,
        id,
        Op::Delete,
        &json!({"id": id, "name": &existing.name}).to_string(),
    )?;
    Ok(true)
}

/// Attaches one label to one message. Idempotent: an existing link is kept (and
/// writes nothing) and the call returns `false`.
///
/// # Errors
///
/// Returns [`StoreError::NotFound`] for an unknown message or tag and
/// [`StoreError::Sqlite`] when the insert fails.
pub fn assign_tag(conn: &Connection, message_id: &str, tag_id: &str) -> Result<bool> {
    require_message(conn, message_id)?;
    require_tag(conn, tag_id)?;
    let inserted = conn.execute(
        "INSERT INTO mail_tags (message_id, tag_id, created_at) VALUES (?1, ?2, ?3)
         ON CONFLICT (message_id, tag_id) DO NOTHING",
        params![message_id, tag_id, now_iso()],
    )?;
    if inserted == 0 {
        return Ok(false);
    }
    change_log::append(
        conn,
        MAIL_TAG_ENTITY,
        &format!("{message_id}:{tag_id}"),
        Op::Insert,
        &mail_tag_payload(message_id, tag_id),
    )?;
    Ok(true)
}

/// Removes one label from one message; `false` when the link did not exist.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the delete fails.
pub fn unassign_tag(conn: &Connection, message_id: &str, tag_id: &str) -> Result<bool> {
    let removed = conn.execute(
        "DELETE FROM mail_tags WHERE message_id = ?1 AND tag_id = ?2",
        params![message_id, tag_id],
    )?;
    if removed == 0 {
        return Ok(false);
    }
    change_log::append(
        conn,
        MAIL_TAG_ENTITY,
        &format!("{message_id}:{tag_id}"),
        Op::Delete,
        &mail_tag_payload(message_id, tag_id),
    )?;
    Ok(true)
}

/// Every label attached to one message, in attach order.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when rows cannot be read.
pub fn tags_for_message(conn: &Connection, message_id: &str) -> Result<Vec<Tag>> {
    Ok(tags_for_messages(conn, &[message_id.to_owned()])?
        .into_iter()
        .map(|link| link.tag)
        .collect())
}

/// Labels attached to several messages in one query (ordered by message, then
/// attach order); an empty input returns an empty list.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when rows cannot be read.
pub fn tags_for_messages(conn: &Connection, message_ids: &[String]) -> Result<Vec<MessageTag>> {
    let mut unique: Vec<String> = Vec::with_capacity(message_ids.len());
    for id in message_ids {
        if !unique.contains(id) {
            unique.push(id.clone());
        }
    }
    if unique.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT mt.message_id AS message_id, t.id, t.name, t.color, t.created_at, t.updated_at
           FROM mail_tags mt
           JOIN tags t ON t.id = mt.tag_id
          WHERE mt.message_id IN ({})
          ORDER BY mt.message_id ASC, mt.created_at ASC, mt.rowid ASC",
        placeholders(unique.len())
    );
    Ok(query_tags(conn, &sql, &unique)?
        .into_iter()
        .map(|(message_id, tag)| MessageTag { message_id, tag })
        .collect())
}

/// Makes the message's label set exactly `tag_ids` (idempotent target state).
///
/// Only the difference is written: unchanged links keep their row (and their
/// `created_at`), and a run with the target already in place appends no
/// `change_log` rows. Returns the resulting labels.
///
/// # Errors
///
/// Returns [`StoreError::NotFound`] for an unknown message or tag and
/// [`StoreError::Sqlite`] when a read or write fails.
pub fn replace_tags(conn: &Connection, message_id: &str, tag_ids: &[String]) -> Result<Vec<Tag>> {
    let mut desired: Vec<&String> = Vec::with_capacity(tag_ids.len());
    for id in tag_ids {
        if !desired.contains(&id) {
            desired.push(id);
        }
    }
    require_message(conn, message_id)?;
    for tag_id in &desired {
        require_tag(conn, tag_id.as_str())?;
    }

    let current = tags_for_message(conn, message_id)?;
    let current_ids: Vec<&str> = current.iter().map(|tag| tag.id.as_str()).collect();
    let to_remove: Vec<&Tag> = current
        .iter()
        .filter(|tag| !desired.contains(&&tag.id))
        .collect();
    let to_add: Vec<&String> = desired
        .iter()
        .copied()
        .filter(|id| !current_ids.contains(&id.as_str()))
        .collect();
    if to_remove.is_empty() && to_add.is_empty() {
        return Ok(current);
    }

    for tag in to_remove {
        conn.execute(
            "DELETE FROM mail_tags WHERE message_id = ?1 AND tag_id = ?2",
            params![message_id, &tag.id],
        )?;
        change_log::append(
            conn,
            MAIL_TAG_ENTITY,
            &format!("{message_id}:{}", tag.id),
            Op::Delete,
            &mail_tag_payload(message_id, &tag.id),
        )?;
    }
    for tag_id in to_add {
        conn.execute(
            "INSERT INTO mail_tags (message_id, tag_id, created_at) VALUES (?1, ?2, ?3)",
            params![message_id, tag_id.as_str(), now_iso()],
        )?;
        change_log::append(
            conn,
            MAIL_TAG_ENTITY,
            &format!("{message_id}:{tag_id}"),
            Op::Insert,
            &mail_tag_payload(message_id, tag_id),
        )?;
    }
    tags_for_message(conn, message_id)
}

/// Every message carrying one label, in attach order.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when rows cannot be read.
pub fn message_ids_for_tag(conn: &Connection, tag_id: &str) -> Result<Vec<String>> {
    let mut statement = conn.prepare(
        "SELECT message_id FROM mail_tags WHERE tag_id = ?1 ORDER BY created_at ASC, message_id ASC",
    )?;
    let mut rows = statement.query([tag_id])?;
    let mut ids = Vec::new();
    while let Some(row) = rows.next()? {
        ids.push(row.get::<_, String>(0)?);
    }
    Ok(ids)
}

/// Reads the classification projection of one message, in creation order.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when rows cannot be read.
pub fn mail_categories(conn: &Connection, message_id: &str) -> Result<Vec<MailCategory>> {
    let mut statement = conn.prepare(
        "SELECT message_id, category_id, rule_id, created_at
           FROM mail_categories
          WHERE message_id = ?1
          ORDER BY created_at ASC, category_id ASC",
    )?;
    let mut rows = statement.query([message_id])?;
    let mut hits = Vec::new();
    while let Some(row) = rows.next()? {
        hits.push(MailCategory {
            message_id: row.get(0)?,
            category_id: row.get(1)?,
            rule_id: row.get(2)?,
            created_at: row.get(3)?,
        });
    }
    Ok(hits)
}

/// Applies a classification result to one message: the stored projection becomes
/// exactly `hits`, and only the difference is written (idempotent recompute).
///
/// When two hits name the same category the first one wins — evaluation order
/// is the rule order, and the projection keeps the first matching rule id.
/// Re-running with the same result appends no `change_log` rows; the created
/// stamp of an existing row survives a rule reassignment.
///
/// # Errors
///
/// Returns [`StoreError::NotFound`] for an unknown message or category and
/// [`StoreError::Sqlite`] when a read or write fails.
pub fn replace_mail_categories(
    conn: &Connection,
    message_id: &str,
    hits: &[CategoryHit],
) -> Result<Vec<MailCategory>> {
    require_message(conn, message_id)?;
    let mut desired: Vec<&CategoryHit> = Vec::with_capacity(hits.len());
    for hit in hits {
        if !desired
            .iter()
            .any(|kept| kept.category_id == hit.category_id)
        {
            desired.push(hit);
        }
    }
    for hit in &desired {
        if !categories::exists(conn, &hit.category_id)? {
            return Err(StoreError::NotFound(format!(
                "category {}",
                hit.category_id
            )));
        }
    }

    let current = mail_categories(conn, message_id)?;
    let to_delete: Vec<&MailCategory> = current
        .iter()
        .filter(|row| !desired.iter().any(|hit| hit.category_id == row.category_id))
        .collect();
    let to_insert: Vec<&&CategoryHit> = desired
        .iter()
        .filter(|hit| !current.iter().any(|row| row.category_id == hit.category_id))
        .collect();
    let to_reassign: Vec<(&MailCategory, &CategoryHit)> = current
        .iter()
        .filter_map(|row| {
            desired
                .iter()
                .find(|hit| hit.category_id == row.category_id)
                .map(|hit| (row, *hit))
                .filter(|(row, hit)| row.rule_id != hit.rule_id)
        })
        .collect();
    if to_delete.is_empty() && to_insert.is_empty() && to_reassign.is_empty() {
        return Ok(current);
    }

    for row in to_delete {
        conn.execute(
            "DELETE FROM mail_categories WHERE message_id = ?1 AND category_id = ?2",
            params![message_id, &row.category_id],
        )?;
        change_log::append(
            conn,
            MAIL_CATEGORY_ENTITY,
            &format!("{message_id}:{}", row.category_id),
            Op::Delete,
            &mail_category_payload(message_id, &row.category_id, row.rule_id.as_deref()),
        )?;
    }
    for hit in to_insert {
        let now = now_iso();
        conn.execute(
            "INSERT INTO mail_categories (message_id, category_id, rule_id, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![message_id, &hit.category_id, &hit.rule_id, &now],
        )?;
        change_log::append(
            conn,
            MAIL_CATEGORY_ENTITY,
            &format!("{message_id}:{}", hit.category_id),
            Op::Insert,
            &mail_category_payload(message_id, &hit.category_id, hit.rule_id.as_deref()),
        )?;
    }
    for (row, hit) in to_reassign {
        conn.execute(
            "UPDATE mail_categories SET rule_id = ?1 WHERE message_id = ?2 AND category_id = ?3",
            params![&hit.rule_id, message_id, &row.category_id],
        )?;
        change_log::append(
            conn,
            MAIL_CATEGORY_ENTITY,
            &format!("{message_id}:{}", row.category_id),
            Op::Update,
            &mail_category_payload(message_id, &row.category_id, hit.rule_id.as_deref()),
        )?;
    }
    mail_categories(conn, message_id)
}

/// Removes the whole classification projection of one message, logging every
/// removed row; returns how many rows were removed.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when a read or write fails.
pub fn clear_mail_categories(conn: &Connection, message_id: &str) -> Result<u32> {
    let current = mail_categories(conn, message_id)?;
    if current.is_empty() {
        return Ok(0);
    }
    conn.execute(
        "DELETE FROM mail_categories WHERE message_id = ?1",
        [message_id],
    )?;
    for row in &current {
        change_log::append(
            conn,
            MAIL_CATEGORY_ENTITY,
            &format!("{message_id}:{}", row.category_id),
            Op::Delete,
            &mail_category_payload(message_id, &row.category_id, row.rule_id.as_deref()),
        )?;
    }
    u32::try_from(current.len())
        .map_err(|_| StoreError::Data("classified row count does not fit in u32".to_owned()))
}

/// Message ids matched by at least one of `category_ids` (ANY semantics, the
/// inbox filter), ordered by id; an empty input returns an empty list.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when rows cannot be read.
pub fn message_ids_for_categories(
    conn: &Connection,
    category_ids: &[String],
) -> Result<Vec<String>> {
    let mut unique: Vec<String> = Vec::with_capacity(category_ids.len());
    for id in category_ids {
        if !unique.contains(id) {
            unique.push(id.clone());
        }
    }
    if unique.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT DISTINCT message_id FROM mail_categories
          WHERE category_id IN ({})
          ORDER BY message_id ASC",
        placeholders(unique.len())
    );
    let mut statement = conn.prepare(&sql)?;
    let mut rows = statement.query(params_from_iter(unique.iter()))?;
    let mut ids = Vec::new();
    while let Some(row) = rows.next()? {
        ids.push(row.get::<_, String>(0)?);
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::change_log::Entry;
    use crate::db::Db;
    use mc_shared::api::CreateCategoryInput;

    fn store() -> Db {
        Db::open_in_memory().expect("in-memory store")
    }

    fn log(db: &Db) -> Vec<Entry> {
        db.read(|conn| change_log::entries_since(conn, 0, 100))
            .expect("change log")
    }

    fn mail_fixture(db: &Db) -> Vec<String> {
        db.transaction(|tx| {
            tx.execute(
                "INSERT INTO accounts (id, provider, label, email, config_json, created_at, updated_at)
                 VALUES ('a', 'imap', 'work', 'me@example.com', '{}',
                         '2026-11-12T00:00:00.000Z', '2026-11-12T00:00:00.000Z')",
                [],
            )?;
            for (id, key) in [("m1", "imap:INBOX:1:1"), ("m2", "imap:INBOX:1:2")] {
                tx.execute(
                    "INSERT INTO messages (id, account_id, remote_key, subject, from_email,
                                           sent_at, created_at, updated_at)
                     VALUES (?1, 'a', ?2, 's', 'a@example.com',
                             '2026-11-12T00:00:00.000Z', '2026-11-12T00:00:00.000Z',
                             '2026-11-12T00:00:00.000Z')",
                    params![id, key],
                )?;
            }
            Ok(())
        })
        .expect("fixtures");
        vec!["m1".to_owned(), "m2".to_owned()]
    }

    fn category(db: &Db, name: &str) -> String {
        db.transaction(|tx| {
            categories::create(
                tx,
                &CreateCategoryInput {
                    name: name.to_owned(),
                    enter_todo: true,
                    broadcast: false,
                },
            )
        })
        .expect("category")
        .id
    }

    #[test]
    fn labels_crud_and_a_no_op_patch_writes_nothing() {
        let db = store();
        let tag = db
            .transaction(|tx| create_tag(tx, "  待办  ", Some("  #ff0000 ")))
            .expect("create");
        assert_eq!(tag.name, "待办");
        assert_eq!(tag.color.as_deref(), Some("#ff0000"));

        let duplicate = db.transaction(|tx| create_tag(tx, "待办", None));
        assert!(matches!(duplicate, Err(StoreError::Conflict(_))));
        let blank = db.transaction(|tx| create_tag(tx, "  ", None));
        assert!(matches!(blank, Err(StoreError::Data(_))));

        let cleared = db
            .transaction(|tx| {
                update_tag(
                    tx,
                    &tag.id,
                    &TagPatch {
                        name: None,
                        color: Some(None),
                    },
                )
            })
            .expect("update")
            .expect("exists");
        assert_eq!(cleared.name, "待办");
        assert_eq!(cleared.color, None, "an explicit null clears the colour");

        let before = log(&db).len();
        let unchanged = db
            .transaction(|tx| update_tag(tx, &tag.id, &TagPatch::default()))
            .expect("empty patch");
        assert_eq!(unchanged, Some(cleared));
        assert_eq!(log(&db).len(), before, "the empty patch logged nothing");
    }

    #[test]
    fn assigning_is_idempotent_and_unassigning_returns_whether_it_removed() {
        let db = store();
        let ids = mail_fixture(&db);
        let tag = db
            .transaction(|tx| create_tag(tx, "重要", None))
            .expect("tag");

        assert!(
            db.transaction(|tx| assign_tag(tx, &ids[0], &tag.id))
                .expect("assign")
        );
        let before = log(&db).len();
        assert!(
            !db.transaction(|tx| assign_tag(tx, &ids[0], &tag.id))
                .expect("assign again")
        );
        assert_eq!(log(&db).len(), before, "a repeated assign writes nothing");

        let attached = db
            .read(|conn| tags_for_message(conn, &ids[0]))
            .expect("tags");
        assert_eq!(attached, vec![tag.clone()]);
        assert!(
            db.read(|conn| tags_for_message(conn, &ids[1]))
                .expect("other")
                .is_empty()
        );

        assert!(
            db.transaction(|tx| unassign_tag(tx, &ids[0], &tag.id))
                .expect("unassign")
        );
        assert!(
            !db.transaction(|tx| unassign_tag(tx, &ids[0], &tag.id))
                .expect("unassign again")
        );

        let unknown = db.transaction(|tx| assign_tag(tx, "missing", &tag.id));
        assert!(matches!(unknown, Err(StoreError::NotFound(_))));
    }

    #[test]
    fn replace_tags_writes_only_the_difference() {
        let db = store();
        let ids = mail_fixture(&db);
        let (keep, drop, add) = db
            .transaction(|tx| {
                Ok::<_, StoreError>((
                    create_tag(tx, "保留", None)?,
                    create_tag(tx, "移除", None)?,
                    create_tag(tx, "新增", None)?,
                ))
            })
            .expect("tags");
        db.transaction(|tx| {
            assign_tag(tx, &ids[0], &keep.id)?;
            assign_tag(tx, &ids[0], &drop.id)?;
            Ok(())
        })
        .expect("seed links");

        let before = log(&db).len();
        let replaced = db
            .transaction(|tx| {
                replace_tags(
                    tx,
                    &ids[0],
                    &[keep.id.clone(), add.id.clone(), keep.id.clone()],
                )
            })
            .expect("replace");
        assert_eq!(
            replaced
                .iter()
                .map(|tag| tag.name.as_str())
                .collect::<Vec<_>>(),
            vec!["保留", "新增"]
        );
        let written = log(&db)[before..].to_vec();
        assert_eq!(written.len(), 2, "one delete and one insert");
        assert!(written.iter().any(|entry| entry.op == Op::Delete));
        assert!(written.iter().any(|entry| entry.op == Op::Insert));
        assert!(
            written.iter().all(|entry| entry.entity == "mail_tags"),
            "link rows are logged under the link entity"
        );

        let before = log(&db).len();
        db.transaction(|tx| replace_tags(tx, &ids[0], &[keep.id.clone(), add.id.clone()]))
            .expect("idempotent replace");
        assert_eq!(log(&db).len(), before, "a repeated replace writes nothing");
    }

    #[test]
    fn deleting_a_label_logs_every_link_before_the_row() {
        let db = store();
        let ids = mail_fixture(&db);
        let tag = db
            .transaction(|tx| create_tag(tx, "重要", None))
            .expect("tag");
        db.transaction(|tx| {
            assign_tag(tx, &ids[0], &tag.id)?;
            assign_tag(tx, &ids[1], &tag.id)?;
            Ok(())
        })
        .expect("links");

        let before = log(&db).len();
        assert!(
            db.transaction(|tx| delete_tag(tx, &tag.id))
                .expect("delete")
        );
        let entries = log(&db)[before..].to_vec();
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.entity.as_str())
                .collect::<Vec<_>>(),
            vec!["mail_tags", "mail_tags", "tags"]
        );
        assert!(entries.iter().all(|entry| entry.op == Op::Delete));
        assert!(!db.transaction(|tx| delete_tag(tx, &tag.id)).expect("again"));
    }

    #[test]
    fn replacing_the_projection_inserts_reassigns_and_deletes_idempotently() {
        let db = store();
        let ids = mail_fixture(&db);
        let work = category(&db, "工作");
        let notice = category(&db, "通知");

        let first = db
            .transaction(|tx| {
                replace_mail_categories(
                    tx,
                    &ids[0],
                    &[
                        CategoryHit {
                            category_id: work.clone(),
                            rule_id: Some("r1".to_owned()),
                        },
                        CategoryHit {
                            category_id: notice.clone(),
                            rule_id: None,
                        },
                    ],
                )
            })
            .expect("classify");
        assert_eq!(first.len(), 2);
        let work_created = first
            .iter()
            .find(|row| row.category_id == work)
            .expect("work row")
            .created_at
            .clone();

        let before = log(&db).len();
        let second = db
            .transaction(|tx| {
                replace_mail_categories(
                    tx,
                    &ids[0],
                    &[CategoryHit {
                        category_id: work.clone(),
                        rule_id: Some("r2".to_owned()),
                    }],
                )
            })
            .expect("reclassify");
        assert_eq!(second.len(), 1, "the unmatched category was removed");
        assert_eq!(second[0].rule_id.as_deref(), Some("r2"));
        assert_eq!(
            second[0].created_at, work_created,
            "a rule reassignment keeps the original stamp"
        );

        let written = log(&db)[before..].to_vec();
        assert_eq!(written.len(), 2, "one delete and one update");
        assert!(written.iter().any(|entry| entry.op == Op::Update));

        let before = log(&db).len();
        db.transaction(|tx| {
            replace_mail_categories(
                tx,
                &ids[0],
                &[CategoryHit {
                    category_id: work.clone(),
                    rule_id: Some("r2".to_owned()),
                }],
            )
        })
        .expect("same result");
        assert_eq!(
            log(&db).len(),
            before,
            "an unchanged recompute writes nothing"
        );
    }

    #[test]
    fn replacing_the_projection_refuses_an_unknown_category_without_writing() {
        let db = store();
        let ids = mail_fixture(&db);
        let before = log(&db).len();
        let refused = db.transaction(|tx| {
            replace_mail_categories(
                tx,
                &ids[0],
                &[CategoryHit {
                    category_id: "missing".to_owned(),
                    rule_id: None,
                }],
            )
        });
        assert!(matches!(refused, Err(StoreError::NotFound(_))));
        assert_eq!(log(&db).len(), before);
    }

    #[test]
    fn category_filters_are_any_semantics_and_clearing_logs_each_row() {
        let db = store();
        let ids = mail_fixture(&db);
        let work = category(&db, "工作");
        let notice = category(&db, "通知");
        db.transaction(|tx| {
            replace_mail_categories(
                tx,
                &ids[0],
                &[CategoryHit {
                    category_id: work.clone(),
                    rule_id: None,
                }],
            )?;
            replace_mail_categories(
                tx,
                &ids[1],
                &[CategoryHit {
                    category_id: notice.clone(),
                    rule_id: None,
                }],
            )?;
            Ok(())
        })
        .expect("projection");

        let matched = db
            .read(|conn| message_ids_for_categories(conn, &[work, notice]))
            .expect("filter");
        assert_eq!(matched, ids, "ANY semantics returns both messages once");

        let before = log(&db).len();
        let cleared = db
            .transaction(|tx| clear_mail_categories(tx, &ids[0]))
            .expect("clear");
        assert_eq!(cleared, 1);
        let written = log(&db)[before..].to_vec();
        assert_eq!(written.len(), 1);
        assert_eq!(written[0].entity, "mail_categories");
        assert_eq!(written[0].op, Op::Delete);
    }

    #[test]
    fn labels_of_several_messages_come_back_grouped_in_one_query() {
        let db = store();
        let ids = mail_fixture(&db);
        let tag = db
            .transaction(|tx| create_tag(tx, "重要", None))
            .expect("tag");
        db.transaction(|tx| {
            assign_tag(tx, &ids[1], &tag.id)?;
            assign_tag(tx, &ids[0], &tag.id)?;
            Ok(())
        })
        .expect("links");

        let links = db
            .read(|conn| tags_for_messages(conn, &ids))
            .expect("links");
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].message_id, ids[0]);
        assert_eq!(links[1].message_id, ids[1]);
        assert!(
            db.read(|conn| tags_for_messages(conn, &[]))
                .expect("empty")
                .is_empty()
        );
    }
}
