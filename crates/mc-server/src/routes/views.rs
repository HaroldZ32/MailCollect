//! Unified folders and conversations (API contract §15.1).

use axum::extract::{
    Path, Query, State,
    rejection::{PathRejection, QueryRejection},
};
use axum::routing::{get, put};
use axum::{Json, Router};
mod preferences;

use mc_shared::api::m2_mail_actions::{Direction, Sort};
use mc_shared::api::m2_views::{
    OpenedFolder, ThreadDetail, ThreadView, UpdateIgnored, ViewFolders, ViewMode, ViewPage,
};
use mc_shared::error::ApiErrorCode;
use mc_store::repos::{
    threads,
    views::{self, ViewQuery},
};
use serde::{Deserialize, Serialize};

use super::messages::invalid_path;
use super::search::{QueryPairs, invalid_query};
use crate::error::{ApiError, ApiJson};
use crate::state::AppState;

#[cfg(test)]
#[path = "../../tests/http/m2_views.rs"]
mod http_tests;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/views", get(folders))
        .route("/api/views/recent", put(opened_folder))
        .route(
            "/api/views/preferences",
            get(preferences::load).put(preferences::update),
        )
        .route("/api/views/{id}/messages", get(messages))
        .route("/api/threads/{id}", get(thread).patch(set_ignored))
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct FolderQuery {
    mode: ViewMode,
    account_id: Option<String>,
}

#[derive(Serialize)]
struct OkResponse {
    ok: bool,
}

#[derive(Serialize)]
struct ThreadResponse {
    thread: ThreadView,
}

async fn folders(
    State(state): State<AppState>,
    query: Result<Query<FolderQuery>, QueryRejection>,
) -> Result<Json<ViewFolders>, ApiError> {
    let Query(query) = query.map_err(invalid_query)?;
    let items = state
        .db
        .read(|conn| views::list(conn, query.mode, query.account_id.as_deref()))?;
    Ok(Json(ViewFolders { items }))
}

async fn opened_folder(
    State(state): State<AppState>,
    ApiJson(input): ApiJson<OpenedFolder>,
) -> Result<Json<OkResponse>, ApiError> {
    if input.folder_id.trim().is_empty() {
        return Err(ApiError::new(ApiErrorCode::InvalidInput, "folderId 必填"));
    }
    if !state
        .db
        .transaction(|tx| views::record_recent(tx, &input.folder_id))?
    {
        return Err(missing("文件夹不存在"));
    }
    Ok(Json(OkResponse { ok: true }))
}

fn missing(message: &'static str) -> ApiError {
    ApiError::new(ApiErrorCode::NotFound, message)
}

#[derive(Default)]
struct RequestQuery {
    filters: ViewQuery,
    limit: Option<u32>,
    cursor: Option<String>,
    folder_id: Option<String>,
    view_id: Option<String>,
}

