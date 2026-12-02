use mc_shared::api::m2_folders::{FolderPreferences, FolderView};

use super::*;

/// A catalog row with native hierarchy metadata supplied by the adapter.
pub struct CatalogFolder {
    pub folder: Folder,
    pub name: String,
    pub parent_path: Option<String>,
    pub delimiter: Option<String>,
}

impl FolderRecord {
    /// The M2 search default excludes special trash and junk folders.
    #[must_use]
    pub fn effective_search_enabled(&self) -> bool {
        self.search_override
            .unwrap_or(!matches!(self.role, FolderRole::Trash | FolderRole::Junk))
    }

    #[must_use]
    pub fn to_view(&self) -> FolderView {
        FolderView {
            id: self.id.clone(),
            account_id: self.account_id.clone(),
            path: self.path.clone(),
            name: self.name.clone(),
            parent_id: self.parent_id.clone(),
            role: self.role,
            unread: self.unread,
            favorite: self.is_favorite,
            threaded: self.threaded,
            search_enabled: self.effective_search_enabled(),
        }
    }
}

pub fn by_id(conn: &Connection, id: &str) -> Result<Option<FolderRecord>> {
    let mut statement = conn.prepare(&format!("SELECT {COLUMNS} FROM folders WHERE id = ?1"))?;
    let mut rows = statement.query([id])?;
    rows.next()?.map(from_row).transpose()
}

/// Upsert metadata in two passes because a child can precede its parent in a catalog.
pub fn upsert_catalog(conn: &Connection, entries: &[CatalogFolder]) -> Result<Vec<FolderRecord>> {
    let mut records = entries
        .iter()
        .map(|entry| upsert(conn, &entry.folder))
        .collect::<Result<Vec<_>>>()?;
    let keys: BTreeMap<_, _> = records
        .iter()
        .map(|row| ((row.account_id.clone(), row.path.clone()), row.id.clone()))
        .collect();
    for (record, entry) in records.iter_mut().zip(entries) {
        let parent_id = entry
            .parent_path
            .as_ref()
            .filter(|path| *path != &record.path)
            .and_then(|path| {
                keys.get(&(record.account_id.clone(), path.clone()))
                    .cloned()
            });
        if record.name == entry.name
            && record.parent_id == parent_id
            && record.hierarchy_delimiter == entry.delimiter
        {
            continue;
        }
        record.name.clone_from(&entry.name);
        record.parent_id = parent_id;
        record.hierarchy_delimiter.clone_from(&entry.delimiter);
        record.updated_at = now_iso();
        conn.execute(
            "UPDATE folders SET name=?1,parent_id=?2,hierarchy_delimiter=?3,updated_at=?4 WHERE id=?5",
            params![record.name, record.parent_id, record.hierarchy_delimiter, record.updated_at, record.id],
        )?;
        log_update(conn, record)?;
    }
    Ok(records)
}

pub fn set_preferences(
    conn: &Connection,
    id: &str,
    patch: &FolderPreferences,
) -> Result<FolderRecord> {
    let mut row = by_id(conn, id)?.ok_or_else(|| StoreError::NotFound("folder".into()))?;
    let favorite = patch.favorite.unwrap_or(row.is_favorite);
    let threaded = patch.threaded.unwrap_or(row.threaded);
    let search_override = patch.search_enabled.or(row.search_override);
    if (favorite, threaded, search_override) == (row.is_favorite, row.threaded, row.search_override)
    {
        return Ok(row);
    }
    row.is_favorite = favorite;
    row.threaded = threaded;
    row.search_override = search_override;
    row.search_enabled = patch.search_enabled.unwrap_or(row.search_enabled);
    row.updated_at = now_iso();
    conn.execute(
        "UPDATE folders SET is_favorite=?1,threaded=?2,search_override=?3,search_enabled=?4,updated_at=?5 WHERE id=?6",
        params![favorite, threaded, search_override, row.search_enabled, row.updated_at, id],
    )?;
    log_update(conn, &row)?;
    Ok(row)
}

