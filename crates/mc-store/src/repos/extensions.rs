//! Installed extension metadata, quarantined Wasm bytes and grant revisions.

use mc_shared::extensions::{
    Capability, CommandHook, ExtensionView, Hooks, Manifest, NamedHook, Patch,
};
use rusqlite::{Connection, Row, params};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::{
    change_log::{self, Op},
    db::{Result, StoreError},
};

pub struct Installed {
    pub view: ExtensionView,
    pub module: Vec<u8>,
    pub hash: String,
    pub revision: String,
}

#[derive(Debug, Clone, Copy)]
pub enum Refusal {
    Missing,
    Invalid,
    Conflict,
}

fn encode<T: Serialize>(value: &T) -> Result<String> {
    serde_json::to_string(value)
        .map_err(|_| StoreError::Data("extension serialization failed".into()))
}

fn decode<T: DeserializeOwned>(value: &str) -> Result<T> {
    serde_json::from_str(value).map_err(|_| StoreError::Data("invalid stored extension".into()))
}

fn view(row: &Row<'_>) -> Result<ExtensionView> {
    let manifest: String = row.get(0)?;
    let grants: String = row.get(2)?;
    Ok(ExtensionView {
        manifest: decode(&manifest)?,
        enabled: row.get(1)?,
        grants: decode(&grants)?,
    })
}

pub fn list(conn: &Connection) -> Result<Vec<ExtensionView>> {
    let mut query =
        conn.prepare("SELECT manifest_json, enabled, grants_json FROM extensions ORDER BY id")?;
    let mut rows = query.query([])?;
    let mut extensions = Vec::new();
    while let Some(row) = rows.next()? {
        extensions.push(view(row)?);
    }
    Ok(extensions)
}

pub fn get(conn: &Connection, id: &str) -> Result<Option<Installed>> {
    let mut query = conn.prepare("SELECT manifest_json, enabled, grants_json, module, module_hash, revision FROM extensions WHERE id = ?1")?;
    let mut rows = query.query([id])?;
    rows.next()?
        .map(|row| {
            Ok(Installed {
                view: view(row)?,
                module: row.get(3)?,
                hash: row.get(4)?,
                revision: row.get(5)?,
            })
        })
        .transpose()
}

pub fn current(conn: &Connection, id: &str, revision: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM extensions WHERE id = ?1 AND revision = ?2 AND enabled = 1)",
        [id, revision],
        |row| row.get(0),
    )?)
}

pub fn fingerprint(module: &[u8]) -> String {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    URL_SAFE_NO_PAD.encode(Sha256::digest(module))
}

fn log(conn: &Connection, id: &str, operation: Op) -> Result<()> {
    change_log::append(
        conn,
        "extensions",
        id,
        operation,
        &json!({"id":id}).to_string(),
    )?;
    Ok(())
}

pub fn install(
    conn: &Connection,
    manifest: Manifest,
    module: &[u8],
) -> Result<std::result::Result<ExtensionView, Refusal>> {
    let occupied: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM extensions WHERE id = ?1) OR (SELECT COUNT(*) FROM extensions) >= 32",
        [&manifest.id], |row| row.get(0),
    )?;
    if occupied {
        return Ok(Err(Refusal::Conflict));
    }
    conn.execute("INSERT INTO extensions (id, manifest_json, module, module_hash, revision) VALUES (?1,?2,?3,?4,?5)",
        params![manifest.id, encode(&manifest)?, module, fingerprint(module), uuid::Uuid::new_v4().to_string()])?;
    log(conn, &manifest.id, Op::Insert)?;
    Ok(Ok(ExtensionView {
        manifest,
        enabled: false,
        grants: Vec::new(),
    }))
}

pub fn update(
    conn: &Connection,
    id: &str,
    patch: Patch,
) -> Result<std::result::Result<(ExtensionView, bool), Refusal>> {
    let mut query =
        conn.prepare("SELECT manifest_json, enabled, grants_json FROM extensions WHERE id = ?1")?;
    let mut rows = query.query([id])?;
    let Some(row) = rows.next()? else {
        return Ok(Err(Refusal::Missing));
    };
    let previous = view(row)?;
    drop(rows);
    drop(query);
    if patch.enabled.is_none() && patch.grants.is_none() {
        return Ok(Err(Refusal::Invalid));
    }
    let mut next = previous.clone();
    if let Some(mut grants) = patch.grants {
        grants.sort_unstable();
        if grants.windows(2).any(|pair| pair[0] == pair[1])
            || grants
                .iter()
                .any(|grant| !next.manifest.permissions.contains(grant))
        {
            return Ok(Err(Refusal::Invalid));
        }
        next.grants = grants;
    }
    if patch.enabled == Some(true) && !next.can_enable() {
        return Ok(Err(Refusal::Conflict));
    }
    next.enabled = patch.enabled.unwrap_or(previous.enabled) && next.can_enable();
    if next == previous {
        return Ok(Ok((next, false)));
    }
    conn.execute(
        "UPDATE extensions SET enabled=?2, grants_json=?3, revision=?4 WHERE id=?1",
        params![
            id,
            next.enabled,
            encode(&next.grants)?,
            uuid::Uuid::new_v4().to_string()
        ],
    )?;
    log(conn, id, Op::Update)?;
    Ok(Ok((next, true)))
}

pub fn delete(conn: &Connection, id: &str) -> Result<bool> {
    if conn.execute("DELETE FROM extensions WHERE id = ?1", [id])? == 0 {
        return Ok(false);
    }
    log(conn, id, Op::Delete)?;
    Ok(true)
}

pub fn hooks(conn: &Connection) -> Result<Hooks> {
    let mut hooks = Hooks::default();
    for extension in list(conn)?.into_iter().filter(ExtensionView::ready) {
        let manifest = extension.manifest;
        hooks
            .commands
            .extend(manifest.commands.into_iter().map(|entry| CommandHook {
                extension_id: manifest.id.clone(),
                id: entry.id,
                label: entry.label,
                placement: entry.placement,
            }));
        for (capability, entries) in [
            (Capability::Column, manifest.columns),
            (Capability::Transform, manifest.transforms),
        ] {
            let destination = match capability {
                Capability::Column => &mut hooks.columns,
                Capability::Transform => &mut hooks.transforms,
                Capability::Command => continue,
            };
            destination.extend(entries.into_iter().map(|entry| NamedHook {
                extension_id: manifest.id.clone(),
                id: entry.id,
                label: entry.label,
            }));
        }
    }
    Ok(hooks)
}
