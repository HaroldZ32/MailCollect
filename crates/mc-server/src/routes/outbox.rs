//! Outbox endpoints (API contract §8.3, AC-M1-09).
//!
//! The outbox is the offline delivery queue. Rows are created here (`POST`) or
//! by `/api/send`, delivered by the background worker, and can be retried or
//! deleted by hand. The frozen rules this module owns:
//!
//! * `GET` filters by account and by typed status (unknown status is a 400;
//!   an unknown account filter is a 404) and lists in enqueue order;
//! * `POST` validates the message exactly like a send (recipients required,
//!   every address containing `@`), requires the account, and answers one
//!   `send` (`queued`) event;
//! * `POST /:id/retry` puts a `queued`/`failed` row back in line (404 unknown,
//!   400 while `sending` or `sent`) and announces `queued`;
//! * `DELETE /:id` refuses a `sending` row (400), returns the pre-delete
//!   snapshot, and announces nothing.
//!
//! Waking the worker is not a seam this crate exposes yet (the worker lane owns
//! it): the row is committed and the event published, which is all the frozen
//! contract can observe.

use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;

use mc_shared::api::{OutboxActionResponse, OutboxListResponse};
use mc_shared::domain::{OutboxStatus, OutgoingMessage};
use mc_shared::error::ApiErrorCode;
use mc_store::db::StoreError;
use mc_store::repos::{accounts, outbox};

use crate::error::{ApiError, ApiJson};
use crate::routes::send::{
    announce, enqueue_message, normalize_message, now_iso, require_account, validate_for_send,
};
use crate::state::AppState;

/// Outbox sub-router.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/outbox", get(list_outbox).post(enqueue_outbox))
        .route("/api/outbox/{id}/retry", post(retry_outbox))
        .route("/api/outbox/{id}", delete(delete_outbox))
}

/// `GET /api/outbox` query string.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OutboxParams {
    account_id: Option<String>,
    status: Option<OutboxStatus>,
}

/// `POST /api/outbox` body.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EnqueueOutboxInput {
    account_id: String,
    message: OutgoingMessage,
}

fn store_failure(error: StoreError) -> ApiError {
    match error {
        StoreError::NotFound(detail) => {
            tracing::debug!(%detail, "outbox row missing");
            ApiError::new(ApiErrorCode::NotFound, "发件箱记录不存在")
        }
        StoreError::Conflict(detail) => {
            tracing::debug!(%detail, "outbox state conflict");
            ApiError::new(ApiErrorCode::InvalidInput, "当前状态不允许该操作")
        }
        other => other.into(),
    }
}

async fn list_outbox(
    State(state): State<AppState>,
    params: Result<Query<OutboxParams>, QueryRejection>,
) -> Result<Json<OutboxListResponse>, ApiError> {
    let Query(params) = params.map_err(|rejection| {
        tracing::debug!(error = %rejection, "rejected outbox query");
        ApiError::new(ApiErrorCode::InvalidInput, "查询参数不合法")
    })?;
    if let Some(account_id) = params.account_id.as_deref() {
        let known = state
            .db
            .read(|conn| accounts::get(conn, account_id))
            .map_err(ApiError::from)?;
        if known.is_none() {
            return Err(ApiError::new(ApiErrorCode::NotFound, "账号不存在"));
        }
    }
    let items = state
        .db
        .read(|conn| outbox::list(conn, params.account_id.as_deref(), params.status))
        .map_err(ApiError::from)?;
    Ok(Json(OutboxListResponse { items }))
}

async fn enqueue_outbox(
    State(state): State<AppState>,
    ApiJson(input): ApiJson<EnqueueOutboxInput>,
) -> Result<Json<OutboxActionResponse>, ApiError> {
    let account_id = input.account_id.trim().to_owned();
    if account_id.is_empty() {
        return Err(ApiError::new(ApiErrorCode::InvalidInput, "accountId 必填"));
    }
    require_account(&state, &account_id)?;
    let mut message = input.message;
    normalize_message(&mut message);
    validate_for_send(&message)?;
    let _transition = state
        .outbox_transition
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let item = enqueue_message(&state, &account_id, &message)?;
    announce(&state, &item, None, None);
    state.outbox_ready.notify_one();
    Ok(Json(OutboxActionResponse { item }))
}

