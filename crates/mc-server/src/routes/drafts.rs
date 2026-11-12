//! Draft endpoints (API contract §8.2, AC-M1-09).
//!
//! A draft is an autosaved compose snapshot keyed by `(accountId, draftId)`.
//! The client generates the id once per compose session and keeps sending it,
//! so every autosave overwrites the same row (last-write-wins); omitting it lets
//! the server create one and return the new id. Saving an empty draft is legal
//! (no recipients yet); deleting a draft frees the key for a later save.
//!
//! Store rules (account existence, cross-account refusal, `change_log`) live in
//! `mc_store::repos::drafts`; this module owns the HTTP contract: 200 for both
//! create and overwrite, 404 for an unknown draft/account, 400 for an invalid
//! body or a cross-account overwrite.

use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;

use mc_shared::api::{DraftListQuery, DraftListResponse, SaveDraftInput, SaveDraftResponse};
use mc_shared::domain::Draft;
use mc_shared::error::ApiErrorCode;
use mc_store::db::StoreError;
use mc_store::repos::drafts;

use crate::error::{ApiError, ApiJson};
use crate::routes::send::{normalize_message, require_account};
use crate::state::AppState;

/// Draft sub-router.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/drafts", get(list_drafts).put(save_draft))
        .route("/api/drafts/{id}", get(get_draft).delete(delete_draft))
}

/// `GET /api/drafts/:id` body.
#[derive(Debug, Serialize)]
struct DraftBody {
    draft: Draft,
}

/// `DELETE /api/drafts/:id` body.
#[derive(Debug, Serialize)]
struct OkBody {
    ok: bool,
}

fn unknown_draft() -> ApiError {
    ApiError::new(ApiErrorCode::NotFound, "草稿不存在")
}

fn store_failure(error: StoreError) -> ApiError {
    match error {
        StoreError::NotFound(detail) => {
            tracing::debug!(%detail, "draft store lookup missed");
            ApiError::new(ApiErrorCode::NotFound, "账号不存在")
        }
        StoreError::Conflict(detail) => {
            tracing::debug!(%detail, "draft conflict");
            ApiError::new(ApiErrorCode::InvalidInput, "草稿属于其它账号")
        }
        other => other.into(),
    }
}

async fn list_drafts(
    State(state): State<AppState>,
    params: Result<Query<DraftListQuery>, QueryRejection>,
) -> Result<Json<DraftListResponse>, ApiError> {
    let Query(params) = params.map_err(|rejection| {
        tracing::debug!(error = %rejection, "rejected draft query");
        ApiError::new(ApiErrorCode::InvalidInput, "查询参数不合法")
    })?;
    if let Some(account_id) = params.account_id.as_deref() {
        require_account(&state, account_id)?;
    }
    let items = state
        .db
        .read(|conn| drafts::list(conn, params.account_id.as_deref()))
        .map_err(ApiError::from)?;
    Ok(Json(DraftListResponse { items }))
}