impl RequestQuery {
    fn parse(pairs: QueryPairs) -> Result<Self, ApiError> {
        let mut query = Self::default();
        for (key, value) in pairs {
            match key.as_str() {
                "search" => query.filters.filters.search = Some(value),
                "categoryIds" => query
                    .filters
                    .filters
                    .category_ids
                    .extend(value.split(',').map(str::to_owned)),
                "unreadOnly" => query.filters.filters.unread_only = filter_flag(&value)?,
                "includeIgnored" => query.filters.filters.include_ignored = filter_flag(&value)?,
                "starredOnly" => query.filters.filters.starred_only = filter_flag(&value)?,
                "contactOnly" => query.filters.filters.contact_only = filter_flag(&value)?,
                "taggedOnly" => query.filters.filters.tagged_only = filter_flag(&value)?,
                "hasAttachments" => query.filters.filters.has_attachments = filter_flag(&value)?,
                "from" => query.filters.filters.from = Some(value),
                "to" => query.filters.filters.to = Some(value),
                "subject" => query.filters.filters.subject = Some(value),
                "body" => query.filters.filters.body = Some(value),
                "threaded" => {
                    query.filters.filters.threaded = Some(match value.as_str() {
                        "1" => true,
                        "0" => false,
                        _ => {
                            return Err(ApiError::new(
                                ApiErrorCode::InvalidInput,
                                "threaded 必须为 1 或 0",
                            ));
                        }
                    })
                }
                "limit" => {
                    query.limit = value
                        .trim()
                        .parse::<f64>()
                        .ok()
                        .filter(|number| number.is_finite() && *number > 0.0)
                        .map(|number| number.floor().clamp(1.0, 200.0) as u32)
                }
                "cursor" => query.cursor = Some(value),
                "sort" => {
                    query.filters.sort = match value.as_str() {
                        "sentAt" => Sort::SentAt,
                        "from" => Sort::From,
                        "subject" => Sort::Subject,
                        _ => {
                            return Err(ApiError::new(
                                ApiErrorCode::InvalidInput,
                                "不支持的邮件排序列",
                            ));
                        }
                    }
                }
                "direction" => {
                    query.filters.direction = match value.as_str() {
                        "asc" => Direction::Asc,
                        "desc" => Direction::Desc,
                        _ => {
                            return Err(ApiError::new(
                                ApiErrorCode::InvalidInput,
                                "不支持的排序方向",
                            ));
                        }
                    }
                }
                "folderId" => query.folder_id = Some(value),
                "viewId" => query.view_id = Some(value),
                _ => {}
            }
        }
        query.filters.filters = query
            .filters
            .filters
            .normalize()
            .ok_or_else(|| ApiError::new(ApiErrorCode::InvalidInput, "邮件筛选条件不能为空"))?;
        if query.folder_id.is_some() && query.view_id.is_some() {
            return Err(ApiError::new(
                ApiErrorCode::InvalidInput,
                "folderId 与 viewId 只能提供一个",
            ));
        }
        Ok(query)
    }
}

fn filter_flag(value: &str) -> Result<bool, ApiError> {
    match value {
        "1" | "true" => Ok(true),
        "0" | "false" => Ok(false),
        _ => Err(ApiError::new(
            ApiErrorCode::InvalidInput,
            "邮件筛选开关不合法",
        )),
    }
}

async fn messages(
    State(state): State<AppState>,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<QueryPairs>, QueryRejection>,
) -> Result<Json<ViewPage>, ApiError> {
    let Path(id) = path.map_err(invalid_path)?;
    let query = RequestQuery::parse(query.map_err(invalid_query)?.0)?;
    state
        .db
        .read(|conn| {
            views::page(
                conn,
                &id,
                &query.filters,
                query.limit,
                query.cursor.as_deref(),
            )
        })?
        .map(Json)
        .ok_or_else(|| missing("邮件视图不存在"))
}

async fn thread(
    State(state): State<AppState>,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<QueryPairs>, QueryRejection>,
) -> Result<Json<ThreadDetail>, ApiError> {
    let Path(id) = path.map_err(invalid_path)?;
    let query = RequestQuery::parse(query.map_err(invalid_query)?.0)?;
    state
        .db
        .read(|conn| {
            views::thread_members(
                conn,
                &id,
                query.folder_id.as_deref(),
                query.view_id.as_deref(),
                &query.filters,
            )
        })?
        .map(Json)
        .ok_or_else(|| missing("会话或文件夹不存在"))
}

async fn set_ignored(
    State(state): State<AppState>,
    path: Result<Path<String>, PathRejection>,
    ApiJson(input): ApiJson<UpdateIgnored>,
) -> Result<Json<ThreadResponse>, ApiError> {
    let Path(id) = path.map_err(invalid_path)?;
    let record = state
        .db
        .transaction(|tx| threads::set_ignored(tx, &id, input.ignored))?
        .ok_or_else(|| missing("会话不存在"))?;
    Ok(Json(ThreadResponse {
        thread: views::thread_view(record),
    }))
}
