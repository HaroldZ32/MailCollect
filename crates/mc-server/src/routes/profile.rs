//! Profile endpoints (API contract §3.2).

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use mc_shared::api::UpsertProfileInput;
use mc_shared::domain::UserProfile;
use mc_shared::error::ApiErrorCode;
use mc_store::repos::profile;
use serde::Serialize;

use crate::error::{ApiError, ApiJson};
use crate::state::AppState;

#[derive(Debug, Serialize)]
struct ProfileResponse {
    profile: Option<UserProfile>,
}

/// Profile sub-router.
pub fn router() -> Router<AppState> {
    Router::new().route("/api/profile", get(get_profile).put(put_profile))
}

async fn get_profile(State(state): State<AppState>) -> Result<Json<ProfileResponse>, ApiError> {
    let profile = state.db.read(profile::get)?;
    Ok(Json(ProfileResponse { profile }))
}

async fn put_profile(
    State(state): State<AppState>,
    ApiJson(input): ApiJson<UpsertProfileInput>,
) -> Result<Json<ProfileResponse>, ApiError> {
    if input.display_name.trim().is_empty() {
        return Err(ApiError::new(ApiErrorCode::InvalidInput, "姓名必填"));
    }

    let profile = state.db.transaction(|tx| profile::upsert(tx, &input))?;
    Ok(Json(ProfileResponse {
        profile: Some(profile),
    }))
}

#[cfg(test)]
mod tests {
    use crate::app::test_support::{TEST_TOKEN, TestServer};

    const PROFILE: &str = r#"{"displayName":"张三","aliases":["张 三",""],"emails":["zhang@example.com",""],"timezone":""}"#;

    #[tokio::test]
    async fn profile_round_trips_and_health_reports_it() {
        let server = TestServer::start().await;

        let created = server
            .call("PUT", "/api/profile", Some(TEST_TOKEN), Some(PROFILE))
            .await;
        assert_eq!(created.status, 200);
        let profile = &created.json()["profile"];
        assert_eq!(profile["displayName"], "张三");
        assert_eq!(profile["aliases"], serde_json::json!(["张 三"]));
        assert_eq!(profile["emails"], serde_json::json!(["zhang@example.com"]));
        assert_eq!(profile["timezone"], "Asia/Shanghai");

        let read = server
            .call("GET", "/api/profile", Some(TEST_TOKEN), None)
            .await;
        assert_eq!(read.status, 200);
        assert_eq!(read.json()["profile"]["displayName"], "张三");

        let health = server.call("GET", "/api/health", None, None).await;
        assert_eq!(health.json()["hasProfile"], true);
        assert_eq!(health.json()["accountCount"], 0);
    }

    #[tokio::test]
    async fn blank_display_name_is_rejected_with_the_contract_envelope() {
        let server = TestServer::start().await;
        let response = server
            .call(
                "PUT",
                "/api/profile",
                Some(TEST_TOKEN),
                Some(r#"{"displayName":"   ","aliases":[],"emails":[],"timezone":""}"#),
            )
            .await;

        assert_eq!(response.status, 400);
        assert_eq!(
            response.json(),
            serde_json::json!({"error": {"code": "invalid_input", "message": "姓名必填"}})
        );
    }
}