/// A confirmed native path update. `id` does not change across the write.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct PathChange {
    pub id: String,
    pub old_path: String,
    pub path: String,
    pub name: String,
    pub parent_id: Option<String>,
}

pub fn apply_rename(conn: &Connection, account_id: &str, changes: &[PathChange]) -> Result<()> {
    let now = now_iso();
    for change in changes {
        let updated = conn.execute(
            "UPDATE folders SET path=?1,name=?2,parent_id=?3,uidvalidity=NULL,last_sync_at=NULL,updated_at=?4
             WHERE id=?5 AND account_id=?6 AND path=?7",
            params![change.path, change.name, change.parent_id, now, change.id, account_id, change.old_path],
        )?;
        if updated != 1 {
            return Err(StoreError::Conflict(
                "folder changed during provider operation".to_owned(),
            ));
        }
        delete_cursor(conn, account_id, &change.old_path)?;
        delete_cursor(conn, account_id, &change.path)?;
        invalidate_imap_references(conn, &change.id, &now)?;
        let folder =
            by_id(conn, &change.id)?.ok_or_else(|| StoreError::NotFound("folder".into()))?;
        log_update(conn, &folder)?;
    }
    Ok(())
}

pub fn is_empty(conn: &Connection, id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM folders WHERE parent_id=?1)
                AND NOT EXISTS(SELECT 1 FROM messages WHERE folder_id=?1)",
        [id],
        |row| row.get(0),
    )?)
}

pub fn remove_empty(conn: &Connection, id: &str) -> Result<()> {
    let folder = by_id(conn, id)?.ok_or_else(|| StoreError::NotFound("folder".into()))?;
    if !is_empty(conn, id)? {
        return Err(StoreError::Conflict("folder is not empty".to_owned()));
    }
    delete_cursor(conn, &folder.account_id, &folder.path)?;
    conn.execute("DELETE FROM folders WHERE id=?1", [id])?;
    change_log::append(conn, ENTITY, id, Op::Delete, &record_payload(&folder))?;
    Ok(())
}

fn log_update(conn: &Connection, folder: &FolderRecord) -> Result<()> {
    let payload = serde_json::to_string(&folder.to_view())
        .map_err(|error| StoreError::Data(error.to_string()))?;
    change_log::append(conn, ENTITY, &folder.id, Op::Update, &payload)?;
    Ok(())
}

fn delete_cursor(conn: &Connection, account_id: &str, path: &str) -> Result<()> {
    if conn.execute(
        "DELETE FROM sync_cursors WHERE account_id=?1 AND resource=?2",
        params![account_id, path],
    )? > 0
    {
        change_log::append(
            conn,
            "sync_cursors",
            &format!("{account_id}:{path}"),
            Op::Delete,
            &serde_json::json!({"accountId":account_id,"resource":path}).to_string(),
        )?;
    }
    Ok(())
}

fn invalidate_imap_references(conn: &Connection, folder_id: &str, now: &str) -> Result<()> {
    let mut statement = conn.prepare(
        "SELECT id FROM messages WHERE folder_id=?1 AND remote_key LIKE 'imap:%' AND remote_key NOT LIKE 'imap:unresolved:%'",
    )?;
    let ids = statement
        .query_map([folder_id], |row| row.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for id in ids {
        let key = format!("imap:unresolved:{id}");
        conn.execute(
            "UPDATE messages SET remote_key=?1,uid=NULL,uidvalidity=NULL,
            provider_ref_json='{\"kind\":\"unresolved\"}',updated_at=?2 WHERE id=?3",
            params![key, now, id],
        )?;
        change_log::append(
            conn,
            "messages",
            &id,
            Op::Update,
            &serde_json::json!({"id":id,"folderId":folder_id,"locator":"unresolved"}).to_string(),
        )?;
    }
    Ok(())
}
