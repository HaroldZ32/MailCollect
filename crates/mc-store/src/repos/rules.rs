//! Rules repository.
//!
//! A rule binds one category to one condition tree (`rules` table):
//! `tree_json` is the versioned AST document frozen by
//! `crates/mc-shared/src/rules.rs`, `enabled` decides whether classification
//! evaluates it, and `order_index` is display order only — evaluation never
//! short-circuits on it (a message may match several rules / categories).
//!
//! Two invariants are enforced here, at the store boundary, because a database
//! row is forever: the tree must be a supported AST version with logical depth
//! ≤ [`RULE_MAX_DEPTH`], no empty AND/OR group, and no blank semantic
//! expression; and `category_id` must name a stored category (the foreign key
//! enforces that too, but a typed [`StoreError::NotFound`] is what the API
//! needs). The route layer additionally validates the full leaf vocabulary with
//! `mc-rules`; this module is the last line of defence, not the first.
//!
//! ## Seed tombstones
//!
//! The two starter rules are seeded once and must never be replayed after a
//! user deletes them (AC-M1-12, C3). Deleting a rule therefore writes a
//! `rule_deleted:<id>` marker into the `seed_markers` table — the tombstone the
//! seeding routine consults — and the marker write is itself change-logged in
//! the same transaction. [`seed_marker`] / [`set_seed_marker`] /
//! [`clear_seed_marker`] expose the same table for the seeding lane's
//! "already created" marker without this module knowing any seed id.
//!
//! Functions take `&Connection` so they compose with [`Db::read`] and
//! [`Db::transaction`]; a write MUST run inside `Db::transaction`.
//!
//! [`Db::read`]: crate::db::Db::read
//! [`Db::transaction`]: crate::db::Db::transaction

use base64::{Engine as _, engine::general_purpose::STANDARD_NO_PAD};
use jiff::Timestamp;
pub use rusqlite::Connection;
use rusqlite::{OptionalExtension, Row, params};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use mc_shared::api::{CreateRuleInput, UpdateRuleInput};
use mc_shared::domain::Rule;
use mc_shared::rules::{RULE_AST_VERSION, RULE_MAX_DEPTH, RuleNode, RuleTree};

use crate::change_log::{self, Op};
use crate::db::{Result, StoreError};
use crate::repos::categories;

/// Change-log entity name for rule rows.
const ENTITY: &str = "rules";

/// Change-log entity name for seed-marker rows.
const MARKER_ENTITY: &str = "seed_markers";

/// Marker-key prefix written when a rule is deleted; see the module docs.
pub const TOMBSTONE_PREFIX: &str = "rule_deleted:";

const COLUMNS: &str = "id, name, category_id, tree_json, enabled, order_index";

/// One rule row with its tree already parsed.
#[derive(Debug, Clone)]
struct RuleRow {
    id: String,
    name: String,
    category_id: String,
    tree: RuleTree,
    enabled: bool,
    order: i32,
}

impl RuleRow {
    fn from_row(row: &Row<'_>) -> Result<Self> {
        let id: String = row.get("id")?;
        let tree_json: String = row.get("tree_json")?;
        let tree = serde_json::from_str(&tree_json).map_err(|error| {
            StoreError::Data(format!(
                "rule {id} stores an unreadable condition tree: {error}"
            ))
        })?;
        Ok(Self {
            id,
            name: row.get("name")?,
            category_id: row.get("category_id")?,
            tree,
            enabled: row.get("enabled")?,
            order: row.get("order_index")?,
        })
    }

    fn to_rule(&self) -> Rule {
        Rule {
            id: self.id.clone(),
            name: self.name.clone(),
            category_id: self.category_id.clone(),
            // The domain/wire shape is the bare v1.1 node (`R15`); the
            // versioned envelope stays storage-only.
            tree: self.tree.root.clone(),
            enabled: self.enabled,
            order: self.order,
        }
    }
}

/// One persisted seed marker, as read back from `seed_markers`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeedMarker {
    /// Marker key, e.g. `rule_deleted:<rule id>`.
    pub key: String,
    /// ISO 8601 creation stamp.
    pub created_at: String,
}

