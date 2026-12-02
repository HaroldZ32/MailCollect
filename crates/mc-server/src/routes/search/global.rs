//! M2 cross-account search endpoint (§15.5).

use axum::Json;
use axum::extract::{Query, State, rejection::QueryRejection};
use jiff::civil::Date;
use mc_rules::date::resolve_timezone;
use mc_shared::error::ApiErrorCode;
use mc_shared::search::{GlobalSearchQuery, GlobalSearchResponse, SearchSource};
use mc_store::repos::profile;
use mc_store::search::{GlobalSearchFilter, SearchScope, global_search};

use super::{invalid_query, parse_limit};
use crate::error::ApiError;
use crate::state::AppState;

pub(super) async fn list(
    State(state): State<AppState>,
    query: Result<Query<GlobalSearchQuery>, QueryRejection>,
) -> Result<Json<GlobalSearchResponse>, ApiError> {
    let Query(query) = query.map_err(invalid_query)?;
    let from_date = parse_date(query.from_date.as_deref())?;
    let to_date = parse_date(query.to_date.as_deref())?;
    let zone = state.db.read(profile::get)?;
    let zone = resolve_timezone(zone.as_ref().map(|profile| profile.timezone.as_str())).timezone;
    let filter = GlobalSearchFilter {
        scope: SearchScope {
            text: query.q.unwrap_or_default(),
            account_id: query.account_id,
            folder_id: query.folder_id,
            person: query.person,
            from_date,
            to_date,
            timezone: zone.iana_name().unwrap_or("UTC").to_owned(),
        },
        limit: query.limit.as_deref().and_then(parse_limit),
        cursor: query.cursor,
    };
    let local_day = move |sent_at| zone.to_datetime(sent_at).date();
    if query.source == Some(SearchSource::Server) {
        return Ok(Json(super::server::run(&state, filter, local_day).await?));
    }
    Ok(Json(
        state
            .db
            .read(|conn| global_search(conn, filter, local_day))?,
    ))
}

fn parse_date(value: Option<&str>) -> Result<Option<Date>, ApiError> {
    value
        .map(|text| {
            mc_shared::time::parse_day(text)
                .ok()
                .filter(|date| text.len() == 10 && date.to_string() == text)
                .ok_or_else(|| {
                    ApiError::new(ApiErrorCode::InvalidInput, "日期须为有效的 YYYY-MM-DD")
                })
        })
        .transpose()
}
