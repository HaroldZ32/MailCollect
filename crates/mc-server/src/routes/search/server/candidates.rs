use std::collections::BTreeSet;

use jiff::{Timestamp, civil::Date};
use mc_mail::types::{ServerSearchHit, ServerSearchQuery, ServerSearchResult};
use mc_shared::{
    domain::MailProvider,
    error::ApiErrorCode,
    search::{GlobalSearchResponse, SearchFallback as Fallback},
};
use mc_store::{
    repos::{accounts, folders, mail},
    search::{SearchScope, server_search_snapshot},
};

use rusqlite::{Connection, OptionalExtension as _};

use crate::{error::ApiError, routes::accounts::source_for_account, state::AppState};

use super::MAX_CANDIDATES;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Plan {
    account: String,
    provider: MailProvider,
    folders: Vec<Folder>,
    selected: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Folder {
    id: String,
    path: String,
    searchable: bool,
}

pub(super) fn prepare(
    state: &AppState,
    account: &str,
    folder: Option<&str>,
) -> Result<Plan, ApiError> {
    state
        .db
        .read(|conn| read_plan(conn, account, folder))?
        .ok_or_else(|| ApiError::new(ApiErrorCode::NotFound, "账号或文件夹不存在"))
}

fn read_plan(
    conn: &Connection,
    account: &str,
    folder: Option<&str>,
) -> mc_store::db::Result<Option<Plan>> {
    let Some(record) = accounts::get(conn, account)? else {
        return Ok(None);
    };
    let rows = folders::list_records(conn, account)?;
    if folder.is_some_and(|id| !rows.iter().any(|row| row.id == id)) {
        return Ok(None);
    }
    Ok(Some(Plan {
        account: account.to_owned(),
        provider: record.account.provider,
        selected: folder.map(str::to_owned),
        folders: rows
            .into_iter()
            .map(|row| Folder {
                searchable: row.effective_search_enabled(),
                id: row.id,
                path: row.path,
            })
            .collect(),
    }))
}

impl Plan {
    fn includes(&self, folder: &Folder) -> bool {
        folder.searchable && self.selected.as_ref().is_none_or(|id| id == &folder.id)
    }
}

pub(super) async fn fetch(
    state: &AppState,
    plan: &Plan,
    text: &str,
    deadline: tokio::time::Instant,
) -> Result<Vec<ServerSearchHit>, Fallback> {
    let eligible: Vec<_> = plan
        .folders
        .iter()
        .filter(|folder| plan.includes(folder))
        .collect();
    if eligible.is_empty() || matches!(plan.provider, MailProvider::Pop3 | MailProvider::Ews) {
        return Err(Fallback::Unsupported);
    }
    let state = state.clone();
    let account = plan.account.clone();
    let source = tokio::task::spawn_blocking(move || source_for_account(&state, &account))
        .await
        .map_err(|_| Fallback::Unavailable)?
        .map_err(|_| Fallback::Unavailable)?;
    let scopes: Vec<_> = match plan.provider {
        MailProvider::Imap => eligible
            .into_iter()
            .map(|folder| Some(folder.path.clone()))
            .collect(),
        MailProvider::Graph => vec![plan.selected.as_ref().map(|_| eligible[0].path.clone())],
        MailProvider::Ews | MailProvider::Pop3 => return Err(Fallback::Unsupported),
    };
    let mut results = Vec::new();
    for folder_id in scopes {
        let limit = MAX_CANDIDATES - results.len();
        let query = ServerSearchQuery {
            text: text.to_owned(),
            folder_id,
            limit,
            timeout: deadline.saturating_duration_since(tokio::time::Instant::now()),
        };
        let page = source
            .server_search(query)
            .await
            .map_err(|_| Fallback::Unavailable)?;
        match page {
            ServerSearchResult::Complete(hits) if hits.len() <= limit => results.extend(hits),
            ServerSearchResult::Complete(_) | ServerSearchResult::Incomplete => {
                return Err(Fallback::Incomplete);
            }
            ServerSearchResult::Unsupported => return Err(Fallback::Unsupported),
        }
    }
    Ok(results)
}

pub(super) fn join(
    state: &AppState,
    plan: Plan,
    scope: SearchScope,
    hits: Vec<ServerSearchHit>,
    local_day: impl Fn(Timestamp) -> Date,
) -> Result<GlobalSearchResponse, Fallback> {
    state
        .db
        .read(|conn| {
            // Recheck under the same SQLite lock used for matching and hydration.
            if read_plan(conn, &plan.account, plan.selected.as_deref())?.as_ref() != Some(&plan) {
                return Ok(Err(Fallback::Incomplete));
            }
            let mut ids = BTreeSet::new();
            for hit in hits {
                let (key, folder) = match hit {
                    ServerSearchHit::Imap {
                        folder,
                        uid_validity,
                        uid,
                    } if plan.provider == MailProvider::Imap => (
                        mail::imap_remote_key(&folder, uid_validity, uid),
                        Some(folder),
                    ),
                    ServerSearchHit::Graph { id, folder }
                        if plan.provider == MailProvider::Graph =>
                    {
                        (mail::graph_remote_key(&id), folder)
                    }
                    _ => return Ok(Err(Fallback::Incomplete)),
                };
                let native_folder = folder
                    .as_deref()
                    .and_then(|path| plan.folders.iter().find(|row| row.path == path));
                if let Some(native_folder) = native_folder
                    && !plan.includes(native_folder)
                {
                    continue;
                }
                let identity = conn
                    .query_row(
                        "SELECT id, folder_id FROM messages WHERE account_id=?1 AND remote_key=?2
                    AND COALESCE(json_extract(provider_ref_json, '$.kind'), '') <> 'unresolved'",
                        [&plan.account, &key],
                        |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
                    )
                    .optional()?;
                let Some((message, folder_id)) = identity else {
                    return Ok(Err(Fallback::Incomplete));
                };
                let Some(local_folder) = plan
                    .folders
                    .iter()
                    .find(|row| Some(&row.id) == folder_id.as_ref())
                else {
                    return Ok(Err(Fallback::Incomplete));
                };
                if folder
                    .as_ref()
                    .is_some_and(|path| path != &local_folder.path)
                {
                    return Ok(Err(Fallback::Incomplete));
                }
                if plan.includes(local_folder) {
                    ids.insert(message);
                }
            }
            server_search_snapshot(conn, scope, &ids, local_day).map(Ok)
        })
        .map_err(|_| Fallback::Unavailable)?
}
