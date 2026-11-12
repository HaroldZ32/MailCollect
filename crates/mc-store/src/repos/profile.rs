//! User profile repository.
//!
//! The store holds exactly one local profile (schema comment: "The single
//! local profile"). [`get`] returns the shared [`UserProfile`]; [`upsert`]
//! inserts on the first save and updates the same row afterwards, so the
//! profile id is stable for the life of the database. Every write appends one
//! `change_log` row (`entity = "profile"`), because that table is the reserved
//! cloud-sync seam.
//!
//! Functions take `&Connection` so they compose with [`Db::read`] and
//! [`Db::transaction`]; a write MUST run inside `Db::transaction`, otherwise
//! the row and its change-log entry would commit separately.
//!
//! [`Db::read`]: crate::db::Db::read
//! [`Db::transaction`]: crate::db::Db::transaction

use chrono::{SecondsFormat, Utc};
use rusqlite::{Connection, Row, params};
use uuid::Uuid;

use mc_shared::api::UpsertProfileInput;
use mc_shared::domain::UserProfile;

use crate::change_log::{self, Op};
use crate::db::{Result, StoreError};

/// IANA zone used when the client sends an empty one (API §3.2).
pub const DEFAULT_TIMEZONE: &str = "Asia/Shanghai";

/// Change-log entity name for the profile row.
const ENTITY: &str = "profile";

const SELECT_PROFILE: &str = "SELECT id, display_name, aliases_json, emails_json, timezone,
                                     created_at, updated_at
                                FROM profile
                               LIMIT 1";

/// Current UTC time in the store's timestamp format.
fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Parses a JSON string array, dropping non-string entries.
///
/// The column is `CHECK (json_valid(...))`, so a parse failure only happens for
/// a hand-edited database; the read degrades to an empty list instead of
/// failing the whole profile.
fn parse_list(json: &str) -> Vec<String> {
    let Ok(serde_json::Value::Array(items)) = serde_json::from_str(json) else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter_map(|item| item.as_str().map(str::to_owned))
        .collect()
}

/// Trims entries and drops the blanks; the API contract treats a falsy entry as
/// absent.
fn clean_list(values: &[String]) -> Vec<String> {
    values
        .iter()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect()
}

fn to_json_array(values: &[String]) -> String {
    serde_json::Value::from(values.to_vec()).to_string()
}