/// Current UTC time in the store's timestamp format.
fn now_iso() -> String {
    format!("{:.3}", Timestamp::now())
}

/// The change-log payload of a rule: the wire projection (`§7.2`).
fn payload(rule: &Rule) -> Result<String> {
    let tree = serde_json::to_value(&rule.tree)
        .map_err(|error| StoreError::Data(format!("rule tree cannot be serialised: {error}")))?;
    Ok(serde_json::json!({
        "id": rule.id,
        "name": rule.name,
        "categoryId": rule.category_id,
        "tree": tree,
        "enabled": rule.enabled,
        "order": rule.order,
    })
    .to_string())
}

use super::task_rules::MAIL_SCOPE;

fn query_all(conn: &Connection) -> Result<Vec<RuleRow>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM rules WHERE {MAIL_SCOPE} ORDER BY order_index ASC, created_at ASC, rowid ASC"
    ))?;
    let mut rows = statement.query([])?;
    let mut rules = Vec::new();
    while let Some(row) = rows.next()? {
        rules.push(RuleRow::from_row(row)?);
    }
    Ok(rules)
}

fn query_one(conn: &Connection, id: &str) -> Result<Option<RuleRow>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM rules WHERE id = ?1 AND {MAIL_SCOPE}"
    ))?;
    let mut rows = statement.query([id])?;
    match rows.next()? {
        Some(row) => Ok(Some(RuleRow::from_row(row)?)),
        None => Ok(None),
    }
}

/// The store-side AST guard: supported version, logical depth, group shape.
///
/// The route layer runs the full `mc-rules` validation first; this re-check
/// keeps a hand-written SQLite row from bypassing the depth bound that
/// evaluation relies on.
fn validate_tree(tree: &RuleTree) -> Result<()> {
    if tree.version != RULE_AST_VERSION {
        return Err(StoreError::Data(format!(
            "unsupported rule AST version {} (this build writes {RULE_AST_VERSION})",
            tree.version
        )));
    }
    let depth = tree.depth();
    if depth > RULE_MAX_DEPTH {
        return Err(StoreError::Data(format!(
            "rule tree depth {depth} exceeds the limit {RULE_MAX_DEPTH}"
        )));
    }
    check_node(&tree.root)
}

fn check_node(node: &RuleNode) -> Result<()> {
    match node {
        RuleNode::Field(_) => Ok(()),
        RuleNode::Semantic(leaf) => {
            if leaf.expr.trim().chars().count() < 2 {
                return Err(StoreError::Data(
                    "a semantic leaf needs an expression of at least two characters".to_owned(),
                ));
            }
            Ok(())
        }
        RuleNode::Not(not) => check_node(&not.child),
        RuleNode::And(group) => {
            if group.children.is_empty() {
                return Err(StoreError::Data(
                    "an AND group must have at least one child".to_owned(),
                ));
            }
            group.children.iter().try_for_each(check_node)
        }
        RuleNode::Or(group) => {
            if group.children.is_empty() {
                return Err(StoreError::Data(
                    "an OR group must have at least one child".to_owned(),
                ));
            }
            group.children.iter().try_for_each(check_node)
        }
    }
}

/// Validates the mutable fields of one rule (`§7.2`).
fn validate_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(StoreError::Data("rule name must not be empty".to_owned()));
    }
    Ok(name.to_owned())
}

fn require_category(conn: &Connection, category_id: &str) -> Result<()> {
    if categories::exists(conn, category_id)? {
        return Ok(());
    }
    Err(StoreError::NotFound(format!("category {category_id}")))
}

fn next_order(conn: &Connection) -> Result<i32> {
    let next: i64 = conn.query_row(
        &format!("SELECT COALESCE(MAX(order_index), -1) + 1 FROM rules WHERE {MAIL_SCOPE}"),
        [],
        |row| row.get(0),
    )?;
    i32::try_from(next).map_err(|_| StoreError::Data("rule order does not fit in i32".to_owned()))
}

