//! Validated themes and effective selection across legacy settings writes.

use mc_shared::themes::{DEFAULT_ID, ThemeManifest, ThemeSummary, ThemeView, ThemesResponse};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::json;

use crate::{
    change_log::{self, Op},
    db::{Result, StoreError},
    repos::settings,
};

const TABLE: &str = "themes";
const SETTING: &str = "themeId";

fn decode(manifest: &str) -> Result<ThemeManifest> {
    ThemeManifest::parse_import(manifest.as_bytes())
        .map_err(|_| StoreError::Data("已保存的主题清单损坏".into()))
}

fn configured_id(conn: &Connection) -> Result<Option<String>> {
    Ok(settings::get(conn, SETTING)?.and_then(|value| value.as_str().map(str::to_owned)))
}

fn exists(conn: &Connection, id: &str) -> Result<bool> {
    if id == DEFAULT_ID {
        return Ok(true);
    }
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM themes WHERE id = ?1)",
        [id],
        |row| row.get(0),
    )?)
}

pub fn effective_id(conn: &Connection) -> Result<String> {
    let active: Option<String> = conn
        .query_row(
            "SELECT id FROM themes WHERE id = ?1 AND awaiting_selection = 0",
            [configured_id(conn)?],
            |row| row.get(0),
        )
        .optional()?;
    Ok(active.unwrap_or_else(|| DEFAULT_ID.into()))
}

pub fn get(conn: &Connection, id: &str) -> Result<ThemeView> {
    if id == DEFAULT_ID {
        return Ok(ThemeView {
            manifest: ThemeManifest::builtin(),
            built_in: true,
        });
    }
    let manifest: Option<String> = conn
        .query_row("SELECT manifest FROM themes WHERE id = ?1", [id], |row| {
            row.get(0)
        })
        .optional()?;
    let manifest = manifest.ok_or_else(|| StoreError::NotFound("主题不存在".into()))?;
    Ok(ThemeView {
        manifest: decode(&manifest)?,
        built_in: false,
    })
}

pub fn for_each_custom(
    conn: &Connection,
    mut visit: impl FnMut(ThemeManifest) -> Result<()>,
) -> Result<()> {
    let mut query = conn.prepare("SELECT manifest FROM themes ORDER BY id")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let encoded: String = row.get(0)?;
        visit(decode(&encoded)?)?;
    }
    Ok(())
}

pub fn custom_manifests(conn: &Connection) -> Result<Vec<ThemeManifest>> {
    let mut query = conn.prepare("SELECT manifest FROM themes ORDER BY id")?;
    let mut rows = query.query([])?;
    let mut manifests = Vec::new();
    while let Some(row) = rows.next()? {
        let encoded: String = row.get(0)?;
        manifests.push(decode(&encoded)?);
    }
    Ok(manifests)
}

pub fn list(conn: &Connection) -> Result<ThemesResponse> {
    let builtin = ThemeManifest::builtin();
    let mut items = vec![ThemeSummary {
        id: builtin.id,
        name: builtin.name,
        built_in: true,
    }];
    items.extend(
        custom_manifests(conn)?
            .into_iter()
            .map(|manifest| ThemeSummary {
                id: manifest.id,
                name: manifest.name,
                built_in: false,
            }),
    );
    Ok(ThemesResponse {
        items,
        active_id: effective_id(conn)?,
    })
}

/// Writes the theme and its audit entry. The caller owns the transaction.
pub fn install(conn: &Connection, manifest: &ThemeManifest) -> Result<()> {
    manifest
        .validate_import()
        .map_err(|message| StoreError::Data(message.into()))?;
    let encoded =
        serde_json::to_string(manifest).map_err(|_| StoreError::Data("无法保存主题清单".into()))?;
    // A historical unknown preference still needs explicit confirmation after import.
    let awaiting_selection = configured_id(conn)?.as_deref() == Some(manifest.id.as_str());
    let count = conn.execute(
        "INSERT INTO themes(id, manifest, awaiting_selection) VALUES (?1, ?2, ?3)
         ON CONFLICT(id) DO NOTHING",
        params![manifest.id, encoded, awaiting_selection],
    )?;
    if count == 0 {
        return Err(StoreError::Conflict("主题 ID 已存在".into()));
    }
    change_log::append(
        conn,
        TABLE,
        &manifest.id,
        Op::Insert,
        &json!({"id": manifest.id, "name": manifest.name}).to_string(),
    )?;
    Ok(())
}

pub fn activate(conn: &Connection, id: &str) -> Result<bool> {
    if !exists(conn, id)? {
        return Err(StoreError::NotFound("主题不存在".into()));
    }
    let prior = effective_id(conn)?;
    let confirmed = confirm_selection(conn, id)?;
    if confirmed || configured_id(conn)?.as_deref() != Some(id) {
        settings::set(conn, SETTING, &json!(id))?;
    }
    Ok(prior != id)
}

pub fn confirm_selection(conn: &Connection, id: &str) -> Result<bool> {
    let updated = conn.execute(
        "UPDATE themes SET awaiting_selection = 0 WHERE id = ?1 AND awaiting_selection = 1",
        [id],
    )?;
    Ok(updated != 0)
}

pub fn delete(conn: &Connection, id: &str) -> Result<String> {
    if id == DEFAULT_ID {
        return Err(StoreError::Conflict("内建主题不能删除".into()));
    }
    let prior = effective_id(conn)?;
    if conn.execute("DELETE FROM themes WHERE id = ?1", [id])? == 0 {
        return Err(StoreError::NotFound("主题不存在".into()));
    }
    change_log::append(conn, TABLE, id, Op::Delete, &json!({"id":id}).to_string())?;
    if prior == id {
        settings::set(conn, SETTING, &json!(DEFAULT_ID))?;
    }
    effective_id(conn)
}
