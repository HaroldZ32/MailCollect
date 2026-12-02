//! Scoped rule rows stored in the existing rules table.

use jiff::Timestamp;
use mc_shared::task_rules::{CreateTaskRule, TaskRule, TaskRuleNode, UpdateTaskRule};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use super::{categories, rules};
use crate::change_log::{self, Op};
use crate::db::{Result, StoreError};

pub(super) const MAIL_SCOPE: &str = "COALESCE(json_extract(tree_json, '$.scope') <> 'task', 1)";
pub(super) const TASK_SCOPE: &str = "json_extract(tree_json, '$.scope') = 'task'";
const SELECT: &str = "SELECT id, name, category_id, tree_json, enabled, order_index FROM rules";

#[derive(Serialize, Deserialize)]
struct ScopedTree<T> {
    version: u8,
    scope: Scope,
    root: T,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Scope {
    Task,
}

fn decode(row: &Row<'_>) -> Result<TaskRule> {
    let tree: String = row.get(3)?;
    let tree: ScopedTree<TaskRuleNode> = serde_json::from_str(&tree)
        .map_err(|_| StoreError::Data("invalid stored task rule tree".into()))?;
    if tree.version != 2 {
        return Err(StoreError::Data("unsupported task rule version".into()));
    }
    Ok(TaskRule {
        id: row.get(0)?,
        name: row.get(1)?,
        category_id: row.get(2)?,
        tree: tree.root,
        enabled: row.get(4)?,
        order: row.get(5)?,
    })
}

pub fn list(conn: &Connection) -> Result<Vec<TaskRule>> {
    let mut stmt = conn.prepare(&format!(
        "{SELECT} WHERE {TASK_SCOPE} ORDER BY order_index ASC, created_at ASC, rowid ASC"
    ))?;
    let mut rows = stmt.query([])?;
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        result.push(decode(row)?);
    }
    Ok(result)
}

pub fn for_each(conn: &Connection, mut visit: impl FnMut(TaskRule) -> Result<()>) -> Result<()> {
    let mut query = conn.prepare("SELECT id FROM rules WHERE json_extract(tree_json,'$.scope')='task' ORDER BY order_index,created_at,rowid")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let entry = get(conn, &id)?
            .ok_or_else(|| StoreError::Data("archive source row is missing".into()))?;
        visit(entry)?;
    }
    Ok(())
}

pub fn get(conn: &Connection, id: &str) -> Result<Option<TaskRule>> {
    let mut stmt = conn.prepare(&format!("{SELECT} WHERE id = ?1 AND {TASK_SCOPE}"))?;
    let mut rows = stmt.query([id])?;
    rows.next()?.map(decode).transpose()
}

fn now() -> String {
    format!("{:.3}", Timestamp::now())
}

fn encode(tree: &TaskRuleNode) -> Result<String> {
    serde_json::to_string(&ScopedTree {
        version: 2,
        scope: Scope::Task,
        root: tree,
    })
    .map_err(|_| StoreError::Data("could not encode task rule".into()))
}

fn require_category(conn: &Connection, id: &str) -> Result<()> {
    if categories::exists(conn, id)? {
        return Ok(());
    }
    Err(StoreError::NotFound(format!("category {id}")))
}

fn log(conn: &Connection, rule: &TaskRule, op: Op) -> Result<()> {
    let mut payload = serde_json::to_value(rule)
        .map_err(|_| StoreError::Data("could not encode task rule change".into()))?;
    payload["scope"] = json!("task");
    change_log::append(conn, "rules", &rule.id, op, &payload.to_string())?;
    Ok(())
}

pub fn create(conn: &Connection, input: CreateTaskRule) -> Result<TaskRule> {
    require_category(conn, &input.category_id)?;
    let order = match input.order {
        Some(order) => order,
        None => {
            let next: i64 = conn.query_row(
                &format!("SELECT COALESCE(MAX(order_index), -1) + 1 FROM rules WHERE {TASK_SCOPE}"),
                [],
                |row| row.get(0),
            )?;
            i32::try_from(next).map_err(|_| StoreError::Data("task rule order overflow".into()))?
        }
    };
    let rule = TaskRule {
        id: Uuid::new_v4().to_string(),
        name: input.name,
        category_id: input.category_id,
        tree: input.tree,
        enabled: input.enabled.unwrap_or(true),
        order,
    };
    conn.execute(
        "INSERT INTO rules (id, name, category_id, tree_json, enabled, order_index, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
        params![rule.id, rule.name, rule.category_id, encode(&rule.tree)?, rule.enabled, rule.order, now()],
    )?;
    log(conn, &rule, Op::Insert)?;
    Ok(rule)
}

pub fn update(conn: &Connection, id: &str, patch: UpdateTaskRule) -> Result<Option<TaskRule>> {
    let Some(current) = get(conn, id)? else {
        return Ok(None);
    };
    let updated = TaskRule {
        id: current.id.clone(),
        name: patch.name.unwrap_or_else(|| current.name.clone()),
        category_id: patch
            .category_id
            .unwrap_or_else(|| current.category_id.clone()),
        tree: patch.tree.unwrap_or_else(|| current.tree.clone()),
        enabled: patch.enabled.unwrap_or(current.enabled),
        order: patch.order.unwrap_or(current.order),
    };
    if updated == current {
        return Ok(Some(current));
    }
    require_category(conn, &updated.category_id)?;
    conn.execute(
        "UPDATE rules SET name=?1, category_id=?2, tree_json=?3, enabled=?4, order_index=?5, updated_at=?6 WHERE id=?7",
        params![updated.name, updated.category_id, encode(&updated.tree)?, updated.enabled, updated.order, now(), id],
    )?;
    log(conn, &updated, Op::Update)?;
    Ok(Some(updated))
}

pub fn delete(conn: &Connection, id: &str) -> Result<bool> {
    let category: Option<String> = conn
        .query_row(
            &format!("SELECT category_id FROM rules WHERE id = ?1 AND {TASK_SCOPE}"),
            [id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(category) = category else {
        return Ok(false);
    };
    conn.execute("DELETE FROM rules WHERE id = ?1", [id])?;
    rules::tombstone(conn, id)?;
    change_log::append(
        conn,
        "rules",
        id,
        Op::Delete,
        &json!({"id": id, "categoryId": category, "scope": "task"}).to_string(),
    )?;
    Ok(true)
}
