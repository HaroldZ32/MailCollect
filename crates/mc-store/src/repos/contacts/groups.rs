use std::collections::HashSet;

use mc_shared::contacts::{ContactGroup, CreateGroup, UpdateGroup};
use rusqlite::{Connection, OptionalExtension, Row, params};
use uuid::Uuid;

use super::{append, array, name};
use crate::change_log::Op;
use crate::db::{Result, StoreError};
use crate::normalize::normalize;

const ENTITY: &str = "contact_groups";
const PROJECTION: &str = "SELECT g.id,g.name,(SELECT json_group_array(contact_id ORDER BY position)
    FROM contact_group_members WHERE group_id=g.id) FROM contact_groups g";

fn group_row(row: &Row<'_>) -> rusqlite::Result<ContactGroup> {
    Ok(ContactGroup {
        id: row.get(0)?,
        name: row.get(1)?,
        contact_ids: array(row, 2)?,
    })
}

/// Lists groups by normalized name then ID.
/// # Errors
/// Returns a store error when the database cannot be read.
pub fn list_groups(conn: &Connection) -> Result<Vec<ContactGroup>> {
    let mut statement = conn.prepare(&format!("{PROJECTION} ORDER BY g.name_key,g.id"))?;
    Ok(statement
        .query_map([], group_row)?
        .collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn for_each_group(
    conn: &Connection,
    mut visit: impl FnMut(ContactGroup) -> Result<()>,
) -> Result<()> {
    let mut statement = conn.prepare(&format!("{PROJECTION} ORDER BY g.name_key,g.id"))?;
    for row in statement.query_map([], group_row)? {
        visit(row?)?;
    }
    Ok(())
}

pub(crate) fn group_ids_by_name(conn: &Connection, name: &str) -> Result<Vec<ContactGroup>> {
    let mut statement = conn.prepare(&format!("{PROJECTION} WHERE g.name_key=?1 LIMIT 2"))?;
    Ok(statement
        .query_map([normalize(name)], group_row)?
        .collect::<rusqlite::Result<_>>()?)
}

fn get(conn: &Connection, id: &str) -> Result<ContactGroup> {
    conn.query_row(&format!("{PROJECTION} WHERE g.id=?1"), [id], group_row)
        .optional()?
        .ok_or_else(|| StoreError::NotFound("邮件组不存在".to_owned()))
}

fn checked_members(conn: &Connection, values: &[String]) -> Result<Vec<String>> {
    let mut seen = HashSet::new();
    let mut members = Vec::new();
    let mut exists = conn.prepare("SELECT EXISTS(SELECT 1 FROM contacts WHERE id=?1)")?;
    for id in values {
        if seen.insert(id) {
            if !exists.query_row([id], |row| row.get::<_, bool>(0))? {
                return Err(StoreError::Data("邮件组包含未知的联系人".to_owned()));
            }
            members.push(id.clone());
        }
    }
    Ok(members)
}

fn replace_members(conn: &Connection, group: &ContactGroup) -> Result<()> {
    conn.execute(
        "DELETE FROM contact_group_members WHERE group_id=?1",
        [&group.id],
    )?;
    let mut insert = conn.prepare(
        "INSERT INTO contact_group_members(group_id,contact_id,position) VALUES (?1,?2,?3)",
    )?;
    for (position, id) in (0_i64..).zip(&group.contact_ids) {
        insert.execute(params![group.id, id, position])?;
    }
    Ok(())
}

pub(super) fn containing(conn: &Connection, contact_id: &str) -> Result<Vec<String>> {
    let mut statement = conn.prepare(
        "SELECT group_id FROM contact_group_members WHERE contact_id=?1 ORDER BY group_id",
    )?;
    Ok(statement
        .query_map([contact_id], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

pub(super) fn log_membership(conn: &Connection, id: &str) -> Result<()> {
    append(conn, ENTITY, id, Op::Update, &get(conn, id)?)
}

/// Adds and logs a group with checked member IDs.
/// # Errors
/// Rejects invalid inputs and propagates storage errors.
pub fn create_group(conn: &Connection, input: &CreateGroup) -> Result<ContactGroup> {
    let group = ContactGroup {
        id: Uuid::new_v4().to_string(),
        name: name(&input.name)?.to_owned(),
        contact_ids: checked_members(conn, &input.contact_ids)?,
    };
    conn.execute(
        "INSERT INTO contact_groups(id,name,name_key) VALUES (?1,?2,?3)",
        params![group.id, group.name, normalize(&group.name)],
    )?;
    replace_members(conn, &group)?;
    append(conn, ENTITY, &group.id, Op::Insert, &group)?;
    Ok(group)
}

/// Replaces provided group fields and logs a changed snapshot.
/// # Errors
/// Rejects invalid fields, a missing group, or a failed storage operation.
pub fn update_group(conn: &Connection, id: &str, patch: &UpdateGroup) -> Result<ContactGroup> {
    let existing = get(conn, id)?;
    let mut next = existing.clone();
    if let Some(value) = &patch.name {
        next.name = name(value)?.to_owned();
    }
    if let Some(values) = &patch.contact_ids {
        next.contact_ids = checked_members(conn, values)?;
    }
    if next == existing {
        return Ok(existing);
    }
    if next.name != existing.name {
        conn.execute(
            "UPDATE contact_groups SET name=?2,name_key=?3 WHERE id=?1",
            params![id, next.name, normalize(&next.name)],
        )?;
    }
    if next.contact_ids != existing.contact_ids {
        replace_members(conn, &next)?;
    }
    append(conn, ENTITY, id, Op::Update, &next)?;
    Ok(next)
}

/// Deletes the group and records its tombstone. Contacts are retained.
/// # Errors
/// Returns a store error for a missing group or a failed write.
pub fn delete_group(conn: &Connection, id: &str) -> Result<()> {
    let existing = get(conn, id)?;
    conn.execute("DELETE FROM contact_groups WHERE id=?1", [id])?;
    append(conn, ENTITY, id, Op::Delete, &existing)
}