/// Lists every rule in display order (`GET /api/rules`).
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when rows cannot be read and
/// [`StoreError::Data`] when a stored tree no longer parses.
pub fn list(conn: &Connection) -> Result<Vec<Rule>> {
    Ok(query_all(conn)?.iter().map(RuleRow::to_rule).collect())
}

/// Lists the rules classification actually evaluates, in display order.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when rows cannot be read and
/// [`StoreError::Data`] when a stored tree no longer parses.
pub fn list_enabled(conn: &Connection) -> Result<Vec<Rule>> {
    Ok(list(conn)?
        .into_iter()
        .filter(|rule| rule.enabled)
        .collect())
}

/// Reads one rule; `None` when the id is unknown.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the row cannot be read and
/// [`StoreError::Data`] when a stored tree no longer parses.
pub fn for_each(conn: &Connection, mut visit: impl FnMut(Rule) -> Result<()>) -> Result<()> {
    let mut query = conn.prepare("SELECT id FROM rules WHERE COALESCE(json_extract(tree_json,'$.scope') <> 'task',1) ORDER BY order_index,created_at,rowid")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let entry = get(conn, &id)?
            .ok_or_else(|| StoreError::Data("archive source row is missing".into()))?;
        visit(entry)?;
    }
    Ok(())
}

pub fn get(conn: &Connection, id: &str) -> Result<Option<Rule>> {
    Ok(query_one(conn, id)?.as_ref().map(RuleRow::to_rule))
}

/// Creates a rule: trims the name, requires a stored category, validates the
/// tree, defaults `enabled` to `true` and appends the created rule at the end.
///
/// # Errors
///
/// Returns [`StoreError::Data`] for a blank name or a tree that violates the AST
/// bounds, [`StoreError::NotFound`] when the category does not exist, and
/// [`StoreError::Sqlite`] when the insert fails.
pub fn create(conn: &Connection, input: &CreateRuleInput) -> Result<Rule> {
    create_with_id(conn, &Uuid::new_v4().to_string(), input)
}

