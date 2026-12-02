//! Provider resume positions scoped to an account and folder.

use rusqlite::{Connection, OptionalExtension, params};

use crate::{
    change_log::{self, Op},
    db::Result,
};

pub fn get(conn: &Connection, account_id: &str, resource: &str) -> Result<Option<String>> {
    Ok(conn.query_row(
        "SELECT json_extract(value_json, '$') FROM sync_cursors WHERE account_id = ?1 AND resource = ?2",
        params![account_id, resource],
        |row| row.get(0),
    ).optional()?)
}

pub fn set(
    conn: &Connection,
    account_id: &str,
    resource: &str,
    value: &str,
    now: &str,
) -> Result<()> {
    let previous = get(conn, account_id, resource)?;
    if previous.as_deref() == Some(value) {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO sync_cursors (account_id, resource, value_json, updated_at)
         VALUES (?1, ?2, json_quote(?3), ?4)
         ON CONFLICT (account_id, resource) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
        params![account_id, resource, value, now],
    )?;
    let op = if previous.is_some() {
        Op::Update
    } else {
        Op::Insert
    };
    change_log::append(
        conn,
        "sync_cursors",
        &format!("{account_id}:{resource}"),
        op,
        &serde_json::json!({"accountId": account_id, "resource": resource}).to_string(),
    )?;
    Ok(())
}
