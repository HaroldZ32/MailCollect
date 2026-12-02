//! Application settings repository.
//!
//! The store keeps one `settings` row per key, with a JSON value (`CHECK
//! (json_valid(...))`). Two faces sit on top of that table:
//!
//! * the typed application preferences of API §3.4 ([`load`] / [`update`]),
//!   which fill every default, accept a partial patch, validate each key and
//!   reject `schemaVersion` (a read-only output field);
//! * the persisted onboarding state of API §3.3 ([`get_onboarding`] /
//!   [`update_onboarding`]), stored under [`ONBOARDING_KEY`];
//! * a generic JSON key/value seam ([`get`] / [`set`] / [`all`]) that other
//!   store lanes use for their own persisted configuration.
//!
//! Every write appends one `change_log` row with `entity = "settings"` and the
//! settings key as `entity_id`. Functions take `&Connection`; a write MUST run
//! inside [`Db::transaction`](crate::db::Db::transaction).

use jiff::Timestamp;
use std::collections::BTreeMap;

use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};

use mc_shared::api::UpdateOnboardingInput;
use mc_shared::domain::InitState;

use crate::change_log::{self, Op};
use crate::db::{Result, StoreError};

/// Change-log entity name for settings rows.
const ENTITY: &str = "settings";

/// Settings key holding the onboarding wizard state (`GET/PUT /api/onboarding`).
pub const ONBOARDING_KEY: &str = "onboarding";

/// The mutable application preferences, in API §3.4 order. `schemaVersion` is
/// not listed: it is a constant output field and never persisted.
pub const KEYS: [&str; 5] = [
    "themeId",
    "notificationsEnabled",
    "notificationSound",
    "remoteContentDefault",
    "htmlComposeDefault",
];

/// The only accepted values of `remoteContentDefault` (§3.4).
pub const REMOTE_CONTENT_MODES: [&str; 2] = ["block", "allow"];

/// Current UTC time in the store's timestamp format.
fn now_iso() -> String {
    format!("{:.3}", Timestamp::now())
}

/// The server default for a known preference key (§3.4).
fn default_for(key: &str) -> Value {
    match key {
        "themeId" => Value::from("default"),
        "notificationsEnabled" | "notificationSound" => Value::Bool(true),
        "remoteContentDefault" => Value::from("block"),
        "htmlComposeDefault" => Value::Bool(false),
        // `KEYS` is the only caller; an unmapped key would be a programming
        // error, and `null` keeps the response object complete either way.
        _ => Value::Null,
    }
}

/// Enforces the type/enum contract of one known preference key.
fn validate(key: &str, value: &Value) -> Result<()> {
    match key {
        "themeId" => match value.as_str() {
            Some(theme) if !theme.trim().is_empty() => Ok(()),
            _ => Err(StoreError::Data(
                "themeId must be a non-empty string".to_owned(),
            )),
        },
        "notificationsEnabled" | "notificationSound" | "htmlComposeDefault" => {
            if value.is_boolean() {
                Ok(())
            } else {
                Err(StoreError::Data(format!("{key} must be a boolean")))
            }
        }
        "remoteContentDefault" => match value.as_str() {
            Some(mode) if REMOTE_CONTENT_MODES.contains(&mode) => Ok(()),
            _ => Err(StoreError::Data(
                "remoteContentDefault must be \"block\" or \"allow\"".to_owned(),
            )),
        },
        _ => Err(StoreError::Data(format!("unknown settings key: {key}"))),
    }
}

fn parse_row(key: &str, value_json: String) -> Result<Value> {
    serde_json::from_str(&value_json)
        .map_err(|error| StoreError::Data(format!("settings.{key} is not valid JSON: {error}")))
}

/// Reads one stored JSON value.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the row cannot be read and
/// [`StoreError::Data`] when the stored text is not valid JSON.
pub fn get(conn: &Connection, key: &str) -> Result<Option<Value>> {
    let mut statement = conn.prepare("SELECT value_json FROM settings WHERE key = ?1")?;
    let mut rows = statement.query([key])?;
    match rows.next()? {
        Some(row) => Ok(Some(parse_row(key, row.get(0)?)?)),
        None => Ok(None),
    }
}

/// Every persisted settings row as a parsed JSON map (other lanes' keys
/// included), ordered by key.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when rows cannot be read and
/// [`StoreError::Data`] for a stored value that is not valid JSON.
pub fn all(conn: &Connection) -> Result<BTreeMap<String, Value>> {
    let mut statement = conn.prepare("SELECT key, value_json FROM settings ORDER BY key ASC")?;
    let mut rows = statement.query([])?;
    let mut values = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let key: String = row.get(0)?;
        let value = parse_row(&key, row.get(1)?)?;
        values.insert(key, value);
    }
    Ok(values)
}

