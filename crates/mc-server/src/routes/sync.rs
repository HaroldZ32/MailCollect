//! Sync/extract triggers and the local change feed.

use axum::{
    Json, Router,
    extract::{Query, State},
    routing::{get, post},
};
use mc_shared::{
    api::{ExtractRequest, SyncChangesResponse, SyncRequest, SyncResponse},
    domain::{ChangeLogRow, ChangeOp},
    error::ApiErrorCode,
};
use mc_store::change_log::{self, Op};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    error::{ApiError, ApiJson},
    routes::send::require_account,
    state::AppState,
    workers,
};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/sync", post(sync))
        .route("/api/extract", post(extract))
        .route("/api/sync/changes", get(changes))
}

async fn sync(
    State(state): State<AppState>,
    ApiJson(request): ApiJson<SyncRequest>,
) -> Result<Json<SyncResponse>, ApiError> {
    require_account(&state, &request.account_id)?;
    workers::queue_sync(&state, request.account_id, request.full.unwrap_or(false))?;
    Ok(Json(SyncResponse {
        job_id: Uuid::new_v4().to_string(),
    }))
}

#[derive(Serialize)]
struct Accepted {
    ok: bool,
}

async fn extract(
    State(state): State<AppState>,
    body: Result<axum::body::Bytes, axum::extract::rejection::BytesRejection>,
) -> Result<Json<Accepted>, ApiError> {
    let invalid = || ApiError::new(ApiErrorCode::InvalidInput, "抽取请求格式不正确");
    let body = body.map_err(|_| invalid())?;
    if !body.iter().all(u8::is_ascii_whitespace) {
        serde_json::from_slice::<ExtractRequest>(&body).map_err(|_| invalid())?;
    }
    state.extract_ready.notify_one();
    Ok(Json(Accepted { ok: true }))
}

#[derive(Deserialize)]
struct ChangesQuery {
    since: Option<i64>,
    limit: Option<i64>,
}

async fn changes(
    State(state): State<AppState>,
    query: Result<Query<ChangesQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Json<SyncChangesResponse>, ApiError> {
    let Query(query) =
        query.map_err(|_| ApiError::new(ApiErrorCode::InvalidInput, "变更查询参数不正确"))?;
    let since = query.since.unwrap_or(0).max(0);
    let limit = u32::try_from(query.limit.unwrap_or(500).clamp(1, 2000)).unwrap_or(500);
    let result = state.db.read(|conn| {
        let head = change_log::latest_seq(conn)?;
        let items = change_log::entries_since(conn, since, limit)?
            .into_iter()
            .map(|row| ChangeLogRow {
                payload: match (row.entity.as_str(), row.entity_id.as_str()) {
                    ("settings", super::llm::CONFIGS_KEY) => {
                        super::llm::public_config_changes(&row.payload)
                    }
                    ("settings", key) if key.starts_with(super::llm::SECRET_PREFIX) => {
                        "null".to_owned()
                    }
                    _ => row.payload,
                },
                seq: row.seq,
                entity: row.entity,
                entity_id: row.entity_id,
                rev: row.rev.to_string(),
                device_id: row.device_id,
                op: match row.op {
                    Op::Insert => ChangeOp::Insert,
                    Op::Update => ChangeOp::Update,
                    Op::Delete => ChangeOp::Delete,
                },
                ts: row.ts,
            })
            .collect();
        Ok(SyncChangesResponse { head, items })
    })?;
    Ok(Json(result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_support::{TEST_TOKEN, TestServer, state};
    use mc_store::repos::settings;
    use serde_json::json;

    #[tokio::test]
    async fn change_feed_has_exclusive_bounds_and_redacts_secret_settings() {
        let state = state();
        state
            .db
            .transaction(|tx| {
                settings::set(tx, "first", &json!(1))?;
                settings::set(tx, "llm.secret.test", &json!("sealed-fixture"))?;
                settings::set(tx, "last", &json!(3))
            })
            .expect("changes");
        let Json(first) = changes(
            State(state.clone()),
            Ok(Query(ChangesQuery {
                since: Some(1),
                limit: Some(0),
            })),
        )
        .await
        .expect("first window");
        assert_eq!(first.head, 3);
        assert_eq!(first.items.len(), 1);
        assert_eq!(first.items[0].seq, 2);
        assert_eq!(first.items[0].rev, "1");
        assert_eq!(first.items[0].payload, "null");
        let Json(next) = changes(
            State(state),
            Ok(Query(ChangesQuery {
                since: Some(2),
                limit: None,
            })),
        )
        .await
        .expect("next window");
        assert_eq!(next.items[0].payload, "3");
    }

    #[tokio::test]
    async fn background_trigger_routes_check_their_input() {
        let server = TestServer::start().await;
        let unknown = server
            .call(
                "POST",
                "/api/sync",
                Some(TEST_TOKEN),
                Some(r#"{"accountId":"unknown"}"#),
            )
            .await;
        assert_eq!(unknown.status, 404);
        let extract = server
            .call("POST", "/api/extract", Some(TEST_TOKEN), None)
            .await;
        assert_eq!(extract.status, 200);
        assert_eq!(extract.json(), json!({"ok": true}));
        let invalid = server
            .call(
                "POST",
                "/api/extract",
                Some(TEST_TOKEN),
                Some(r#"{"emailIds":"not an array"}"#),
            )
            .await;
        assert_eq!(invalid.status, 400);
        assert_eq!(invalid.json()["error"]["code"], "invalid_input");
    }
}
