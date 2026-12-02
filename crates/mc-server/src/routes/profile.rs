//! Profile endpoints (API contract §3.2).
//!
//! `aliases` / `emails` are tolerant: a non-array value reads as an empty list
//! and blank entries are dropped (reference behaviour). `displayName` is the
//! only required field; `timezone` falls back to `Asia/Shanghai`.

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use mc_shared::api::UpsertProfileInput;
use mc_shared::domain::UserProfile;
use mc_shared::error::ApiErrorCode;
use mc_store::repos::profile;
use serde::Serialize;
use serde_json::Value;

use crate::error::{ApiError, ApiJson};
use crate::state::AppState;

use super::rules::{schedule_full_recompute, seeding};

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
    ApiJson(body): ApiJson<Value>,
) -> Result<Json<ProfileResponse>, ApiError> {
    let input = parse_profile(body)?;
    let (profile, seeded) = state.db.transaction(|tx| {
        let profile = profile::upsert(tx, &input)?;
        let seeded = seeding::profile_saved(tx, &profile)?;
        Ok((profile, seeded))
    })?;
    if seeded {
        schedule_full_recompute(&state);
    }
    Ok(Json(ProfileResponse {
        profile: Some(profile),
    }))
}

/// Coerces the request body into the store input, tolerating the reference
/// implementation's loose list handling while rejecting a missing name.
fn parse_profile(body: Value) -> Result<UpsertProfileInput, ApiError> {
    let Value::Object(mut object) = body else {
        return Err(ApiError::new(
            ApiErrorCode::InvalidInput,
            "请求体必须是 JSON 对象",
        ));
    };

    let display_name = object
        .remove("displayName")
        .as_ref()
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| ApiError::new(ApiErrorCode::InvalidInput, "姓名必填"))?
        .to_owned();

    let aliases = string_list(object.remove("aliases"));
    let emails = string_list(object.remove("emails"));
    let timezone = object
        .remove("timezone")
        .as_ref()
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|zone| !zone.is_empty())
        .map_or_else(|| "Asia/Shanghai".to_owned(), str::to_owned);

    Ok(UpsertProfileInput {
        display_name,
        aliases,
        emails,
        timezone,
    })
}

fn string_list(value: Option<Value>) -> Vec<String> {
    match value {
        Some(Value::Array(items)) => items
            .into_iter()
            .filter_map(|item| {
                let item = item.as_str()?.trim();
                if item.is_empty() {
                    None
                } else {
                    Some(item.to_owned())
                }
            })
            .collect(),
        _ => Vec::new(),
    }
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

    #[tokio::test]
    async fn non_array_lists_read_as_empty_and_blank_entries_are_dropped() {
        let server = TestServer::start().await;
        let response = server
            .call(
                "PUT",
                "/api/profile",
                Some(TEST_TOKEN),
                Some(
                    r#"{"displayName":" 李四 ","aliases":"not-an-array","emails":null,"timezone":7}"#,
                ),
            )
            .await;

        assert_eq!(response.status, 200);
        let profile = &response.json()["profile"];
        assert_eq!(profile["displayName"], "李四");
        assert_eq!(profile["aliases"], serde_json::json!([]));
        assert_eq!(profile["emails"], serde_json::json!([]));
        assert_eq!(profile["timezone"], "Asia/Shanghai");
    }
}