async fn get_draft(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<DraftBody>, ApiError> {
    let draft = state
        .db
        .read(|conn| drafts::get(conn, &id))
        .map_err(ApiError::from)?
        .ok_or_else(unknown_draft)?;
    Ok(Json(DraftBody { draft }))
}

async fn save_draft(
    State(state): State<AppState>,
    ApiJson(input): ApiJson<SaveDraftInput>,
) -> Result<Json<SaveDraftResponse>, ApiError> {
    require_account(&state, &input.account_id)?;
    let mut message = input.message;
    normalize_message(&mut message);
    let draft = state
        .db
        .transaction(|tx| drafts::save(tx, &input.account_id, input.draft_id.as_deref(), &message))
        .map_err(store_failure)?;
    Ok(Json(SaveDraftResponse { draft }))
}

async fn delete_draft(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<OkBody>, ApiError> {
    let deleted = state
        .db
        .transaction(|tx| drafts::delete(tx, &id))
        .map_err(ApiError::from)?;
    if !deleted {
        return Err(unknown_draft());
    }
    Ok(Json(OkBody { ok: true }))
}

#[cfg(test)]
mod tests {
    use crate::routes::send::tests::{TestServer, seed_account_default};

    fn draft_body(account_id: &str, draft_id: Option<&str>) -> serde_json::Value {
        let mut body = serde_json::json!({
            "accountId": account_id,
            "to": ["  a@example.com  ", ""],
            "cc": [],
            "subject": "草稿标题",
            "bodyText": "正文",
        });
        if let Some(draft_id) = draft_id {
            body["draftId"] = serde_json::json!(draft_id);
        }
        body
    }

    #[tokio::test]
    async fn an_empty_store_lists_no_drafts() {
        let server = TestServer::start().await;
        let response = server.call("GET", "/api/drafts", None).await;
        assert_eq!(response.status, 200);
        assert_eq!(response.json(), serde_json::json!({ "items": [] }));
    }

    #[tokio::test]
    async fn save_without_an_id_assigns_one_and_normalizes_recipients() {
        let server = TestServer::start().await;
        let account_id = seed_account_default(&server);
        let response = server
            .call(
                "PUT",
                "/api/drafts",
                Some(&draft_body(&account_id, None).to_string()),
            )
            .await;
        assert_eq!(response.status, 200);
        let draft = &response.json()["draft"];
        let id = draft["id"].as_str().expect("id").to_owned();
        assert!(!id.is_empty());
        assert_eq!(draft["accountId"], serde_json::json!(account_id));
        assert_eq!(
            draft["to"],
            serde_json::json!(["a@example.com"]),
            "recipients are trimmed and empties dropped"
        );
        assert_eq!(draft["subject"], serde_json::json!("草稿标题"));

        let fetched = server.call("GET", &format!("/api/drafts/{id}"), None).await;
        assert_eq!(fetched.status, 200);
        assert_eq!(fetched.json()["draft"]["id"], serde_json::json!(id));
        assert_eq!(
            fetched.json()["draft"]["to"],
            serde_json::json!(["a@example.com"])
        );
    }

    #[tokio::test]
    async fn the_same_client_id_overwrites_in_place() {
        let server = TestServer::start().await;
        let account_id = seed_account_default(&server);
        server
            .call(
                "PUT",
                "/api/drafts",
                Some(&draft_body(&account_id, Some("draft-1")).to_string()),
            )
            .await;
        let mut second = draft_body(&account_id, Some("draft-1"));
        second["subject"] = serde_json::json!("改过的标题");
        let response = server
            .call("PUT", "/api/drafts", Some(&second.to_string()))
            .await;
        assert_eq!(response.status, 200);
        assert_eq!(response.json()["draft"]["id"], serde_json::json!("draft-1"));
        assert_eq!(
            response.json()["draft"]["subject"],
            serde_json::json!("改过的标题")
        );
        let listed = server.call("GET", "/api/drafts", None).await;
        assert_eq!(
            listed.json()["items"].as_array().expect("items").len(),
            1,
            "autosave overwrites instead of accumulating"
        );
    }

    #[tokio::test]
    async fn delete_frees_the_id_and_unknown_ids_are_404() {
        let server = TestServer::start().await;
        let account_id = seed_account_default(&server);
        server
            .call(
                "PUT",
                "/api/drafts",
                Some(&draft_body(&account_id, Some("draft-1")).to_string()),
            )
            .await;

        let deleted = server.call("DELETE", "/api/drafts/draft-1", None).await;
        assert_eq!(deleted.status, 200);
        assert_eq!(deleted.json(), serde_json::json!({ "ok": true }));

        let missing = server.call("GET", "/api/drafts/draft-1", None).await;
        assert_eq!(missing.status, 404);
        assert_eq!(missing.json()["error"]["code"], "not_found");

        let missing = server.call("DELETE", "/api/drafts/draft-1", None).await;
        assert_eq!(missing.status, 404);
    }

    #[tokio::test]
    async fn unknown_accounts_are_404_and_cross_account_overwrites_are_400() {
        let server = TestServer::start().await;
        let account_id = seed_account_default(&server);

        let unknown = server
            .call(
                "PUT",
                "/api/drafts",
                Some(&draft_body("missing", None).to_string()),
            )
            .await;
        assert_eq!(unknown.status, 404);

        let filtered = server
            .call("GET", "/api/drafts?accountId=missing", None)
            .await;
        assert_eq!(filtered.status, 404);

        server
            .call(
                "PUT",
                "/api/drafts",
                Some(&draft_body(&account_id, Some("shared")).to_string()),
            )
            .await;
        let other = seed_account_default(&server);
        let stolen = server
            .call(
                "PUT",
                "/api/drafts",
                Some(&draft_body(&other, Some("shared")).to_string()),
            )
            .await;
        assert_eq!(stolen.status, 400, "{}", stolen.body);
        assert_eq!(stolen.json()["error"]["code"], "invalid_input");
    }

    #[tokio::test]
    async fn an_empty_draft_is_allowed_but_a_bad_body_is_not() {
        let server = TestServer::start().await;
        let account_id = seed_account_default(&server);
        let empty = serde_json::json!({"accountId": account_id, "draftId": "empty"});
        let response = server
            .call("PUT", "/api/drafts", Some(&empty.to_string()))
            .await;
        assert_eq!(response.status, 200, "a draft may have no recipients yet");

        let bad = serde_json::json!({"accountId": account_id, "to": "not-an-array"});
        let response = server
            .call("PUT", "/api/drafts", Some(&bad.to_string()))
            .await;
        assert_eq!(response.status, 400);
        assert_eq!(response.json()["error"]["code"], "invalid_input");
    }
}
