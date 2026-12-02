//! Local calendar records, recurrence queries and transactional import.

mod invites;
pub use invites::*;

use jiff::{SignedDuration, Timestamp};
use mc_shared::calendar::{
    CalendarInput, CalendarItem, CalendarOccurrence, CalendarPatch, ImportReceipt, time,
};
use rusqlite::{Connection, Row, params};
use serde_json::json;
use uuid::Uuid;

use crate::{
    change_log::{self, Op},
    db::{Result, StoreError},
};

const ENTITY: &str = "calendar_items";
const FIELDS: &str = "id,uid,revision,created_at,updated_at,data_json";

fn invalid() -> StoreError {
    StoreError::Data("invalid calendar item or range".to_owned())
}
fn id() -> String {
    Uuid::new_v4().to_string()
}

fn decode<T: serde::de::DeserializeOwned>(value: &str) -> Result<T> {
    serde_json::from_str(value)
        .map_err(|_| StoreError::Data("invalid stored calendar record".to_owned()))
}

fn row(value: &Row<'_>) -> Result<CalendarItem> {
    Ok(CalendarItem {
        id: value.get(0)?,
        uid: value.get(1)?,
        revision: value.get(2)?,
        created_at: value.get(3)?,
        updated_at: value.get(4)?,
        calendar: decode(&value.get::<_, String>(5)?)?,
    })
}

pub fn list_all(conn: &Connection) -> Result<Vec<CalendarItem>> {
    let mut statement =
        conn.prepare(&format!("SELECT {FIELDS} FROM calendar_items ORDER BY uid"))?;
    let mut rows = statement.query([])?;
    let mut items = Vec::new();
    while let Some(value) = rows.next()? {
        items.push(row(value)?);
    }
    Ok(items)
}

pub fn for_each(
    conn: &Connection,
    mut visit: impl FnMut(CalendarItem) -> Result<()>,
) -> Result<()> {
    let mut query = conn.prepare("SELECT id FROM calendar_items ORDER BY uid")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        visit(get(conn, &id)?.ok_or_else(invalid)?)?;
    }
    Ok(())
}

pub fn occurrences(
    conn: &Connection,
    from: Timestamp,
    to: Timestamp,
) -> Result<Vec<CalendarOccurrence>> {
    if to <= from || to.duration_since(from) > SignedDuration::from_hours(366 * 24) {
        return Err(invalid());
    }
    let mut items = Vec::new();
    for item in list_all(conn)? {
        time::expand(&item, from, to, &mut items).map_err(|_| invalid())?;
    }
    items.sort_by(|a, b| {
        (
            time::absolute(&a.start_at).ok(),
            &a.item.id,
            &a.occurrence_id,
        )
            .cmp(&(
                time::absolute(&b.start_at).ok(),
                &b.item.id,
                &b.occurrence_id,
            ))
    });
    Ok(items)
}

pub fn get(conn: &Connection, id: &str) -> Result<Option<CalendarItem>> {
    select(conn, "id", id)
}

fn select(conn: &Connection, field: &str, value: &str) -> Result<Option<CalendarItem>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {FIELDS} FROM calendar_items WHERE {field}=?1"
    ))?;
    let mut rows = statement.query([value])?;
    rows.next()?.map(row).transpose()
}

pub fn create(conn: &Connection, input: CalendarInput) -> Result<CalendarItem> {
    insert(conn, format!("{}@mailcollect.local", id()), input)
}

fn insert(conn: &Connection, uid: String, input: CalendarInput) -> Result<CalendarItem> {
    if uid.is_empty() || uid.len() > 1024 || uid.contains(['\r', '\n', '\0']) {
        return Err(invalid());
    }
    let calendar = time::normalize(input).map_err(|_| invalid())?;
    let now = time::plus_zero(Timestamp::now());
    let item = CalendarItem {
        id: id(),
        uid,
        revision: id(),
        created_at: now.clone(),
        updated_at: now,
        calendar,
    };
    conn.execute("INSERT INTO calendar_items(id,uid,revision,created_at,updated_at,data_json) VALUES(?1,?2,?3,?4,?5,?6)",params![item.id,item.uid,item.revision,item.created_at,item.updated_at,json!(item.calendar).to_string()])?;
    log(conn, &item.id, Op::Insert)?;
    Ok(item)
}

pub fn patch(
    conn: &Connection,
    identifier: &str,
    patch: CalendarPatch,
) -> Result<Option<CalendarItem>> {
    let Some(item) = get(conn, identifier)? else {
        return Ok(None);
    };
    let mut input = item.calendar.clone();
    if !patch.apply(&mut input) {
        return Err(invalid());
    }
    replace(conn, item, input).map(Some)
}

fn replace(
    conn: &Connection,
    mut item: CalendarItem,
    input: CalendarInput,
) -> Result<CalendarItem> {
    let next = time::normalize(input).map_err(|_| invalid())?;
    if item.calendar == next {
        return Ok(item);
    }
    item.calendar = next;
    item.revision = id();
    item.updated_at = time::plus_zero(Timestamp::now());
    conn.execute(
        "UPDATE calendar_items SET revision=?2,updated_at=?3,data_json=?4 WHERE id=?1",
        params![
            item.id,
            item.revision,
            item.updated_at,
            json!(item.calendar).to_string()
        ],
    )?;
    log(conn, &item.id, Op::Update)?;
    Ok(item)
}

pub fn delete(conn: &Connection, identifier: &str) -> Result<bool> {
    if conn.execute("DELETE FROM calendar_items WHERE id=?1", [identifier])? == 0 {
        return Ok(false);
    }
    log(conn, identifier, Op::Delete)?;
    Ok(true)
}

pub fn import_items(
    conn: &Connection,
    items: impl IntoIterator<Item = (String, CalendarInput)>,
) -> Result<(ImportReceipt, Vec<String>)> {
    let mut receipt = ImportReceipt {
        imported: 0,
        duplicates: 0,
    };
    let mut changed = Vec::new();
    for (uid, input) in items {
        let input = time::normalize(input).map_err(|_| invalid())?;
        if let Some(previous) = select(conn, "uid", &uid)? {
            if previous.calendar != input {
                return Err(StoreError::Conflict(
                    "calendar UID already has different content".to_owned(),
                ));
            }
            receipt.duplicates += 1;
        } else {
            changed.push(insert(conn, uid, input)?.id);
            receipt.imported += 1;
        }
    }
    Ok((receipt, changed))
}

fn log(conn: &Connection, identifier: &str, op: Op) -> Result<()> {
    change_log::append(
        conn,
        ENTITY,
        identifier,
        op,
        &json!({"id":identifier}).to_string(),
    )?;
    Ok(())
}
