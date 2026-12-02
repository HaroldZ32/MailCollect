//! The original message bytes and the local import identity.
use rusqlite::{Connection, OptionalExtension, params};

use crate::db::Result;

pub const PREFIX: &str = "localEml:";

#[must_use]
pub fn local_key(bytes: &[u8]) -> String {
    format!("{PREFIX}{}", super::attachments::sha256_hex(bytes))
}

pub fn get_raw(conn: &Connection, id: &str) -> Result<Option<Vec<u8>>> {
    Ok(conn
        .query_row(
            "SELECT content FROM message_mime WHERE message_id=?1",
            [id],
            |row| row.get(0),
        )
        .optional()?)
}

/// Keeps the first authoritative raw representation even during a resync.
pub fn remember_raw(conn: &Connection, id: &str, raw: &[u8]) -> Result<()> {
    if !raw.is_empty() {
        conn.execute("INSERT INTO message_mime(message_id,content) VALUES (?1,?2) ON CONFLICT(message_id) DO NOTHING",params![id,raw])?;
    }
    Ok(())
}

pub fn preserve_local_folder(conn: &Connection, folder_id: &str) -> Result<bool> {
    let local = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM messages WHERE folder_id=?1 AND remote_key GLOB 'localEml:*')",
        [folder_id],
        |row| row.get::<_, bool>(0),
    )?;
    if local {
        let mut statement = conn.prepare(
            "SELECT id FROM messages WHERE folder_id=?1 AND remote_key NOT GLOB 'localEml:*'",
        )?;
        let ids = statement
            .query_map([folder_id], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for id in ids {
            super::mail::delete(conn, &id)?;
        }
    }
    Ok(local)
}