/// Creates a rule at a stable starter id through the same validated write path.
pub fn create_with_id(conn: &Connection, id: &str, input: &CreateRuleInput) -> Result<Rule> {
    let name = validate_name(&input.name)?;
    require_category(conn, &input.category_id)?;
    let tree = RuleTree::new(input.tree.clone());
    validate_tree(&tree)?;
    let enabled = input.enabled.unwrap_or(true);
    let order = match input.order {
        Some(order) => order,
        None => next_order(conn)?,
    };
    let tree_json = serde_json::to_string(&tree)
        .map_err(|error| StoreError::Data(format!("rule tree cannot be serialised: {error}")))?;

    let now = now_iso();
    conn.execute(
        "INSERT INTO rules
                (id, name, category_id, tree_json, enabled, order_index, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
        params![
            id,
            &name,
            &input.category_id,
            &tree_json,
            enabled,
            order,
            &now
        ],
    )?;

    let rule = query_one(conn, id)?
        .ok_or_else(|| StoreError::Data("the created rule could not be read back".to_owned()))?
        .to_rule();
    change_log::append(conn, ENTITY, &rule.id, Op::Insert, &payload(&rule)?)?;
    Ok(rule)
}

/// Applies `PATCH /api/rules/:id`: absent fields keep their value, and a patch
/// that changes nothing writes nothing (so it also logs nothing).
///
/// Returns `None` when the id is unknown (the API maps that to 404).
///
/// # Errors
///
/// Returns [`StoreError::Data`] for a blank name or an invalid tree,
/// [`StoreError::NotFound`] when the new category does not exist, and
/// [`StoreError::Sqlite`] when the update fails.
pub fn update(conn: &Connection, id: &str, patch: &UpdateRuleInput) -> Result<Option<Rule>> {
    let Some(existing) = query_one(conn, id)? else {
        return Ok(None);
    };
    let name = match &patch.name {
        Some(name) => validate_name(name)?,
        None => existing.name.clone(),
    };
    let category_id = match &patch.category_id {
        Some(category_id) => {
            require_category(conn, category_id)?;
            category_id.clone()
        }
        None => existing.category_id.clone(),
    };
    let tree = match &patch.tree {
        Some(node) => {
            let tree = RuleTree::new(node.clone());
            validate_tree(&tree)?;
            tree
        }
        None => existing.tree.clone(),
    };
    let enabled = patch.enabled.unwrap_or(existing.enabled);
    let order = patch.order.unwrap_or(existing.order);
    if name == existing.name
        && category_id == existing.category_id
        && tree == existing.tree
        && enabled == existing.enabled
        && order == existing.order
    {
        return Ok(Some(existing.to_rule()));
    }

    let tree_json = serde_json::to_string(&tree)
        .map_err(|error| StoreError::Data(format!("rule tree cannot be serialised: {error}")))?;
    conn.execute(
        "UPDATE rules
            SET name = ?1, category_id = ?2, tree_json = ?3, enabled = ?4,
                order_index = ?5, updated_at = ?6
          WHERE id = ?7",
        params![
            &name,
            &category_id,
            &tree_json,
            enabled,
            order,
            now_iso(),
            id
        ],
    )?;

    let updated = query_one(conn, id)?
        .ok_or_else(|| StoreError::Data("the updated rule could not be read back".to_owned()))?
        .to_rule();
    change_log::append(conn, ENTITY, &updated.id, Op::Update, &payload(&updated)?)?;
    Ok(Some(updated))
}

/// Deletes one rule, appends its delete row and writes the seed tombstone that
/// keeps a deleted starter rule from being replayed.
///
/// Returns `false` when the id is unknown (the API maps that to 404).
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when a read or write fails.
pub fn delete(conn: &Connection, id: &str) -> Result<bool> {
    if query_one(conn, id)?.is_none() {
        return Ok(false);
    }
    super::junk::drop_rule(conn, id)?;
    conn.execute("DELETE FROM rules WHERE id = ?1", [id])?;
    change_log::append(
        conn,
        ENTITY,
        id,
        Op::Delete,
        &serde_json::json!({"id": id}).to_string(),
    )?;
    tombstone(conn, id)?;
    Ok(true)
}

/// Reorders rules: `ids` is the display order and duplicate ids are folded to
/// their first position. Every id must exist — an unknown one refuses the whole
/// call before any row is touched, so a drag that raced a delete cannot leave a
/// half-reordered list.
///
/// # Errors
///
/// Returns [`StoreError::NotFound`] for an unknown id and
/// [`StoreError::Sqlite`] when a read or write fails.
pub fn reorder(conn: &Connection, ids: &[String]) -> Result<Vec<Rule>> {
    let mut ordered: Vec<&String> = Vec::with_capacity(ids.len());
    for id in ids {
        if !ordered.contains(&id) {
            ordered.push(id);
        }
    }

    // Phase 1: check every id before the first write.
    let mut statement = conn.prepare(&format!(
        "SELECT id FROM rules WHERE id = ?1 AND {MAIL_SCOPE}"
    ))?;
    for id in &ordered {
        let found: Option<String> = statement
            .query_row([id.as_str()], |row| row.get(0))
            .optional()?;
        if found.is_none() {
            return Err(StoreError::NotFound(format!("rule {id}")));
        }
    }
    drop(statement);

    // Phase 2: write only the rows whose position actually changes.
    let stored = query_all(conn)?;
    let now = now_iso();
    for (index, id) in ordered.iter().enumerate() {
        let index_i32 = i32::try_from(index)
            .map_err(|_| StoreError::Data("rule order does not fit in i32".to_owned()))?;
        let Some(row) = stored.iter().find(|row| &row.id == *id) else {
            return Err(StoreError::NotFound(format!("rule {id}")));
        };
        if row.order == index_i32 {
            continue;
        }
        conn.execute(
            "UPDATE rules SET order_index = ?1, updated_at = ?2 WHERE id = ?3",
            params![index_i32, &now, id.as_str()],
        )?;
        change_log::append(
            conn,
            ENTITY,
            id,
            Op::Update,
            &serde_json::json!({"id": id, "order": index_i32}).to_string(),
        )?;
    }
    list(conn)
}

/// The marker key that tombstones one deleted rule.
#[must_use]
pub fn tombstone_key(rule_id: &str) -> String {
    format!("{TOMBSTONE_PREFIX}{rule_id}")
}

/// Records a rule deletion so the seeding lane never replays it. Idempotent: a
/// second call writes nothing and logs nothing.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the marker cannot be written.
pub fn tombstone(conn: &Connection, rule_id: &str) -> Result<()> {
    let key = tombstone_key(rule_id);
    if set_seed_marker(conn, &key)? {
        change_log::append(
            conn,
            MARKER_ENTITY,
            &key,
            Op::Insert,
            &serde_json::json!({"key": key}).to_string(),
        )?;
    }
    Ok(())
}

/// Whether one rule was deleted and must never be replayed.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the row cannot be read.
pub fn is_tombstoned(conn: &Connection, rule_id: &str) -> Result<bool> {
    Ok(seed_marker(conn, &tombstone_key(rule_id))?.is_some())
}

/// True when the rule no longer matches the last tree written by seeding.
/// A missing baseline is treated as a user-authored rule.
pub fn seed_tree_edited(conn: &Connection, key: &str, tree: &RuleNode) -> Result<bool> {
    let current = tree_fingerprint(tree)?;
    Ok(seed_tree_hash(conn, key)?.as_deref() != Some(current.as_str()))
}

/// Remembers the canonical tree fingerprint without duplicating identity terms.
pub fn remember_seed_tree(conn: &Connection, key: &str, tree: &RuleNode) -> Result<()> {
    let hash = tree_fingerprint(tree)?;
    let previous = seed_tree_hash(conn, key)?;
    if previous.as_deref() == Some(hash.as_str()) {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        params![key, &hash],
    )?;
    let op = if previous.is_some() {
        Op::Update
    } else {
        Op::Insert
    };
    change_log::append(
        conn,
        MARKER_ENTITY,
        key,
        op,
        &serde_json::json!({"key": key, "hash": hash}).to_string(),
    )?;
    Ok(())
}

fn seed_tree_hash(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .optional()?)
}

