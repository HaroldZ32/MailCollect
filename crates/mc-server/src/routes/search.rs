//! Local message listing and search (API contract §5.2).

use axum::extract::{Query, State, rejection::QueryRejection};
use axum::routing::get;
use axum::{Json, Router};
use mc_shared::api::MessageListResponse;
use mc_shared::error::ApiErrorCode;
use mc_store::repos::mail::{self, MessageFilter};
use mc_store::search::{SearchFilter, search};

use crate::error::ApiError;
use crate::state::AppState;

mod global;
mod server;

/// Register the M1 list and the additive M2 cross-account search.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/messages", get(list))
        .route("/api/search", get(global::list))
}

pub(super) type QueryPairs = Vec<(String, String)>;

pub(super) fn invalid_query(_: QueryRejection) -> ApiError {
    ApiError::new(ApiErrorCode::InvalidInput, "查询参数不合法")
}

pub(super) fn enabled(value: &str) -> bool {
    matches!(value, "1" | "true")
}

fn parse_limit(value: &str) -> Option<u32> {
    let number = value.trim().parse::<f64>().ok()?;
    if !number.is_finite() || number <= 0.0 {
        return None;
    }
    Some(number.floor().clamp(1.0, f64::from(mail::MAX_PAGE_LIMIT)) as u32)
}

async fn list(
    State(state): State<AppState>,
    query: Result<Query<QueryPairs>, QueryRejection>,
) -> Result<Json<MessageListResponse>, ApiError> {
    let Query(pairs) = query.map_err(invalid_query)?;
    let mut filter = MessageFilter::default();
    for (key, value) in pairs {
        match key.as_str() {
            "accountId" => filter.account_id = Some(value),
            "folder" => filter.folder = Some(value),
            "categoryIds" => filter
                .category_ids
                .extend(value.split(',').map(str::to_owned)),
            "search" => filter.search = Some(value),
            "unreadOnly" => filter.unread_only = enabled(&value),
            "limit" => filter.limit = parse_limit(&value),
            "cursor" => filter.cursor = Some(value),
            _ => {}
        }
    }
    let page = state.db.read(|conn| {
        filter.folder = Some(mail::resolve_folder_path(
            conn,
            filter.account_id.as_deref(),
            filter.folder.as_deref(),
        )?);
        search(conn, &SearchFilter::from_message_filter(&filter))
    })?;
    Ok(Json(MessageListResponse {
        items: page.items,
        next_cursor: page.next_cursor,
    }))
}
