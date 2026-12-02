//! Local address book. Run writes inside `Db::transaction`.

mod groups;
mod suggestions;

pub use groups::{create_group, delete_group, list_groups, update_group};
pub(crate) use groups::{for_each_group, group_ids_by_name};
pub use suggestions::autocomplete;

use std::collections::HashSet;

use mc_shared::contacts::{Contact, CreateContact, UpdateContact, email_key};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;
use uuid::Uuid;

use crate::change_log::{self, Op};
use crate::db::{Result, StoreError};
use crate::normalize::normalize;

const ENTITY: &str = "contacts";
const PROJECTION: &str = "SELECT c.id,c.name,(SELECT json_group_array(email ORDER BY position)
    FROM contact_emails WHERE contact_id=c.id) FROM contacts c";

fn contact_row(row: &Row<'_>) -> rusqlite::Result<Contact> {
    Ok(Contact {
        id: row.get(0)?,
        name: row.get(1)?,
        emails: array(row, 2)?,
    })
}

fn array(row: &Row<'_>, column: usize) -> rusqlite::Result<Vec<String>> {
    serde_json::from_str(&row.get::<_, String>(column)?).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

pub(crate) fn name(value: &str) -> Result<&str> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(StoreError::Data("名称必填且不能包含控制字符".to_owned()));
    }
    Ok(trimmed)
}

fn append(conn: &Connection, entity: &str, id: &str, op: Op, value: &impl Serialize) -> Result<()> {
    let payload = serde_json::to_string(value)
        .map_err(|error| StoreError::Data(format!("contact change encoding failed: {error}")))?;
    change_log::append(conn, entity, id, op, &payload)?;
    Ok(())
}

fn valid_address(address: &str) -> bool {
    let Some((local, domain)) = address.split_once('@') else {
        return false;
    };
    let local_atom = |segment: &str| {
        !segment.is_empty()
            && segment
                .chars()
                .all(|c| c.is_alphanumeric() || "!#$%&'*+-/=?^_`{|}~".contains(c))
    };
    let domain_label = |segment: &str| {
        !segment.is_empty()
            && !segment.starts_with('-')
            && !segment.ends_with('-')
            && segment.chars().all(|c| c.is_alphanumeric() || c == '-')
    };
    address.len() <= 254
        && local.len() <= 64
        && local.split('.').all(local_atom)
        && domain.split('.').all(domain_label)
}

pub(crate) fn checked_emails(input: &[String]) -> Result<Vec<String>> {
    let mut seen = HashSet::new();
    let mut emails = Vec::new();
    for raw in input {
        let trimmed = raw.trim();
        let key = email_key(trimmed);
        if !valid_address(trimmed) || !valid_address(&key) {
            return Err(StoreError::Data("联系人邮箱格式不合法".to_owned()));
        }
        if seen.insert(key) {
            emails.push(trimmed.to_owned());
        }
    }
    if emails.is_empty() {
        return Err(StoreError::Data("至少需要一个联系人邮箱".to_owned()));
    }
    Ok(emails)
}

/// Lists contacts by normalized name then ID.
/// # Errors
/// Returns a store error when the database cannot be read.
pub fn list(conn: &Connection) -> Result<Vec<Contact>> {
    let mut statement = conn.prepare(&format!("{PROJECTION} ORDER BY c.name_key,c.id"))?;
    Ok(statement
        .query_map([], contact_row)?
        .collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn for_each_contact(
    conn: &Connection,
    mut visit: impl FnMut(Contact) -> Result<()>,
) -> Result<()> {
    let mut statement = conn.prepare(&format!("{PROJECTION} ORDER BY c.name_key,c.id"))?;
    for row in statement.query_map([], contact_row)? {
        visit(row?)?;
    }
    Ok(())
}

pub(crate) fn ids_by_email(conn: &Connection, address: &str) -> Result<Vec<String>> {
    let mut statement =
        conn.prepare("SELECT contact_id FROM contact_emails WHERE email_key=?1 LIMIT 2")?;
    Ok(statement
        .query_map([email_key(address)], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn get(conn: &Connection, id: &str) -> Result<Contact> {
    conn.query_row(&format!("{PROJECTION} WHERE c.id=?1"), [id], contact_row)
        .optional()?
        .ok_or_else(|| StoreError::NotFound("联系人不存在".to_owned()))
}

fn replace_emails(conn: &Connection, contact: &Contact) -> Result<()> {
    conn.execute(
        "DELETE FROM contact_emails WHERE contact_id=?1",
        [&contact.id],
    )?;
    let mut insert = conn.prepare(
        "INSERT INTO contact_emails(contact_id,email,email_key,position) VALUES (?1,?2,?3,?4)",
    )?;
    for (position, address) in (0_i64..).zip(&contact.emails) {
        insert.execute(params![contact.id, address, email_key(address), position])?;
    }
    Ok(())
}

/// Adds and logs a contact with a stable ID.
/// # Errors
/// Rejects an invalid name or address and propagates storage errors.
pub fn create(conn: &Connection, input: &CreateContact) -> Result<Contact> {
    let contact = Contact {
        id: Uuid::new_v4().to_string(),
        name: name(&input.name)?.to_owned(),
        emails: checked_emails(&input.emails)?,
    };
    conn.execute(
        "INSERT INTO contacts(id,name,name_key) VALUES (?1,?2,?3)",
        params![contact.id, contact.name, normalize(&contact.name)],
    )?;
    replace_emails(conn, &contact)?;
    append(conn, ENTITY, &contact.id, Op::Insert, &contact)?;
    Ok(contact)
}

/// Replaces supplied fields and logs actual changes.
/// # Errors
/// Rejects invalid fields, a missing contact or failed storage operations.
pub fn update(conn: &Connection, id: &str, patch: &UpdateContact) -> Result<Contact> {
    let existing = get(conn, id)?;
    let mut next = existing.clone();
    if let Some(value) = &patch.name {
        next.name = name(value)?.to_owned();
    }
    if let Some(values) = &patch.emails {
        next.emails = checked_emails(values)?;
    }
    if next == existing {
        return Ok(existing);
    }
    if next.name != existing.name {
        conn.execute(
            "UPDATE contacts SET name=?2,name_key=?3 WHERE id=?1",
            params![id, next.name, normalize(&next.name)],
        )?;
    }
    if next.emails != existing.emails {
        replace_emails(conn, &next)?;
    }
    append(conn, ENTITY, id, Op::Update, &next)?;
    Ok(next)
}

/// Deletes a contact and records changed group snapshots in the same transaction.
/// # Errors
/// Returns a store error for a missing contact or a failed write.
pub fn delete(conn: &Connection, id: &str) -> Result<()> {
    let existing = get(conn, id)?;
    let affected = groups::containing(conn, id)?;
    conn.execute("DELETE FROM contacts WHERE id=?1", [id])?;
    append(conn, ENTITY, id, Op::Delete, &existing)?;
    for group_id in affected {
        groups::log_membership(conn, &group_id)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