fn tree_fingerprint(tree: &RuleNode) -> Result<String> {
    let json = serde_json::to_vec(&RuleTree::new(tree.clone()))
        .map_err(|error| StoreError::Data(format!("seed tree cannot be serialised: {error}")))?;
    Ok(STANDARD_NO_PAD.encode(Sha256::digest(json)))
}

/// Reads one seed marker; `None` when it was never written.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the row cannot be read.
pub fn seed_marker(conn: &Connection, key: &str) -> Result<Option<SeedMarker>> {
    let mut statement = conn.prepare("SELECT key, created_at FROM seed_markers WHERE key = ?1")?;
    let mut rows = statement.query([key])?;
    match rows.next()? {
        Some(row) => Ok(Some(SeedMarker {
            key: row.get(0)?,
            created_at: row.get(1)?,
        })),
        None => Ok(None),
    }
}

/// Writes one seed marker if it is absent; returns whether a row was inserted.
///
/// The caller owns the change-log row (`tombstone` writes it): a bare marker
/// write from the seeding lane is bookkeeping, and it is logged there under the
/// same rule.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the marker cannot be written.
pub fn set_seed_marker(conn: &Connection, key: &str) -> Result<bool> {
    let changed = conn.execute(
        "INSERT INTO seed_markers (key, created_at) VALUES (?1, ?2)
         ON CONFLICT (key) DO NOTHING",
        params![key, now_iso()],
    )?;
    Ok(changed > 0)
}

/// Removes one seed marker (used by tests and by an explicit re-seed); returns
/// whether a row existed.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the row cannot be removed.
pub fn clear_seed_marker(conn: &Connection, key: &str) -> Result<bool> {
    Ok(conn.execute("DELETE FROM seed_markers WHERE key = ?1", [key])? > 0)
}

