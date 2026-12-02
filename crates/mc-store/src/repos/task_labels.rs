//! Task-category links in the versioned, private settings namespace.

use jiff::Timestamp;
use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, params};
use serde_json::json;

use super::settings;
use crate::change_log::{self, Op};
use crate::db::{Result, StoreError};

pub const KEY: &str = "internal.taskRuleLabels.v1";
pub type Labels = BTreeMap<String, BTreeSet<String>>;

pub fn load(conn: &Connection) -> Result<Labels> {
    let Some(value) = settings::get(conn, KEY)? else {
        return Ok(Labels::new());
    };
    serde_json::from_value(value)
        .map_err(|_| StoreError::Data("invalid stored task rule labels".into()))
}

/// Updates only the requested tasks. All changed pairs and the projection are
/// written in the caller's transaction.
pub fn replace(conn: &Connection, desired: Labels) -> Result<()> {
    let mut current = load(conn)?;
    let mut changed = false;
    for (task, next) in desired {
        let previous = current.remove(&task).unwrap_or_default();
        for category in previous.difference(&next) {
            log(conn, &task, category, Op::Delete)?;
            changed = true;
        }
        for category in next.difference(&previous) {
            log(conn, &task, category, Op::Insert)?;
            changed = true;
        }
        if !next.is_empty() {
            current.insert(task, next);
        }
    }
    if changed {
        let json = serde_json::to_string(&current)
            .map_err(|_| StoreError::Data("could not encode task rule labels".into()))?;
        let now = format!("{:.3}", Timestamp::now());
        conn.execute(
            "INSERT INTO settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json, updated_at=excluded.updated_at",
            params![KEY, json, now],
        )?;
    }
    Ok(())
}

fn log(conn: &Connection, task: &str, category: &str, op: Op) -> Result<()> {
    let key = json!([task, category]).to_string();
    let payload = json!({"taskId": task, "categoryId": category}).to_string();
    change_log::append(conn, "task_rule_labels", &key, op, &payload)?;
    Ok(())
}

pub fn clear_task(conn: &Connection, id: &str) -> Result<()> {
    replace(conn, Labels::from([(id.to_owned(), BTreeSet::new())]))
}

pub fn clear_category(conn: &Connection, id: &str) -> Result<()> {
    let desired = load(conn)?
        .into_iter()
        .filter_map(|(task, mut categories)| categories.remove(id).then_some((task, categories)))
        .collect();
    replace(conn, desired)
}

/// Removes labels whose parent task was removed by SQLite's foreign keys.
pub fn prune_deleted_tasks(conn: &Connection) -> Result<()> {
    let current = load(conn)?;
    if current.is_empty() {
        return Ok(());
    }
    let mut exists = conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM todos WHERE id = ?1)")?;
    let mut desired = Labels::new();
    for id in current.into_keys() {
        if !exists.query_row([&id], |row| row.get::<_, bool>(0))? {
            desired.insert(id, BTreeSet::new());
        }
    }
    replace(conn, desired)
}
