//! Bounded server search. Results are shown only after a complete local join.

use std::time::Duration;

use jiff::{Timestamp, civil::Date};
use mc_shared::{
    error::ApiErrorCode,
    search::{GlobalSearchResponse, SearchFallback as Fallback, SearchSource},
};
use mc_store::search::{GlobalSearchFilter, global_search, matches_local_cursor, search_scope_key};
use tokio::time::{Instant, timeout_at};

use crate::{error::ApiError, state::AppState};

mod candidates;
mod snapshots;
#[cfg(test)]
mod tests;

const DEADLINE: Duration = Duration::from_secs(3);
const MAX_CANDIDATES: usize = 1000;

pub(super) async fn run(
    state: &AppState,
    mut filter: GlobalSearchFilter,
    local_day: impl Fn(Timestamp) -> Date + Clone + Send + 'static,
) -> Result<GlobalSearchResponse, ApiError> {
    let text = filter.scope.text.trim();
    if text.is_empty() || text.len() > 256 {
        return Err(ApiError::new(
            ApiErrorCode::InvalidInput,
            "服务器搜索需要 1 至 256 字节的查询词",
        ));
    }
    let account = filter
        .scope
        .account_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| ApiError::new(ApiErrorCode::InvalidInput, "服务器搜索需要选择一个邮箱"))?;
    let plan = candidates::prepare(state, account, filter.scope.folder_id.as_deref())?;
    let key = search_scope_key(&filter.scope)?;
    let limit = mc_store::cursor::page_limit(filter.limit) as usize;
    let cache = snapshots::for_state(state);
    if let Some(cursor) = filter.cursor.take() {
        if let Some(page) = cache.page(&key, &plan, &cursor, limit) {
            return Ok(page);
        }
        if let Some((reason, local)) = decode_local(&cursor)
            && matches_local_cursor(&filter.scope, local)?
        {
            filter.cursor = Some(local.to_owned());
            return fallback(state, filter, local_day, reason).await;
        }
    }
    let scope = filter.scope.clone();
    let upstream_day = local_day.clone();
    let deadline = Instant::now() + DEADLINE;
    let result = timeout_at(deadline, async {
        let hits = candidates::fetch(state, &plan, text, deadline).await?;
        let state = state.clone();
        let used_plan = plan.clone();
        tokio::task::spawn_blocking(move || {
            candidates::join(&state, used_plan, scope, hits, upstream_day)
        })
        .await
        .map_err(|_| Fallback::Unavailable)?
    })
    .await;
    let reason = match result {
        Ok(_) if Instant::now() >= deadline => Fallback::Timeout,
        Ok(Ok(complete)) => return Ok(cache.insert(key, plan, complete, limit)),
        Ok(Err(reason)) => reason,
        Err(_) => Fallback::Timeout,
    };
    fallback(state, filter, local_day, reason).await
}

async fn fallback(
    state: &AppState,
    filter: GlobalSearchFilter,
    local_day: impl Fn(Timestamp) -> Date + Send + 'static,
    why: Fallback,
) -> Result<GlobalSearchResponse, ApiError> {
    let db = state.db.clone();
    let mut page =
        tokio::task::spawn_blocking(move || db.read(|conn| global_search(conn, filter, local_day)))
            .await
            .map_err(|_| ApiError::new(ApiErrorCode::Internal, "本地索引搜索未能完成"))??;
    page.source = Some(SearchSource::Local);
    page.fallback = Some(Some(why));
    if let Some(cursor) = &mut page.next_cursor {
        *cursor = format!("m3-local:{}:{cursor}", reason_label(why));
    }
    Ok(page)
}

fn reason_label(reason: Fallback) -> &'static str {
    match reason {
        Fallback::Unsupported => "unsupported",
        Fallback::Unavailable => "unavailable",
        Fallback::Timeout => "timeout",
        Fallback::Incomplete => "incomplete",
    }
}

fn decode_local(cursor: &str) -> Option<(Fallback, &str)> {
    let (reason, local) = cursor.strip_prefix("m3-local:")?.split_once(':')?;
    let reason = [
        Fallback::Unsupported,
        Fallback::Unavailable,
        Fallback::Timeout,
        Fallback::Incomplete,
    ]
    .into_iter()
    .find(|reason_value| reason_label(*reason_value) == reason)?;
    Some((reason, local))
}
