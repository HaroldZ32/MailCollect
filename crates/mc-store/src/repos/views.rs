//! Local folder projections; selecting a view never mutates folder membership.

mod pages;

use std::collections::BTreeMap;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use mc_shared::api::m2_views::{FolderRef, ThreadView, ViewFolder, ViewKind, ViewMode};
use mc_shared::domain::FolderRole;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{
    accounts,
    folders::{self, FolderRecord},
    settings,
    threads::ThreadRecord,
};
use crate::db::{Result, StoreError};

pub use pages::{ViewQuery, matching_ids, page, thread_members};

const RECENT_KEY: &str = "m2.views.recent";
const RECENT_LIMIT: usize = 50;

#[derive(Serialize, Deserialize)]
struct UnifiedId {
    role: FolderRole,
    account_id: Option<String>,
}

#[must_use]
pub fn thread_view(record: ThreadRecord) -> ThreadView {
    ThreadView {
        id: record.id,
        account_id: record.account_id,
        subject: record.subject,
        ignored: record.ignored,
    }
}

fn folder_ref(folder: &FolderRecord) -> FolderRef {
    FolderRef {
        id: folder.id.clone(),
        account_id: folder.account_id.clone(),
        path: folder.path.clone(),
        name: folder.name.clone(),
        parent_id: folder.parent_id.clone(),
    }
}

fn real(folder: FolderRecord) -> ViewFolder {
    ViewFolder {
        id: folder.id.clone(),
        label: folder.name.clone(),
        kind: ViewKind::Folder,
        role: Some(folder.role),
        folders: vec![folder_ref(&folder)],
        unread: folder.unread,
    }
}

const fn role_label(role: FolderRole) -> &'static str {
    match role {
        FolderRole::Inbox => "收件箱",
        FolderRole::Sent => "已发送",
        FolderRole::Drafts => "草稿",
        FolderRole::Trash => "已删除",
        FolderRole::Archive => "归档",
        FolderRole::Junk => "垃圾邮件",
        FolderRole::Other => "其它文件夹",
    }
}

fn unified_id(role: FolderRole, account_id: Option<&str>) -> String {
    let scope = UnifiedId {
        role,
        account_id: account_id.map(str::to_owned),
    };
    format!(
        "unified:{}",
        URL_SAFE_NO_PAD.encode(json!(scope).to_string())
    )
}

fn folders_in_scope(conn: &Connection, account_id: Option<&str>) -> Result<Vec<FolderRecord>> {
    if let Some(account_id) = account_id {
        return folders::list_records(conn, account_id);
    }
    let mut records = Vec::new();
    for account in accounts::list(conn)? {
        records.extend(folders::list_records(conn, &account.account.id)?);
    }
    Ok(records)
}

fn recent(conn: &Connection) -> Result<Vec<String>> {
    settings::get(conn, RECENT_KEY)?.map_or_else(
        || Ok(Vec::new()),
        |value| {
            serde_json::from_value(value)
                .map_err(|_| StoreError::Data("invalid recent folders".to_owned()))
        },
    )
}

/// Records a real folder opening. Reopening the first entry is a no-op.
///
/// # Errors
/// Returns an error when the folder or setting cannot be read or updated.
pub fn record_recent(conn: &Connection, id: &str) -> Result<bool> {
    if folders::by_id(conn, id)?.is_none() {
        return Ok(false);
    }
    let mut ids = recent(conn)?;
    if ids.first().is_some_and(|first| first == id) {
        return Ok(true);
    }
    ids.retain(|value| value != id);
    ids.insert(0, id.to_owned());
    ids.truncate(RECENT_LIMIT);
    settings::set(conn, RECENT_KEY, &json!(ids))?;
    Ok(true)
}

/// Lists virtual or physical folders for the requested presentation.
///
/// # Errors
/// Returns an error when folder or preference data is unavailable.
pub fn list(
    conn: &Connection,
    mode: ViewMode,
    account_id: Option<&str>,
) -> Result<Vec<ViewFolder>> {
    let records = folders_in_scope(conn, account_id)?;
    if mode == ViewMode::Recent {
        let mut by_id: BTreeMap<_, _> = records
            .into_iter()
            .map(|folder| (folder.id.clone(), folder))
            .collect();
        return Ok(recent(conn)?
            .iter()
            .filter_map(|id| by_id.remove(id))
            .map(real)
            .collect());
    }
    if mode == ViewMode::Unified {
        let mut items = Vec::new();
        for role in [
            FolderRole::Inbox,
            FolderRole::Sent,
            FolderRole::Drafts,
            FolderRole::Trash,
            FolderRole::Archive,
            FolderRole::Junk,
        ] {
            let sources: Vec<_> = records
                .iter()
                .filter(|folder| folder.role == role)
                .collect();
            if !sources.is_empty() {
                let unread = sources
                    .iter()
                    .fold(0u32, |sum, folder| sum.saturating_add(folder.unread));
                items.push(ViewFolder {
                    id: unified_id(role, account_id),
                    label: role_label(role).to_owned(),
                    kind: ViewKind::Unified,
                    role: Some(role),
                    folders: sources.into_iter().map(folder_ref).collect(),
                    unread,
                });
            }
        }
        items.extend(
            records
                .into_iter()
                .filter(|folder| folder.role == FolderRole::Other)
                .map(real),
        );
        return Ok(items);
    }
    Ok(records
        .into_iter()
        .filter(|folder| match mode {
            ViewMode::Unread => folder.unread > 0,
            ViewMode::Favorite => folder.is_favorite,
            ViewMode::All | ViewMode::Unified | ViewMode::Recent => true,
        })
        .map(real)
        .collect())
}

fn resolve(conn: &Connection, id: &str) -> Result<Option<Vec<FolderRecord>>> {
    if let Some(folder) = folders::by_id(conn, id)? {
        return Ok(Some(vec![folder]));
    }
    let Some(encoded) = id
        .strip_prefix("unified:")
        .filter(|value| value.len() < 4096)
    else {
        return Ok(None);
    };
    let Ok(raw) = URL_SAFE_NO_PAD.decode(encoded) else {
        return Ok(None);
    };
    let Ok(scope) = serde_json::from_slice::<UnifiedId>(&raw) else {
        return Ok(None);
    };
    if scope.role == FolderRole::Other || id != unified_id(scope.role, scope.account_id.as_deref())
    {
        return Ok(None);
    }
    let folders: Vec<_> = folders_in_scope(conn, scope.account_id.as_deref())?
        .into_iter()
        .filter(|folder| folder.role == scope.role)
        .collect();
    Ok((!folders.is_empty()).then_some(folders))
}