/// Writes one settings key unconditionally and appends its change-log row.
fn write_row(conn: &Connection, key: &str, value: &Value) -> Result<()> {
    set_with_summary(conn, key, value, value)
}

/// Stores a setting whose change feed only needs a public summary.
///
/// # Errors
/// Returns a store error if either the setting or its audit row cannot be written.
pub fn set_with_summary(
    conn: &Connection,
    key: &str,
    value: &Value,
    summary: &Value,
) -> Result<()> {
    let existed: i64 = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM settings WHERE key = ?1)",
        [key],
        |row| row.get(0),
    )?;
    let text = value.to_string();
    conn.execute(
        "INSERT INTO settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE
            SET value_json = excluded.value_json, updated_at = excluded.updated_at",
        params![key, &text, now_iso()],
    )?;
    let op = if existed == 1 { Op::Update } else { Op::Insert };
    change_log::append(conn, ENTITY, key, op, &summary.to_string())?;
    Ok(())
}

/// Stores one JSON value under an arbitrary key (last write wins) and appends
/// its change-log row.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the write fails.
pub fn set(conn: &Connection, key: &str, value: &Value) -> Result<()> {
    write_row(conn, key, value)
}

/// Reads the complete preferences object exactly as `GET /api/settings`
/// returns it: `schemaVersion`, then every known key with its default filled
/// in when the user never changed it.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the table cannot be read and
/// [`StoreError::Data`] for a stored value that is not valid JSON.
pub fn load(conn: &Connection) -> Result<Map<String, Value>> {
    let mut settings = Map::new();
    settings.insert("schemaVersion".to_owned(), json!(1));
    for key in KEYS {
        let value = match get(conn, key)? {
            Some(stored) => stored,
            None => default_for(key),
        };
        settings.insert(key.to_owned(), value);
    }
    Ok(settings)
}

/// Applies a partial preferences patch and returns the merged object.
///
/// Every key is validated before anything is written, so an invalid patch
/// leaves the table untouched. Unknown keys and `schemaVersion` are rejected;
/// a known key whose value already matches is not rewritten and appends no
/// change row (last-write-wins).
///
/// # Errors
///
/// Returns [`StoreError::Data`] for an unknown key, a bad type/enum or a
/// `schemaVersion` write, and [`StoreError::Sqlite`] when a write fails.
pub fn update(conn: &Connection, patch: &Map<String, Value>) -> Result<Map<String, Value>> {
    if patch.contains_key("schemaVersion") {
        return Err(StoreError::Data("schemaVersion is read-only".to_owned()));
    }
    for (key, value) in patch {
        validate(key, value)?;
    }
    for (key, value) in patch {
        if get(conn, key)?.as_ref() == Some(value) {
            continue;
        }
        write_row(conn, key, value)?;
    }
    load(conn)
}