fn from_row(row: &Row<'_>) -> Result<UserProfile> {
    Ok(UserProfile {
        id: row.get("id")?,
        display_name: row.get("display_name")?,
        aliases: parse_list(&row.get::<_, String>("aliases_json")?),
        emails: parse_list(&row.get::<_, String>("emails_json")?),
        timezone: row.get("timezone")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

/// Change-log payload; the profile carries no secrets, so the whole row is safe.
fn payload(profile: &UserProfile) -> String {
    serde_json::json!({
        "id": &profile.id,
        "displayName": &profile.display_name,
        "aliases": &profile.aliases,
        "emails": &profile.emails,
        "timezone": &profile.timezone,
        "createdAt": &profile.created_at,
        "updatedAt": &profile.updated_at,
    })
    .to_string()
}

/// Reads the single profile, or `None` before first-run onboarding saved one.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the row cannot be read.
pub fn get(conn: &Connection) -> Result<Option<UserProfile>> {
    let mut statement = conn.prepare(SELECT_PROFILE)?;
    let mut rows = statement.query([])?;
    match rows.next()? {
        Some(row) => Ok(Some(from_row(row)?)),
        None => Ok(None),
    }
}

/// Whether a profile row exists (`GET /api/health` reports it as `hasProfile`).
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the table cannot be read.
pub fn exists(conn: &Connection) -> Result<bool> {
    let present: i64 = conn.query_row("SELECT EXISTS (SELECT 1 FROM profile)", [], |row| {
        row.get(0)
    })?;
    Ok(present == 1)
}

/// Creates the profile on the first save and updates it in place afterwards.
///
/// `displayName` is trimmed and must not be blank; `timezone` falls back to
/// [`DEFAULT_TIMEZONE`] when empty, matching API §3.2. `aliases`/`emails`
/// entries are trimmed and blank entries dropped.
///
/// # Errors
///
/// Returns [`StoreError::Data`] for a blank display name, and
/// [`StoreError::Sqlite`] when the write fails.
pub fn upsert(conn: &Connection, input: &UpsertProfileInput) -> Result<UserProfile> {
    let display_name = input.display_name.trim();
    if display_name.is_empty() {
        return Err(StoreError::Data(
            "profile display name must not be empty".to_owned(),
        ));
    }
    let timezone = input.timezone.trim();
    let timezone = if timezone.is_empty() {
        DEFAULT_TIMEZONE
    } else {
        timezone
    };
    let aliases = clean_list(&input.aliases);
    let emails = clean_list(&input.emails);
    let aliases_json = to_json_array(&aliases);
    let emails_json = to_json_array(&emails);
    let now = now_iso();

    let profile = match get(conn)? {
        Some(current) => {
            let profile = UserProfile {
                id: current.id,
                display_name: display_name.to_owned(),
                aliases,
                emails,
                timezone: timezone.to_owned(),
                created_at: current.created_at,
                updated_at: now,
            };
            conn.execute(
                "UPDATE profile
                    SET display_name = ?1, aliases_json = ?2, emails_json = ?3,
                        timezone = ?4, updated_at = ?5
                  WHERE id = ?6",
                params![
                    &profile.display_name,
                    aliases_json,
                    emails_json,
                    &profile.timezone,
                    &profile.updated_at,
                    &profile.id
                ],
            )?;
            change_log::append(conn, ENTITY, &profile.id, Op::Update, &payload(&profile))?;
            profile
        }
        None => {
            let profile = UserProfile {
                id: Uuid::new_v4().to_string(),
                display_name: display_name.to_owned(),
                aliases,
                emails,
                timezone: timezone.to_owned(),
                created_at: now.clone(),
                updated_at: now,
            };
            conn.execute(
                "INSERT INTO profile
                        (id, display_name, aliases_json, emails_json, timezone, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
                params![
                    &profile.id,
                    &profile.display_name,
                    aliases_json,
                    emails_json,
                    &profile.timezone,
                    &profile.created_at
                ],
            )?;
            change_log::append(conn, ENTITY, &profile.id, Op::Insert, &payload(&profile))?;
            profile
        }
    };

    Ok(profile)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::change_log::Entry;
    use crate::db::Db;

    fn store() -> Db {
        Db::open_in_memory().expect("in-memory store")
    }

    fn input(name: &str) -> UpsertProfileInput {
        UpsertProfileInput {
            display_name: name.to_owned(),
            aliases: vec!["张三".to_owned(), "   ".to_owned(), "San Zhang".to_owned()],
            emails: vec!["me@example.com".to_owned(), String::new()],
            timezone: String::new(),
        }
    }

    fn log(db: &Db) -> Vec<Entry> {
        db.read(|conn| change_log::entries_since(conn, 0, 100))
            .expect("change log")
    }

    #[test]
    fn a_missing_profile_reads_as_none() {
        let db = store();
        assert_eq!(db.read(get).expect("read"), None);
        assert!(!db.read(exists).expect("exists"));
    }

    #[test]
    fn upsert_creates_then_updates_the_same_row() {
        let db = store();
        let created = db
            .transaction(|tx| upsert(tx, &input("张三")))
            .expect("create");
        assert_eq!(created.aliases, ["张三", "San Zhang"]);
        assert_eq!(created.emails, ["me@example.com"]);
        assert_eq!(
            created.timezone, DEFAULT_TIMEZONE,
            "an empty zone falls back to the contract default"
        );
        assert_eq!(created.created_at, created.updated_at);

        let updated = db
            .transaction(|tx| upsert(tx, &input("  张 三  ")))
            .expect("update");
        assert_eq!(updated.id, created.id, "the single profile keeps its id");
        assert_eq!(updated.display_name, "张 三", "the name is trimmed");
        assert_eq!(updated.created_at, created.created_at);

        let rows: i64 = db
            .read(|conn| Ok(conn.query_row("SELECT COUNT(*) FROM profile", [], |row| row.get(0))?))
            .expect("count");
        assert_eq!(rows, 1);

        let entries = log(&db);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].entity, "profile");
        assert_eq!(entries[0].op, Op::Insert);
        assert_eq!(entries[1].op, Op::Update);
        assert_eq!(entries[1].entity_id, created.id);
        assert!(entries[1].payload.contains("\"displayName\":\"张 三\""));
        assert!(db.read(exists).expect("exists"));
    }

    #[test]
    fn a_blank_display_name_is_rejected_without_writing() {
        let db = store();
        let mut blank = input("");
        blank.display_name = "   ".to_owned();

        let error = db
            .transaction(|tx| upsert(tx, &blank))
            .expect_err("blank display name");
        assert!(matches!(error, StoreError::Data(_)), "unexpected: {error}");
        assert!(!db.read(exists).expect("exists"), "no row was inserted");
        assert!(log(&db).is_empty(), "no change-log row was written");
    }
}