/// Every persisted seed marker, ordered by key.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when rows cannot be read.
pub fn seed_markers(conn: &Connection) -> Result<Vec<SeedMarker>> {
    let mut statement =
        conn.prepare("SELECT key, created_at FROM seed_markers ORDER BY key ASC")?;
    let mut rows = statement.query([])?;
    let mut markers = Vec::new();
    while let Some(row) = rows.next()? {
        markers.push(SeedMarker {
            key: row.get(0)?,
            created_at: row.get(1)?,
        });
    }
    Ok(markers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::change_log::Entry;
    use crate::db::Db;
    use mc_shared::api::CreateCategoryInput;
    use mc_shared::rules::{
        AndNode, FieldLeaf, NotNode, RuleField, RuleOperator, RuleValue, SemanticLeaf,
    };

    fn store() -> Db {
        Db::open_in_memory().expect("in-memory store")
    }

    fn subject_tree() -> RuleNode {
        RuleNode::Field(FieldLeaf {
            field: RuleField::Subject,
            op: RuleOperator::Contains,
            value: Some(RuleValue::String("周报".to_owned())),
            which: None,
        })
    }

    fn category(db: &Db) -> String {
        db.transaction(|tx| {
            categories::create(
                tx,
                &CreateCategoryInput {
                    name: "工作".to_owned(),
                    enter_todo: true,
                    broadcast: false,
                },
            )
        })
        .expect("category")
        .id
    }

    fn rule_input(category_id: &str, name: &str) -> CreateRuleInput {
        CreateRuleInput {
            name: name.to_owned(),
            category_id: category_id.to_owned(),
            tree: subject_tree(),
            enabled: None,
            order: None,
        }
    }

    fn log(db: &Db) -> Vec<Entry> {
        db.read(|conn| change_log::entries_since(conn, 0, 100))
            .expect("change log")
    }

    #[test]
    fn create_appends_at_the_end_and_logs_the_tree() {
        let db = store();
        let category_id = category(&db);
        let first = db
            .transaction(|tx| create(tx, &rule_input(&category_id, "第一")))
            .expect("first");
        let second = db
            .transaction(|tx| create(tx, &rule_input(&category_id, "第二")))
            .expect("second");

        assert_eq!(first.order, 0, "the first rule starts at zero");
        assert_eq!(second.order, 1, "an absent order appends");
        assert!(first.enabled, "enabled defaults to true");

        let entries = log(&db);
        let rule_entry = entries
            .iter()
            .find(|entry| entry.entity == "rules")
            .expect("rule row");
        assert_eq!(rule_entry.entity_id, first.id);
        assert!(rule_entry.payload.contains("\"tree\""));
        assert!(
            rule_entry.payload.contains("\"kind\":\"field\""),
            "the change-log payload is the bare v1.1 node (R15)"
        );

        // Storage keeps the versioned envelope even though the wire is bare.
        let stored: String = db
            .read(|conn| {
                Ok(conn.query_row(
                    "SELECT tree_json FROM rules WHERE id = ?1",
                    [&first.id],
                    |row| row.get(0),
                )?)
            })
            .expect("stored tree");
        assert!(stored.contains("\"version\":1"), "stored: {stored}");
        assert!(stored.contains("\"root\""), "stored: {stored}");
    }

    #[test]
    fn create_refuses_a_missing_category_an_invalid_tree_and_a_blank_name() {
        let db = store();
        let category_id = category(&db);

        db.transaction(|tx| {
            assert!(matches!(
                create(tx, &rule_input("missing", "规则")),
                Err(StoreError::NotFound(_))
            ));
            assert!(matches!(
                create(tx, &rule_input(&category_id, "  ")),
                Err(StoreError::Data(_))
            ));

            let empty_group = RuleNode::And(AndNode { children: vec![] });
            let mut input = rule_input(&category_id, "空组");
            input.tree = empty_group;
            assert!(matches!(create(tx, &input), Err(StoreError::Data(_))));

            let blank_semantic = RuleNode::Semantic(SemanticLeaf {
                expr: " ".to_owned(),
            });
            let mut input = rule_input(&category_id, "空语义");
            input.tree = blank_semantic;
            assert!(matches!(create(tx, &input), Err(StoreError::Data(_))));

            let mut deep = subject_tree();
            for _ in 0..=RULE_MAX_DEPTH {
                deep = RuleNode::Not(NotNode {
                    child: Box::new(deep),
                });
            }
            let mut input = rule_input(&category_id, "太深");
            input.tree = deep;
            assert!(matches!(create(tx, &input), Err(StoreError::Data(_))));
            Ok(())
        })
        .expect("every refusal is typed");
    }

    #[test]
    fn listing_breaks_order_index_ties_by_insertion_order() {
        let db = store();
        let category_id = category(&db);
        // Same order index and same timestamp: insertion order decides.
        db.transaction(|tx| {
            for (id, name) in [("b", "第二"), ("a", "第一")] {
                tx.execute(
                    "INSERT INTO rules
                            (id, name, category_id, tree_json, enabled, order_index,
                             created_at, updated_at)
                     VALUES (?1, ?2, ?3, '{\"kind\":\"field\",\"field\":\"subject\",\"op\":\"contains\",\"value\":\"周报\"}',
                             1, 0, '2026-11-12T00:00:00.000Z', '2026-11-12T00:00:00.000Z')",
                    params![id, name, &category_id],
                )?;
            }
            Ok(())
        })
        .expect("fixtures");

        let listed = db.read(list).expect("list");
        assert_eq!(
            listed
                .iter()
                .map(|rule| rule.id.as_str())
                .collect::<Vec<_>>(),
            vec!["b", "a"],
            "ties keep insertion order"
        );
    }

    #[test]
    fn list_is_ordered_and_enabled_filtering_works() {
        let db = store();
        let category_id = category(&db);
        let first = db
            .transaction(|tx| create(tx, &rule_input(&category_id, "第一")))
            .expect("first");
        db.transaction(|tx| create(tx, &rule_input(&category_id, "第二")))
            .expect("second");

        let listed = db.read(list).expect("list");
        assert_eq!(
            listed
                .iter()
                .map(|rule| rule.name.as_str())
                .collect::<Vec<_>>(),
            vec!["第一", "第二"]
        );

        db.transaction(|tx| {
            update(
                tx,
                &first.id,
                &UpdateRuleInput {
                    enabled: Some(false),
                    ..UpdateRuleInput::default()
                },
            )
        })
        .expect("disable")
        .expect("exists");
        let enabled = db.read(list_enabled).expect("enabled");
        assert_eq!(enabled.len(), 1);
        assert_eq!(enabled[0].name, "第二");
    }

    #[test]
    fn the_read_path_accepts_a_bare_node_and_the_versioned_envelope() {
        let db = store();
        let category_id = category(&db);
        let bare = serde_json::to_string(&subject_tree()).expect("bare node JSON");
        assert!(
            !bare.contains("version"),
            "the wire form carries no envelope: {bare}"
        );
        db.transaction(|tx| {
            // A row in the frozen v1.1 form: the bare node, no envelope.
            tx.execute(
                "INSERT INTO rules
                        (id, name, category_id, tree_json, enabled, order_index, created_at, updated_at)
                 VALUES ('old', '旧规则', ?1, ?2, 1, 0,
                         '2026-11-12T00:00:00.000Z', '2026-11-12T00:00:00.000Z')",
                params![&category_id, &bare],
            )?;
            Ok(())
        })
        .expect("legacy row");

        let rule = db
            .read(|conn| get(conn, "old"))
            .expect("get")
            .expect("exists");
        assert_eq!(
            rule.tree,
            subject_tree(),
            "a bare v1.1 node reads back through the envelope type"
        );
    }

    #[test]
    fn a_tree_round_trips_and_an_empty_patch_writes_nothing() {
        let db = store();
        let category_id = category(&db);
        let rule = db
            .transaction(|tx| create(tx, &rule_input(&category_id, "规则")))
            .expect("create");
        assert_eq!(
            rule.tree,
            subject_tree(),
            "the stored tree reads back equal"
        );

        let before = log(&db).len();
        let unchanged = db
            .transaction(|tx| update(tx, &rule.id, &UpdateRuleInput::default()))
            .expect("empty patch");
        assert_eq!(unchanged, Some(rule.clone()));
        assert_eq!(log(&db).len(), before, "the empty patch logged nothing");

        let patched = db
            .transaction(|tx| {
                update(
                    tx,
                    &rule.id,
                    &UpdateRuleInput {
                        name: Some("改名".to_owned()),
                        order: Some(7),
                        ..UpdateRuleInput::default()
                    },
                )
            })
            .expect("patch")
            .expect("exists");
        assert_eq!(patched.name, "改名");
        assert_eq!(patched.order, 7);
        assert_eq!(
            patched.tree,
            subject_tree(),
            "an absent tree keeps its value"
        );
    }

    #[test]
    fn reorder_applies_display_order_and_dedupes() {
        let db = store();
        let category_id = category(&db);
        let first = db
            .transaction(|tx| create(tx, &rule_input(&category_id, "第一")))
            .expect("first");
        let second = db
            .transaction(|tx| create(tx, &rule_input(&category_id, "第二")))
            .expect("second");

        let reordered = db
            .transaction(|tx| {
                reorder(
                    tx,
                    &[
                        second.id.clone(),
                        first.id.clone(),
                        second.id.clone(),
                        first.id.clone(),
                    ],
                )
            })
            .expect("reorder");
        assert_eq!(
            reordered
                .iter()
                .map(|rule| rule.name.as_str())
                .collect::<Vec<_>>(),
            vec!["第二", "第一"]
        );
        assert_eq!(
            reordered.iter().map(|rule| rule.order).collect::<Vec<_>>(),
            vec![0, 1]
        );
    }

    #[test]
    fn reorder_with_an_unknown_id_writes_nothing() {
        let db = store();
        let category_id = category(&db);
        let first = db
            .transaction(|tx| create(tx, &rule_input(&category_id, "第一")))
            .expect("first");
        let before = log(&db).len();

        let refused = db.transaction(|tx| reorder(tx, &[first.id.clone(), "missing".to_owned()]));
        assert!(matches!(refused, Err(StoreError::NotFound(_))));
        assert_eq!(log(&db).len(), before, "no half-reordered list");
    }

    #[test]
    fn delete_writes_the_tombstone_once_and_logs_both_rows() {
        let db = store();
        let category_id = category(&db);
        let rule = db
            .transaction(|tx| create(tx, &rule_input(&category_id, "规则")))
            .expect("create");
        let before = log(&db).len();

        assert!(db.transaction(|tx| delete(tx, &rule.id)).expect("delete"));
        let entries = log(&db)[before..].to_vec();
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.entity.as_str())
                .collect::<Vec<_>>(),
            vec!["rules", "seed_markers"]
        );
        assert!(
            db.read(|conn| is_tombstoned(conn, &rule.id))
                .expect("tombstone")
        );

        assert!(!db.transaction(|tx| delete(tx, &rule.id)).expect("again"));
        db.transaction(|tx| tombstone(tx, &rule.id))
            .expect("an existing tombstone is not rewritten");
        assert_eq!(
            log(&db).len(),
            before + 2,
            "the second delete and the repeated tombstone wrote nothing"
        );
    }

    #[test]
    fn seed_markers_are_a_generic_store() {
        let db = store();
        assert!(
            db.transaction(|tx| set_seed_marker(tx, "created:broadcast"))
                .expect("set"),
            "the first write inserts"
        );
        assert!(
            !db.transaction(|tx| set_seed_marker(tx, "created:broadcast"))
                .expect("idempotent set")
        );
        let markers = db.read(seed_markers).expect("markers");
        assert_eq!(markers.len(), 1);
        assert_eq!(markers[0].key, "created:broadcast");
        assert!(
            db.transaction(|tx| clear_seed_marker(tx, "created:broadcast"))
                .expect("clear")
        );
        assert!(db.read(seed_markers).expect("markers").is_empty());
    }
}