/// Reads the persisted onboarding state; a never-touched store reads as
/// `{completed:false, skipped:false}` (§3.3).
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the row cannot be read and
/// [`StoreError::Data`] when the stored text is not valid JSON.
pub fn get_onboarding(conn: &Connection) -> Result<InitState> {
    let Some(value) = get(conn, ONBOARDING_KEY)? else {
        return Ok(InitState {
            completed: false,
            skipped: false,
        });
    };
    Ok(InitState {
        completed: value
            .get("completed")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        skipped: value
            .get("skipped")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

/// Applies the partial onboarding update of `PUT /api/onboarding` and returns
/// the merged state.
///
/// Seeding the two seed rules on the first completion is the rules lane's
/// side effect (API §3.3); this repository only persists the flag and never
/// replays a seeding decision.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] when the read or write fails.
pub fn update_onboarding(conn: &Connection, patch: &UpdateOnboardingInput) -> Result<InitState> {
    let current = get_onboarding(conn)?;
    let next = InitState {
        completed: patch.completed.unwrap_or(current.completed),
        skipped: patch.skipped.unwrap_or(current.skipped),
    };
    if next != current {
        write_row(
            conn,
            ONBOARDING_KEY,
            &json!({"completed": next.completed, "skipped": next.skipped}),
        )?;
    }
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::change_log::Entry;
    use crate::db::Db;

    fn store() -> Db {
        Db::open_in_memory().expect("in-memory store")
    }

    fn patch(value: Value) -> Map<String, Value> {
        value.as_object().expect("object patch").clone()
    }

    fn log(db: &Db) -> Vec<Entry> {
        db.read(|conn| change_log::entries_since(conn, 0, 100))
            .expect("change log")
    }

    fn stored_rows(db: &Db) -> i64 {
        db.read(|conn| Ok(conn.query_row("SELECT COUNT(*) FROM settings", [], |row| row.get(0))?))
            .expect("count")
    }

    #[test]
    fn load_fills_every_default_on_an_empty_store() {
        let db = store();
        let settings = db.read(load).expect("load");

        assert_eq!(settings.len(), 6, "five preferences plus schemaVersion");
        assert_eq!(settings["schemaVersion"], json!(1));
        assert_eq!(settings["themeId"], json!("default"));
        assert_eq!(settings["notificationsEnabled"], json!(true));
        assert_eq!(settings["notificationSound"], json!(true));
        assert_eq!(settings["remoteContentDefault"], json!("block"));
        assert_eq!(settings["htmlComposeDefault"], json!(false));
        assert_eq!(stored_rows(&db), 0, "defaults are never persisted");
    }

    #[test]
    fn update_persists_only_the_keys_that_changed() {
        let db = store();
        let merged = db
            .transaction(|tx| {
                update(
                    tx,
                    &patch(json!({"themeId": "dark", "htmlComposeDefault": true})),
                )
            })
            .expect("update");

        assert_eq!(merged["themeId"], json!("dark"));
        assert_eq!(merged["htmlComposeDefault"], json!(true));
        assert_eq!(
            merged["notificationsEnabled"],
            json!(true),
            "untouched keys keep their default"
        );
        assert_eq!(stored_rows(&db), 2);
        assert_eq!(log(&db).len(), 2);
        assert!(log(&db).iter().all(|entry| entry.entity == "settings"));

        let again = db
            .transaction(|tx| {
                update(
                    tx,
                    &patch(json!({"themeId": "dark", "htmlComposeDefault": true})),
                )
            })
            .expect("same patch");
        assert_eq!(again["themeId"], json!("dark"));
        assert_eq!(log(&db).len(), 2, "a no-op update writes no change row");
    }

    #[test]
    fn an_invalid_patch_writes_nothing() {
        let db = store();
        for bad in [
            json!({"theme": "dark"}),
            json!({"schemaVersion": 2}),
            json!({"remoteContentDefault": "sometimes"}),
            json!({"notificationsEnabled": "yes"}),
            json!({"themeId": ""}),
            json!({"themeId": "dark", "bogus": 1}),
        ] {
            let error = db
                .transaction(|tx| update(tx, &patch(bad.clone())))
                .expect_err("invalid patch");
            assert!(matches!(error, StoreError::Data(_)), "{bad}: {error}");
        }
        assert_eq!(stored_rows(&db), 0, "validation precedes every write");
        assert!(log(&db).is_empty());
    }

    #[test]
    fn generic_keys_round_trip_through_the_same_table() {
        let db = store();
        let value = json!({"provider": "deepseek", "model": "deepseek-chat"});
        db.transaction(|tx| set(tx, "llm.default", &value))
            .expect("set");

        assert_eq!(
            db.read(|conn| get(conn, "llm.default")).expect("get"),
            Some(value)
        );
        let everything = db.read(all).expect("all");
        assert_eq!(everything.len(), 1);
        assert_eq!(everything["llm.default"]["model"], json!("deepseek-chat"));
        assert_eq!(log(&db)[0].entity_id, "llm.default");
    }

    #[test]
    fn onboarding_defaults_and_partial_updates_merge() {
        let db = store();
        assert_eq!(
            db.read(get_onboarding).expect("default"),
            InitState {
                completed: false,
                skipped: false
            }
        );

        let completed = db
            .transaction(|tx| {
                update_onboarding(
                    tx,
                    &UpdateOnboardingInput {
                        completed: Some(true),
                        skipped: None,
                    },
                )
            })
            .expect("complete");
        assert!(completed.completed);
        assert!(!completed.skipped, "the absent field keeps its value");

        let skipped = db
            .transaction(|tx| {
                update_onboarding(
                    tx,
                    &UpdateOnboardingInput {
                        completed: None,
                        skipped: Some(true),
                    },
                )
            })
            .expect("skip");
        assert!(skipped.completed && skipped.skipped);

        let entries = log(&db);
        assert_eq!(entries.len(), 2, "each state change is logged once");
        assert_eq!(entries[0].entity, "settings");
        assert_eq!(entries[0].entity_id, ONBOARDING_KEY);
        assert!(entries[1].payload.contains("\"completed\":true"));

        db.transaction(|tx| {
            update_onboarding(
                tx,
                &UpdateOnboardingInput {
                    completed: Some(true),
                    skipped: Some(true),
                },
            )
        })
        .expect("idempotent update");
        assert_eq!(log(&db).len(), 2, "an unchanged state writes nothing");
    }
}
