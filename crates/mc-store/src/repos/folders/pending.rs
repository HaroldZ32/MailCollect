use rusqlite::OptionalExtension as _;
use serde::{Deserialize, Serialize};

use super::{
    CatalogFolder, Connection, FolderRecord, PathChange, Result, StoreError, apply_rename,
    remove_empty, upsert_catalog,
};

/// Internal recovery metadata, persisted before issuing the single native write.
/// It does not change local folder entities or their change log.
#[derive(Serialize, Deserialize)]
pub enum FolderIntent {
    Create {
        path: String,
    },
    Rename {
        changes: Vec<PathChange>,
        paths: Vec<(String, String)>,
    },
    Delete {
        id: String,
        path: String,
    },
}

pub fn begin(conn: &Connection, account: &str, intent: &FolderIntent) -> Result<()> {
    let json =
        serde_json::to_string(intent).map_err(|error| StoreError::Data(error.to_string()))?;
    conn.execute(
        "INSERT INTO folder_write_intents(account_id,operation_json) VALUES(?1,?2)",
        [account, &json],
    )?;
    Ok(())
}

pub fn pending(conn: &Connection, account: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM folder_write_intents WHERE account_id=?1)",
        [account],
        |row| row.get(0),
    )?)
}

pub fn clear(conn: &Connection, account: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM folder_write_intents WHERE account_id=?1",
        [account],
    )?;
    Ok(())
}

/// Reconcile a freshly fetched provider catalog without retrying a native write.
/// Apply the observed local state and consume the intent in the same transaction.
pub fn reconcile_catalog(
    conn: &Connection,
    account: &str,
    entries: &[CatalogFolder],
) -> Result<Vec<FolderRecord>> {
    let json: Option<String> = conn
        .query_row(
            "SELECT operation_json FROM folder_write_intents WHERE account_id=?1",
            [account],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(json) = json {
        let intent =
            serde_json::from_str(&json).map_err(|error| StoreError::Data(error.to_string()))?;
        let contains = |path: &str| entries.iter().any(|entry| entry.folder.path == path);
        match intent {
            // Create changes only the provider catalog. Its matching row is upserted below.
            FolderIntent::Create { .. } => {}
            FolderIntent::Delete { id, path } => {
                if !contains(&path) {
                    remove_empty(conn, &id)?;
                }
            }
            FolderIntent::Rename { changes, paths } => {
                let applied = paths
                    .iter()
                    .all(|(before, after)| !contains(before) && contains(after));
                let unchanged = paths
                    .iter()
                    .all(|(before, after)| contains(before) && !contains(after));
                if applied {
                    apply_rename(conn, account, &changes)?;
                } else if !unchanged {
                    return Err(StoreError::Conflict(
                        "provider folder changes not yet confirmed".into(),
                    ));
                }
            }
        }
        clear(conn, account)?;
    }
    upsert_catalog(conn, entries)
}
