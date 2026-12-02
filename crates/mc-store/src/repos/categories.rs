//! Categories repository.
//!
//! A category is a classification bucket (`categories` table). The frozen wire
//! contract (`docs/rust/API_CONTRACT.md` §7.1) gives it one unique, trimmed
//! name plus the two routing flags: `enterTodo` (match → LLM extraction when
//! `broadcast` is false) and `broadcast` (match → reminder card only). Those two
//! flags, not the name, decide whether a message becomes a task.
//!
//! 「未分类」 is a **computed** state, never a row: [`UNCATEGORIZED_ID`] and
//! [`UNCATEGORIZED_NAME`] are refused by every write here, so a caller cannot
//! persist the bucket the UI synthesises.
//!
//! Every write appends exactly one `change_log` row inside the caller's
//! transaction (AC-M1-21), and an unchanged `update` writes nothing at all.
//! Deletion is the interesting case: `rules.category_id` and
//! `mail_categories.category_id` cascade, and a cascade is a write, so every row
//! about to disappear is selected first and logged with `op = delete`. A
//! cascaded rule also gets its tombstone marker, so a seed rule removed through
//! its category is never replayed on the next boot (AC-M1-12, C3).
//!
//! Functions take `&Connection` so they compose with [`Db::read`] and
//! [`Db::transaction`]; a write MUST run inside `Db::transaction`.
//!
//! [`Db::read`]: crate::db::Db::read
//! [`Db::transaction`]: crate::db::Db::transaction

use jiff::Timestamp;
use rusqlite::{Connection, OptionalExtension, Row, params};
use uuid::Uuid;

use mc_shared::api::{CreateCategoryInput, UpdateCategoryInput};
use mc_shared::domain::{Category, UNCATEGORIZED_ID, UNCATEGORIZED_NAME};

use crate::change_log::{self, Op};
use crate::db::{Result, StoreError};
use crate::repos::rules;

/// Change-log entity name for category rows.
const ENTITY: &str = "categories";

/// Change-log entity name for the derived message↔category projection.
const MAIL_CATEGORY_ENTITY: &str = "mail_categories";

const COLUMNS: &str = "id, name, enter_todo, broadcast";

/// One category row, independent of the write timestamps the wire omits.
#[derive(Debug, Clone)]
struct CategoryRow {
    id: String,
    name: String,
    enter_todo: bool,
    broadcast: bool,
}

impl CategoryRow {
    fn from_row(row: &Row<'_>) -> Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            name: row.get("name")?,
            enter_todo: row.get("enter_todo")?,
            broadcast: row.get("broadcast")?,
        })
    }

    fn to_category(&self) -> Category {
        Category {
            id: self.id.clone(),
            name: self.name.clone(),
            enter_todo: self.enter_todo,
            broadcast: self.broadcast,
        }
    }
}

/// How many rows a category deletion would cascade into.
///
/// The API asks for these numbers when the client deletes without confirmation,
/// so the 409 message can say what will be lost (`API_CONTRACT.md` §7.1).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CascadeCounts {
    /// Rules that target the category.
    pub rules: u32,
    /// Message↔category classification rows.
    pub mail_categories: u32,
}

impl CascadeCounts {
    /// Whether the deletion cascades into anything at all.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.rules == 0 && self.mail_categories == 0
    }
}

/// Current UTC time in the store's timestamp format.
fn now_iso() -> String {
    format!("{:.3}", Timestamp::now())
}

/// The change-log payload of a category: the wire projection (`§7.1`).
fn payload(category: &Category) -> String {
    serde_json::json!({
        "id": category.id,
        "name": category.name,
        "enterTodo": category.enter_todo,
        "broadcast": category.broadcast,
    })
    .to_string()
}

fn query_all(conn: &Connection) -> Result<Vec<CategoryRow>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM categories ORDER BY created_at ASC, rowid ASC"
    ))?;
    let mut rows = statement.query([])?;
    let mut categories = Vec::new();
    while let Some(row) = rows.next()? {
        categories.push(CategoryRow::from_row(row)?);
    }
    Ok(categories)
}

fn query_one(conn: &Connection, id: &str) -> Result<Option<CategoryRow>> {
    let mut statement = conn.prepare(&format!("SELECT {COLUMNS} FROM categories WHERE id = ?1"))?;
    let mut rows = statement.query([id])?;
    match rows.next()? {
        Some(row) => Ok(Some(CategoryRow::from_row(row)?)),
        None => Ok(None),
    }
}

