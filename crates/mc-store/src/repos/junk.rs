//! Per-account junk policy and the durable first-receipt work queue.

use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::json;

use crate::{
    change_log::{self, Op},
    db::{Result, StoreError},
    repos::accounts,
};

pub fn manual(conn: &Connection, message_id: &str) -> Result<Option<bool>> {
    Ok(conn
        .query_row(
            "SELECT is_junk FROM junk_overrides WHERE message_id = ?1",
            [message_id],
            |row| row.get(0),
        )
        .optional()?)
}

pub fn set_manual(conn: &Connection, message_id: &str, is_junk: bool) -> Result<()> {
    let old = manual(conn, message_id)?;
    if old == Some(is_junk) {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO junk_overrides(message_id, is_junk) VALUES (?1, ?2)
                  ON CONFLICT(message_id) DO UPDATE SET is_junk = excluded.is_junk",
        params![message_id, is_junk],
    )?;
    change_log::append(
        conn,
        "junk_overrides",
        message_id,
        if old.is_some() {
            Op::Update
        } else {
            Op::Insert
        },
        &json!({"messageId": message_id, "isJunk": is_junk}).to_string(),
    )?;
    Ok(())
}

pub fn blocked(conn: &Connection, account: &str, email: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM blocked_senders WHERE account_id = ?1 AND email = ?2)",
        params![account, email.trim().to_ascii_lowercase()],
        |row| row.get(0),
    )?)
}

pub fn set_blocked(conn: &Connection, account: &str, email: &str, block: bool) -> Result<()> {
    if accounts::get(conn, account)?.is_none() {
        return Err(StoreError::NotFound("邮箱账号不存在".into()));
    }
    let changed = if block {
        conn.execute(
            "INSERT INTO blocked_senders(account_id, email) VALUES (?1, ?2) ON CONFLICT DO NOTHING",
            params![account, email],
        )?
    } else {
        conn.execute(
            "DELETE FROM blocked_senders WHERE account_id = ?1 AND email = ?2",
            params![account, email],
        )?
    };
    if changed != 0 {
        change_log::append(
            conn,
            "blocked_senders",
            &json!([account, email]).to_string(),
            if block { Op::Insert } else { Op::Delete },
            &json!({"accountId": account, "email": email}).to_string(),
        )?;
    }
    Ok(())
}

pub fn rule_ids(conn: &Connection) -> Result<BTreeSet<String>> {
    let mut query = conn.prepare("SELECT rule_id FROM junk_rules ORDER BY rule_id")?;
    let rows = query.query_map([], |row| row.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The caller wraps validation, the replacement and its log in one transaction.
pub fn replace_rules(conn: &Connection, wanted: &BTreeSet<String>) -> Result<()> {
    for id in wanted {
        let scope: Option<String> = conn.query_row("SELECT COALESCE(json_extract(tree_json, '$.scope'), 'mail') FROM rules WHERE id = ?1",
            [id], |row| row.get(0)).optional()?;
        match scope.as_deref() {
            None => return Err(StoreError::NotFound("垃圾邮件规则不存在".into())),
            Some("task") => return Err(StoreError::Data("任务规则不能用于垃圾邮件".into())),
            Some(_) => {}
        }
    }
    let current = rule_ids(conn)?;
    for id in current.difference(wanted) {
        drop_rule(conn, id)?;
    }
    for id in wanted.difference(&current) {
        conn.execute("INSERT INTO junk_rules(rule_id) VALUES (?1)", [id])?;
        change_log::append(
            conn,
            "junk_rules",
            id,
            Op::Insert,
            &json!({"ruleId": id}).to_string(),
        )?;
    }
    Ok(())
}

pub(crate) fn drop_rule(conn: &Connection, rule_id: &str) -> Result<()> {
    if conn.execute("DELETE FROM junk_rules WHERE rule_id = ?1", [rule_id])? > 0 {
        change_log::append(
            conn,
            "junk_rules",
            rule_id,
            Op::Delete,
            &json!({"ruleId": rule_id}).to_string(),
        )?;
    }
    Ok(())
}

#[derive(Debug)]
pub struct Pending {
    pub message_id: String,
    pub verify_source: bool,
}

/// Only first-time delivery to Inbox calls this, in the same transaction as the mail.
pub fn enqueue(conn: &Connection, message_id: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO junk_pending(message_id) VALUES (?1) ON CONFLICT DO NOTHING",
        [message_id],
    )?;
    Ok(())
}

pub fn due(conn: &Connection, limit: u32) -> Result<Vec<Pending>> {
    let mut query = conn.prepare(
        "SELECT jp.message_id, jp.verify_source FROM junk_pending jp
        JOIN messages m ON m.id = jp.message_id JOIN accounts a ON a.id = m.account_id
        WHERE a.enabled = 1 AND jp.next_attempt <= unixepoch()
        ORDER BY jp.next_attempt, jp.message_id LIMIT ?1",
    )?;
    let rows = query.query_map([limit], |row| {
        Ok(Pending {
            message_id: row.get(0)?,
            verify_source: row.get(1)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn pending(conn: &Connection, message_id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM junk_pending WHERE message_id = ?1)",
        [message_id],
        |row| row.get(0),
    )?)
}

pub fn retry(conn: &Connection, message_id: &str, verify_source: bool) -> Result<()> {
    conn.execute(
        "UPDATE junk_pending SET next_attempt = unixepoch() + 30,
        verify_source = MAX(verify_source, ?2) WHERE message_id = ?1",
        params![message_id, verify_source],
    )?;
    Ok(())
}

/// Marks the intent before a remote call. A prior intent requires verifying
/// that the source still contains the message before issuing another move.
pub fn begin_move(conn: &Connection, message_id: &str) -> Result<bool> {
    let inserted = conn.execute(
        "INSERT INTO junk_move_attempts(message_id) VALUES (?1) ON CONFLICT DO NOTHING",
        [message_id],
    )?;
    Ok(inserted == 0)
}

pub fn finish_move(conn: &Connection, message_id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM junk_move_attempts WHERE message_id = ?1",
        [message_id],
    )?;
    Ok(())
}

pub fn finish(conn: &Connection, message_id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM junk_pending WHERE message_id = ?1",
        [message_id],
    )?;
    Ok(())
}
