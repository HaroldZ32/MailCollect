use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, params};
use serde_json::json;

use super::{ThreadRecord, assign_message, delete, ensure, get, now_iso, recount, set_ignored};
use crate::change_log::{self, Op};
use crate::db::{Result, StoreError};
use crate::repos::mail::{self, StoredMessage};

const BACKFILL_KEY: &str = "m2.threads.rfc-backfilled";

/// Links RFC ancestors and children in this account, retaining existing provider conversations.
///
/// # Errors
/// Returns a store error if any membership or tombstone cannot be written.
pub fn attach_rfc(conn: &Connection, message: &StoredMessage) -> Result<()> {
    if message.thread_id.as_deref().is_some_and(provider_thread) {
        return Ok(());
    }
    let own =
        Some(message.message_id.trim_matches(['<', '>', ' '])).filter(|value| !value.is_empty());
    let references: Vec<_> = message
        .references
        .iter()
        .map(|id| id.trim())
        .chain(message.in_reply_to.iter().map(|id| id.trim()))
        .filter(|id| !id.is_empty() && Some(*id) != own)
        .collect();
    let (related, threads) = related(conn, message, own, &references)?;
    if references.is_empty() && related.is_empty() && threads.is_empty() {
        return Ok(());
    }
    let mut candidates = Vec::new();
    for id in threads {
        if let Some(thread) =
            get(conn, &id)?.filter(|thread| thread.account_id == message.account_id)
        {
            candidates.push(thread);
        }
    }
    candidates.sort_unstable_by(|left, right| {
        (!provider_thread(&left.id), &left.created_at, &left.id).cmp(&(
            !provider_thread(&right.id),
            &right.created_at,
            &right.id,
        ))
    });
    let target = match candidates.first() {
        Some(thread) => thread.clone(),
        None => {
            let root = references.first().copied().or(own);
            ensure(conn, &message.account_id, root, &message.subject)?
        }
    };
    for (id, thread) in related {
        if thread.is_none() {
            assign_message(conn, &target.id, &id)?;
        }
    }
    assign_message(conn, &target.id, &message.id)?;
    for old in candidates
        .into_iter()
        .filter(|old| old.id != target.id && !provider_thread(&old.id))
    {
        merge(conn, &target, &old)?;
    }
    Ok(())
}

fn provider_thread(id: &str) -> bool {
    id.starts_with("provider-thread:")
}

type Related = (BTreeMap<String, Option<String>>, BTreeSet<String>);

fn related(
    conn: &Connection,
    message: &StoredMessage,
    own: Option<&str>,
    references: &[&str],
) -> Result<Related> {
    let mut related = BTreeMap::new();
    let mut threads: BTreeSet<_> = message.thread_id.iter().cloned().collect();
    let keys = json!(references).to_string();
    let mut statement = conn.prepare(
        "SELECT m.id, m.thread_id FROM messages m
          WHERE account_id = ?1 AND id <> ?2 AND (
                trim(m.message_id, '<> ') IN (SELECT value FROM json_each(?3)) OR
                (?4 IS NOT NULL AND (trim(m.message_id, '<> ') = ?4 OR m.in_reply_to = ?4
                  OR EXISTS (SELECT 1 FROM json_each(m.references_json) WHERE value = ?4))))",
    )?;
    let mut rows = statement.query(params![&message.account_id, &message.id, &keys, own])?;
    while let Some(row) = rows.next()? {
        let thread: Option<String> = row.get(1)?;
        threads.extend(thread.iter().cloned());
        related.insert(row.get(0)?, thread);
    }
    let mut statement = conn.prepare(
        "SELECT id FROM threads WHERE account_id = ?1 AND (root_message_id = ?2
          OR root_message_id IN (SELECT value FROM json_each(?3)))",
    )?;
    let mut rows = statement.query(params![&message.account_id, own, &keys])?;
    while let Some(row) = rows.next()? {
        threads.insert(row.get(0)?);
    }
    Ok((related, threads))
}

fn merge(conn: &Connection, target: &ThreadRecord, old: &ThreadRecord) -> Result<()> {
    if old.ignored {
        set_ignored(conn, &target.id, true)?;
    }
    let now = now_iso();
    for (table, entity) in [("messages", "messages"), ("todos", "todos")] {
        let sql = format!(
            "UPDATE {table} SET thread_id = ?1, updated_at = ?2 WHERE thread_id = ?3 RETURNING id"
        );
        let mut statement = conn.prepare(&sql)?;
        let changed = statement
            .query_map(params![&target.id, &now, &old.id], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for id in changed {
            change_log::append(
                conn,
                entity,
                &id,
                Op::Update,
                &json!({"id":id, "threadId":target.id}).to_string(),
            )?;
        }
    }
    recount(conn, &target.id)?;
    if !delete(conn, &old.id)? {
        return Err(StoreError::NotFound("merged conversation".to_owned()));
    }
    Ok(())
}

/// Reconciles previous cached RFC replies once, without modifying Graph IDs.
///
/// # Errors
/// Returns a store error and leaves the migration marker unset on failure.
pub fn initialize_rfc(conn: &Connection) -> Result<()> {
    if conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM meta WHERE key = ?1)",
        [BACKFILL_KEY],
        |row| row.get::<_, bool>(0),
    )? {
        return Ok(());
    }
    let mut statement = conn.prepare(
        "SELECT id FROM messages WHERE in_reply_to IS NOT NULL OR references_json <> '[]'
          ORDER BY sent_at ASC, id ASC",
    )?;
    let ids = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for id in ids {
        if let Some(message) = mail::get(conn, &id)? {
            attach_rfc(conn, &message)?;
        }
    }
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, '1')",
        [BACKFILL_KEY],
    )?;
    Ok(())
}