/// Validates and normalises one category name (`§7.1`).
///
/// `except` is the id a rename is allowed to keep (the row being updated).
fn validate_name(conn: &Connection, name: &str, except: Option<&str>) -> Result<String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(StoreError::Data(
            "category name must not be empty".to_owned(),
        ));
    }
    if name == UNCATEGORIZED_NAME {
        return Err(StoreError::Data(format!(
            "「{UNCATEGORIZED_NAME}」 is a computed state and cannot be a category name"
        )));
    }
    let clash: Option<String> = conn
        .query_row("SELECT id FROM categories WHERE name = ?1", [name], |row| {
            row.get(0)
        })
        .optional()?;
    if clash.is_some_and(|clash| Some(clash.as_str()) != except) {
        return Err(StoreError::Conflict(format!(
            "a category named `{name}` already exists"
        )));
    }
    Ok(name.to_owned())
}

/// Whether a stored category with this id exists; the computed uncategorized
/// bucket answers `false` because it is never a row.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the row cannot be read.
pub fn exists(conn: &Connection, id: &str) -> Result<bool> {
    if id == UNCATEGORIZED_ID {
        return Ok(false);
    }
    Ok(query_one(conn, id)?.is_some())
}

/// Lists every category in creation order (`GET /api/categories`).
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when rows cannot be read.
pub fn list(conn: &Connection) -> Result<Vec<Category>> {
    Ok(query_all(conn)?
        .iter()
        .map(CategoryRow::to_category)
        .collect())
}

/// Reads one category; `None` when the id is unknown (including the computed
/// uncategorized bucket).
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the row cannot be read.
pub fn for_each(conn: &Connection, mut visit: impl FnMut(Category) -> Result<()>) -> Result<()> {
    let mut query = conn.prepare("SELECT id FROM categories ORDER BY created_at,rowid")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let entry = get(conn, &id)?
            .ok_or_else(|| StoreError::Data("archive source row is missing".into()))?;
        visit(entry)?;
    }
    Ok(())
}

pub fn get(conn: &Connection, id: &str) -> Result<Option<Category>> {
    Ok(query_one(conn, id)?.as_ref().map(CategoryRow::to_category))
}

/// Creates a category: trims the name, refuses the computed bucket, enforces
/// uniqueness and appends the insert change row.
///
/// # Errors
///
/// Returns [`StoreError::Data`] for a blank or computed name,
/// [`StoreError::Conflict`] for a duplicate name, and [`StoreError::Sqlite`]
/// when the insert fails.
pub fn create(conn: &Connection, input: &CreateCategoryInput) -> Result<Category> {
    create_with_id(conn, &Uuid::new_v4().to_string(), input)
}

/// Creates a category at a stable starter id through the ordinary write path.
pub fn create_with_id(
    conn: &Connection,
    id: &str,
    input: &CreateCategoryInput,
) -> Result<Category> {
    let name = validate_name(conn, &input.name, None)?;
    let now = now_iso();
    conn.execute(
        "INSERT INTO categories (id, name, enter_todo, broadcast, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
        params![id, &name, input.enter_todo, input.broadcast, &now],
    )
    .map_err(|error| match error {
        rusqlite::Error::SqliteFailure(failure, _)
            if failure.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            StoreError::Conflict(format!("a category named `{name}` already exists"))
        }
        other => StoreError::Sqlite(other),
    })?;

    let category = query_one(conn, id)?
        .ok_or_else(|| StoreError::Data("the created category could not be read back".to_owned()))?
        .to_category();
    change_log::append(conn, ENTITY, &category.id, Op::Insert, &payload(&category))?;
    Ok(category)
}

/// Applies `PATCH /api/categories/:id`: absent fields keep their value, and a
/// patch that changes nothing writes nothing (so it also logs nothing).
///
/// Returns `None` when the id is unknown (the API maps that to 404).
///
/// # Errors
///
/// Returns [`StoreError::Data`] for a blank or computed name,
/// [`StoreError::Conflict`] for a duplicate name, and [`StoreError::Sqlite`]
/// when the update fails.
pub fn update(
    conn: &Connection,
    id: &str,
    patch: &UpdateCategoryInput,
) -> Result<Option<Category>> {
    let Some(existing) = get(conn, id)? else {
        return Ok(None);
    };
    let name = match &patch.name {
        Some(name) => validate_name(conn, name, Some(id))?,
        None => existing.name.clone(),
    };
    let enter_todo = patch.enter_todo.unwrap_or(existing.enter_todo);
    let broadcast = patch.broadcast.unwrap_or(existing.broadcast);
    if name == existing.name && enter_todo == existing.enter_todo && broadcast == existing.broadcast
    {
        return Ok(Some(existing));
    }

    conn.execute(
        "UPDATE categories
            SET name = ?1, enter_todo = ?2, broadcast = ?3, updated_at = ?4
          WHERE id = ?5",
        params![&name, enter_todo, broadcast, now_iso(), id],
    )?;
    let updated = query_one(conn, id)?
        .ok_or_else(|| StoreError::Data("the updated category could not be read back".to_owned()))?
        .to_category();
    change_log::append(conn, ENTITY, &updated.id, Op::Update, &payload(&updated))?;
    Ok(Some(updated))
}