async fn retry_outbox(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<OutboxActionResponse>, ApiError> {
    let _transition = state
        .outbox_transition
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let item = state
        .db
        .transaction(|tx| outbox::retry(tx, &id, &now_iso()))
        .map_err(store_failure)?;
    announce(&state, &item, None, None);
    state.outbox_ready.notify_one();
    Ok(Json(OutboxActionResponse { item }))
}

async fn delete_outbox(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<OutboxActionResponse>, ApiError> {
    let item = state
        .db
        .transaction(|tx| outbox::delete(tx, &id))
        .map_err(store_failure)?;
    // §8.3: deleting a row is a user action, not a delivery transition.
    Ok(Json(OutboxActionResponse { item }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::send::tests::{TestServer, seed_account_default};

    fn queued_body(account_id: &str) -> serde_json::Value {
        serde_json::json!({
            "accountId": account_id,
            "message": {
                "to": ["a@example.com"],
                "subject": "排队",
                "bodyText": "正文"
            }
        })
    }

    async fn enqueue(server: &TestServer, account_id: &str) -> serde_json::Value {
        let response = server
            .call(
                "POST",
                "/api/outbox",
                Some(&queued_body(account_id).to_string()),
            )
            .await;
        assert_eq!(response.status, 200, "{}", response.body);
        response.json()
    }

    #[tokio::test]
    async fn an_empty_store_lists_nothing_and_rejects_bad_filters() {
        let server = TestServer::start().await;
        let response = server.call("GET", "/api/outbox", None).await;
        assert_eq!(response.status, 200);
        assert_eq!(response.json(), serde_json::json!({ "items": [] }));

        let invalid = server.call("GET", "/api/outbox?status=unknown", None).await;
        assert_eq!(invalid.status, 400);
        assert_eq!(invalid.json()["error"]["code"], "invalid_input");

        let missing = server
            .call("GET", "/api/outbox?accountId=missing", None)
            .await;
        assert_eq!(missing.status, 404);
    }

    #[tokio::test]
    async fn enqueueing_validates_the_account_and_the_message() {
        let server = TestServer::start().await;
        let account_id = seed_account_default(&server);
        let created = enqueue(&server, &account_id).await;
        let item = &created["item"];
        assert_eq!(item["status"], serde_json::json!("queued"));
        assert_eq!(item["attempts"], serde_json::json!(0));
        assert_eq!(item["message"]["to"], serde_json::json!(["a@example.com"]));

        let missing_account = serde_json::json!({
            "accountId": "missing",
            "message": {"to": ["a@example.com"]}
        });
        let response = server
            .call("POST", "/api/outbox", Some(&missing_account.to_string()))
            .await;
        assert_eq!(response.status, 404);

        let no_recipients = serde_json::json!({
            "accountId": account_id,
            "message": {"to": []}
        });
        let response = server
            .call("POST", "/api/outbox", Some(&no_recipients.to_string()))
            .await;
        assert_eq!(response.status, 400);
        assert_eq!(response.json()["error"]["code"], "invalid_input");
    }

    #[tokio::test]
    async fn the_list_filters_by_account_and_status() {
        let server = TestServer::start().await;
        let account_id = seed_account_default(&server);
        let other = seed_account_default(&server);
        let first = enqueue(&server, &account_id).await;
        let _second = enqueue(&server, &other).await;
        let first_id = first["item"]["id"].as_str().expect("id").to_owned();
        server
            .db()
            .transaction(|tx| outbox::mark_sent(tx, &first_id, &now_iso()))
            .expect("mark sent");

        let sent = server.call("GET", "/api/outbox?status=sent", None).await;
        assert_eq!(sent.json()["items"].as_array().expect("items").len(), 1);
        let queued = server.call("GET", "/api/outbox?status=queued", None).await;
        assert_eq!(queued.json()["items"].as_array().expect("items").len(), 1);
        let scoped = server
            .call("GET", &format!("/api/outbox?accountId={account_id}"), None)
            .await;
        assert_eq!(scoped.json()["items"].as_array().expect("items").len(), 1);
    }

    #[tokio::test]
    async fn retry_requeues_failed_rows_and_refuses_sent_or_sending_ones() {
        let server = TestServer::start().await;
        let account_id = seed_account_default(&server);
        let created = enqueue(&server, &account_id).await;
        let id = created["item"]["id"].as_str().expect("id").to_owned();

        server
            .db()
            .transaction(|tx| outbox::mark_failed(tx, &id, "网络不可用", None, &now_iso()))
            .expect("mark failed");
        let mut events = server.events().subscribe();
        let retried = server
            .call("POST", &format!("/api/outbox/{id}/retry"), None)
            .await;
        assert_eq!(retried.status, 200);
        assert_eq!(
            retried.json()["item"]["status"],
            serde_json::json!("queued")
        );
        assert_eq!(retried.json()["item"]["lastError"], serde_json::Value::Null);
        assert!(events.try_recv().is_ok(), "retry announces queued");

        server
            .db()
            .transaction(|tx| outbox::mark_sent(tx, &id, &now_iso()))
            .expect("mark sent");
        let refused = server
            .call("POST", &format!("/api/outbox/{id}/retry"), None)
            .await;
        assert_eq!(refused.status, 400);
        assert_eq!(refused.json()["error"]["code"], "invalid_input");

        // A claimed row is `sending`: both actions are refused.
        let sending = enqueue(&server, &account_id).await;
        let sending_id = sending["item"]["id"].as_str().expect("id").to_owned();
        server
            .db()
            .transaction(|tx| outbox::claim_next(tx, &now_iso()))
            .expect("claim");
        let refused = server
            .call("POST", &format!("/api/outbox/{sending_id}/retry"), None)
            .await;
        assert_eq!(refused.status, 400);
    }

    #[tokio::test]
    async fn deleting_returns_the_snapshot_and_refuses_sending_rows() {
        let server = TestServer::start().await;
        let account_id = seed_account_default(&server);
        let created = enqueue(&server, &account_id).await;
        let id = created["item"]["id"].as_str().expect("id").to_owned();

        let deleted = server
            .call("DELETE", &format!("/api/outbox/{id}"), None)
            .await;
        assert_eq!(deleted.status, 200);
        assert_eq!(deleted.json()["item"]["id"], serde_json::json!(id));
        assert_eq!(
            deleted.json()["item"]["status"],
            serde_json::json!("queued"),
            "the response is the pre-delete snapshot"
        );
        let listed = server.call("GET", "/api/outbox", None).await;
        assert_eq!(listed.json()["items"], serde_json::json!([]));

        let missing = server
            .call("DELETE", &format!("/api/outbox/{id}"), None)
            .await;
        assert_eq!(missing.status, 404);

        let sending = enqueue(&server, &account_id).await;
        let sending_id = sending["item"]["id"].as_str().expect("id").to_owned();
        server
            .db()
            .transaction(|tx| outbox::claim_next(tx, &now_iso()))
            .expect("claim");
        let refused = server
            .call("DELETE", &format!("/api/outbox/{sending_id}"), None)
            .await;
        assert_eq!(refused.status, 400);
    }

    #[tokio::test]
    async fn outbox_routes_require_the_bearer_token() {
        let server = TestServer::start().await;
        let mut stream = tokio::net::TcpStream::connect(&server_address(&server))
            .await
            .expect("connect");
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        stream
            .write_all(b"GET /api/outbox HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .await
            .expect("write");
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.expect("read");
        let text = String::from_utf8(raw).expect("UTF-8");
        assert!(text.starts_with("HTTP/1.1 401"), "{text}");
    }

    fn server_address(server: &TestServer) -> String {
        server.address().to_owned()
    }
}
