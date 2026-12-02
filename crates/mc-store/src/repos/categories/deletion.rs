use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use mc_shared::task_rules::CategoryDeletionPreview;
use rusqlite::Connection;
use sha2::{Digest, Sha256};

use crate::db::{Result, StoreError};
use crate::repos::{task_labels, task_rules};

use super::{get, select_strings};

/// Reads the four association sets and their revision without writing.
pub fn deletion_preview(conn: &Connection, id: &str) -> Result<Option<CategoryDeletionPreview>> {
    let Some(category) = get(conn, id)? else {
        return Ok(None);
    };
    let rules = |scope| {
        select_strings(
            conn,
            &format!("SELECT id FROM rules WHERE category_id = ?1 AND {scope} ORDER BY id"),
            id,
        )
    };
    let mail_rules = rules(task_rules::MAIL_SCOPE)?;
    let task_rules = rules(task_rules::TASK_SCOPE)?;
    let mail_labels = select_strings(
        conn,
        "SELECT message_id FROM mail_categories WHERE category_id = ?1 ORDER BY message_id",
        id,
    )?;
    let task_labels = task_labels::load(conn)?
        .into_iter()
        .filter_map(|(task, labels)| labels.contains(id).then_some(task))
        .collect::<Vec<_>>();
    let content = serde_json::to_vec(&(
        &category,
        &mail_rules,
        &mail_labels,
        &task_rules,
        &task_labels,
    ))
    .map_err(|_| StoreError::Data("could not encode category revision".into()))?;
    let count = |rows: &[String]| {
        u32::try_from(rows.len())
            .map_err(|_| StoreError::Data("category association count overflow".into()))
    };
    Ok(Some(CategoryDeletionPreview {
        category_id: category.id,
        mail_rule_count: count(&mail_rules)?,
        mail_label_count: count(&mail_labels)?,
        task_rule_count: count(&task_rules)?,
        task_label_count: count(&task_labels)?,
        revision: URL_SAFE_NO_PAD.encode(Sha256::digest(content)),
    }))
}