/// Counts what [`delete`] would cascade into; `None` when the id is unknown.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the counts cannot be read.
pub fn cascade_counts(conn: &Connection, id: &str) -> Result<Option<CascadeCounts>> {
    if query_one(conn, id)?.is_none() {
        return Ok(None);
    }
    let rules = count_for(
        conn,
        &format!(
            "SELECT COUNT(*) FROM rules WHERE category_id = ?1 AND {}",
            super::task_rules::MAIL_SCOPE
        ),
        id,
    )?;
    let mail_categories = count_for(
        conn,
        "SELECT COUNT(*) FROM mail_categories WHERE category_id = ?1",
        id,
    )?;
    Ok(Some(CascadeCounts {
        rules,
        mail_categories,
    }))
}

fn count_for(conn: &Connection, sql: &str, id: &str) -> Result<u32> {
    let count: i64 = conn.query_row(sql, [id], |row| row.get(0))?;
    u32::try_from(count)
        .map_err(|_| StoreError::Data("cascade row count does not fit in u32".to_owned()))
}

/// Deletes a category and every row its foreign keys cascade into; each removed
/// row — the category, its rules, their tombstones and the classification
/// projection — is appended to the change log in the same transaction.
///
/// Returns `false` when the id is unknown (the API maps that to 404).
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when a read or write fails.
pub fn delete(conn: &Connection, id: &str) -> Result<bool> {
    let Some(existing) = get(conn, id)? else {
        return Ok(false);
    };

    // Read the cascade targets BEFORE the delete: afterwards they are gone, and
    // a cascade is not an excuse for a silent write.
    let rule_ids = select_strings(conn, "SELECT id FROM rules WHERE category_id = ?1", id)?;
    let mut statement =
        conn.prepare("SELECT message_id, category_id FROM mail_categories WHERE category_id = ?1")?;
    let mut rows = statement.query([id])?;
    let mut links = Vec::new();
    while let Some(row) = rows.next()? {
        links.push((row.get::<_, String>(0)?, row.get::<_, String>(1)?));
    }
    drop(rows);
    drop(statement);

    for rule_id in rule_ids {
        // A rule removed through its category must never come back as a seed.
        rules::tombstone(conn, &rule_id)?;
        super::junk::drop_rule(conn, &rule_id)?;
        change_log::append(
            conn,
            "rules",
            &rule_id,
            Op::Delete,
            &serde_json::json!({"id": &rule_id, "categoryId": id}).to_string(),
        )?;
    }
    for (message_id, category_id) in links {
        let entity_id = format!("{message_id}:{category_id}");
        change_log::append(
            conn,
            MAIL_CATEGORY_ENTITY,
            &entity_id,
            Op::Delete,
            &serde_json::json!({"messageId": &message_id, "categoryId": &category_id}).to_string(),
        )?;
    }

    super::task_labels::clear_category(conn, id)?;
    conn.execute("DELETE FROM categories WHERE id = ?1", [id])?;
    change_log::append(
        conn,
        ENTITY,
        id,
        Op::Delete,
        &serde_json::json!({"id": id, "name": &existing.name}).to_string(),
    )?;
    Ok(true)
}

fn select_strings(conn: &Connection, sql: &str, id: &str) -> Result<Vec<String>> {
    let mut statement = conn.prepare(sql)?;
    let mut rows = statement.query([id])?;
    let mut values = Vec::new();
    while let Some(row) = rows.next()? {
        values.push(row.get::<_, String>(0)?);
    }
    Ok(values)
}

mod deletion;
pub use deletion::deletion_preview;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::change_log::Entry;
    use crate::db::Db;
    use mc_shared::rules::{FieldLeaf, RuleNode, RuleOperator, RuleValue};

    fn store() -> Db {
        Db::open_in_memory().expect("in-memory store")
    }

    fn input(name: &str, enter_todo: bool, broadcast: bool) -> CreateCategoryInput {
        CreateCategoryInput {
            name: name.to_owned(),
            enter_todo,
            broadcast,
        }
    }

    fn subject_tree() -> RuleNode {
        RuleNode::Field(FieldLeaf {
            field: mc_shared::rules::RuleField::Subject,
            op: RuleOperator::Contains,
            value: Some(RuleValue::String("周报".to_owned())),
            which: None,
        })
    }

    fn log(db: &Db) -> Vec<Entry> {
        db.read(|conn| change_log::entries_since(conn, 0, 100))
            .expect("change log")
    }

    /// One account and one message, so classification rows have a parent.
    fn mail_fixture(db: &Db) {
        db.transaction(|tx| {
            tx.execute(
                "INSERT INTO accounts (id, provider, label, email, config_json, created_at, updated_at)
                 VALUES ('a', 'imap', 'work', 'me@example.com', '{}',
                         '2026-11-12T00:00:00.000Z', '2026-11-12T00:00:00.000Z')",
                [],
            )?;
            tx.execute(
                "INSERT INTO messages (id, account_id, remote_key, subject, from_email,
                                       sent_at, created_at, updated_at)
                 VALUES ('m1', 'a', 'imap:INBOX:1:1', '周报', 'a@example.com',
                         '2026-11-12T00:00:00.000Z', '2026-11-12T00:00:00.000Z',
                         '2026-11-12T00:00:00.000Z')",
                [],
            )?;
            Ok(())
        })
        .expect("fixtures");
    }

    #[test]
    fn create_trims_the_name_and_logs_the_wire_projection() {
        let db = store();
        let category = db
            .transaction(|tx| create(tx, &input("  工作  ", true, false)))
            .expect("create");

        assert_eq!(category.name, "工作");
        assert!(category.enter_todo);
        assert!(!category.broadcast);

        let entries = log(&db);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].entity, "categories");
        assert_eq!(entries[0].entity_id, category.id);
        assert_eq!(entries[0].op, Op::Insert);
        assert!(entries[0].payload.contains("\"enterTodo\":true"));
    }

    #[test]
    fn create_refuses_blank_computed_and_duplicate_names() {
        let db = store();
        db.transaction(|tx| {
            assert!(matches!(
                create(tx, &input("   ", false, false)),
                Err(StoreError::Data(_))
            ));
            assert!(matches!(
                create(tx, &input(UNCATEGORIZED_NAME, false, false)),
                Err(StoreError::Data(_))
            ));
            create(tx, &input("工作", true, false))?;
            let duplicate = create(tx, &input(" 工作 ", false, false));
            assert!(matches!(duplicate, Err(StoreError::Conflict(_))));
            Ok(())
        })
        .expect("guard errors never write");
        assert_eq!(log(&db).len(), 1, "only the successful insert is logged");
    }

    #[test]
    fn listing_is_in_creation_order() {
        let db = store();
        let first = db
            .transaction(|tx| create(tx, &input("工作", true, false)))
            .expect("first");
        let second = db
            .transaction(|tx| create(tx, &input("通知", false, true)))
            .expect("second");
        let listed = db.read(list).expect("list");
        assert_eq!(
            listed
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec![first.id.as_str(), second.id.as_str()]
        );
    }

    #[test]
    fn listing_breaks_timestamp_ties_by_insertion_order() {
        let db = store();
        // Identical timestamps to the millisecond: a random UUID primary key
        // must not decide the order, or the listing flakes between runs.
        db.transaction(|tx| {
            for (id, name) in [("b", "第二"), ("a", "第一")] {
                tx.execute(
                    "INSERT INTO categories
                            (id, name, enter_todo, broadcast, created_at, updated_at)
                     VALUES (?1, ?2, 0, 0,
                             '2026-11-12T00:00:00.000Z', '2026-11-12T00:00:00.000Z')",
                    params![id, name],
                )?;
            }
            Ok(())
        })
        .expect("fixtures");

        let listed = db.read(list).expect("list");
        assert_eq!(
            listed
                .iter()
                .map(|category| category.id.as_str())
                .collect::<Vec<_>>(),
            vec!["b", "a"],
            "ties keep insertion order"
        );
    }

    #[test]
    fn update_is_partial_and_a_no_op_patch_writes_nothing() {
        let db = store();
        let category = db
            .transaction(|tx| create(tx, &input("通知", false, true)))
            .expect("create");

        let renamed = db
            .transaction(|tx| {
                update(
                    tx,
                    &category.id,
                    &UpdateCategoryInput {
                        name: Some("提醒".to_owned()),
                        ..UpdateCategoryInput::default()
                    },
                )
            })
            .expect("update")
            .expect("exists");
        assert_eq!(renamed.name, "提醒");
        assert!(!renamed.enter_todo, "an absent field keeps its value");
        assert!(renamed.broadcast);

        let unchanged = db
            .transaction(|tx| update(tx, &category.id, &UpdateCategoryInput::default()))
            .expect("empty patch");
        assert_eq!(unchanged, Some(renamed.clone()));
        assert_eq!(log(&db).len(), 2, "the empty patch logged nothing");

        let unknown = db
            .transaction(|tx| update(tx, "nope", &UpdateCategoryInput::default()))
            .expect("unknown id");
        assert_eq!(unknown, None);
    }

    #[test]
    fn update_refuses_the_computed_bucket_and_a_taken_name() {
        let db = store();
        let first = db
            .transaction(|tx| create(tx, &input("工作", true, false)))
            .expect("first");
        db.transaction(|tx| create(tx, &input("通知", false, true)))
            .expect("second");

        db.transaction(|tx| {
            let computed = update(
                tx,
                &first.id,
                &UpdateCategoryInput {
                    name: Some(UNCATEGORIZED_NAME.to_owned()),
                    ..UpdateCategoryInput::default()
                },
            );
            assert!(matches!(computed, Err(StoreError::Data(_))));
            let taken = update(
                tx,
                &first.id,
                &UpdateCategoryInput {
                    name: Some("通知".to_owned()),
                    ..UpdateCategoryInput::default()
                },
            );
            assert!(matches!(taken, Err(StoreError::Conflict(_))));
            Ok(())
        })
        .expect("both refusals are typed");
    }

    #[test]
    fn delete_logs_the_category_its_rules_their_tombstones_and_the_projection() {
        let db = store();
        mail_fixture(&db);
        let category = db
            .transaction(|tx| create(tx, &input("工作", true, false)))
            .expect("category");
        let rule = db
            .transaction(|tx| {
                crate::repos::rules::create(
                    tx,
                    &mc_shared::api::CreateRuleInput {
                        name: "点名给我".to_owned(),
                        category_id: category.id.clone(),
                        tree: subject_tree(),
                        enabled: None,
                        order: None,
                    },
                )
            })
            .expect("rule");
        db.transaction(|tx| {
            tx.execute(
                "INSERT INTO mail_categories (message_id, category_id, rule_id, created_at)
                 VALUES ('m1', ?1, ?2, '2026-11-12T00:00:00.000Z')",
                params![&category.id, &rule.id],
            )?;
            Ok(())
        })
        .expect("projection row");

        let counts = db
            .read(|conn| cascade_counts(conn, &category.id))
            .expect("counts")
            .expect("exists");
        assert_eq!(
            counts,
            CascadeCounts {
                rules: 1,
                mail_categories: 1
            }
        );

        let before = log(&db).len();
        let deleted = db
            .transaction(|tx| delete(tx, &category.id))
            .expect("delete");
        assert!(deleted);

        let entries = log(&db)[before..].to_vec();
        let entities: Vec<&str> = entries.iter().map(|entry| entry.entity.as_str()).collect();
        assert_eq!(
            entities,
            vec!["seed_markers", "rules", "mail_categories", "categories"],
            "the cascade is logged row by row, tombstone first"
        );
        let ops: Vec<Op> = entries.iter().map(|entry| entry.op).collect();
        assert_eq!(
            ops,
            vec![Op::Insert, Op::Delete, Op::Delete, Op::Delete],
            "the tombstone is an insert; the removed rows are deletes"
        );
        assert!(
            db.read(|conn| crate::repos::rules::is_tombstoned(conn, &rule.id))
                .expect("tombstone")
        );
        assert!(!db.read(|conn| exists(conn, &category.id)).expect("gone"));
    }

    #[test]
    fn deleting_an_unknown_category_is_a_no_op() {
        let db = store();
        let deleted = db.transaction(|tx| delete(tx, "missing")).expect("delete");
        assert!(!deleted);
        assert_eq!(log(&db).len(), 0);
    }

    #[test]
    fn a_rolled_back_delete_leaves_no_change_log_row() {
        let db = store();
        let category = db
            .transaction(|tx| create(tx, &input("工作", true, false)))
            .expect("create");
        let before = log(&db).len();

        let failed: Result<()> = db.transaction(|tx| {
            delete(tx, &category.id)?;
            Err(StoreError::Data("simulated failure".to_owned()))
        });
        assert!(failed.is_err());

        assert_eq!(log(&db).len(), before, "the delete rolled back entirely");
        assert!(
            db.read(|conn| get(conn, &category.id))
                .expect("get")
                .is_some()
        );
    }
}
