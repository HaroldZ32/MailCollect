//! Onboarding endpoints (API contract §3.3).
//!
//! Both responses are the `InitState` body itself, never the `data`/error
//! wrapper (§1.4.1). The seed-rule side effect on the first completion belongs
//! to the rules lane and does not change this shape.

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use mc_shared::api::UpdateOnboardingInput;
use mc_shared::domain::InitState;
use mc_store::repos::{profile, settings};

use crate::error::{ApiError, ApiJson};
use crate::state::AppState;

use super::rules::{schedule_full_recompute, seeding};

/// Onboarding sub-router.
pub fn router() -> Router<AppState> {
    Router::new().route("/api/onboarding", get(get_onboarding).put(put_onboarding))
}

async fn get_onboarding(State(state): State<AppState>) -> Result<Json<InitState>, ApiError> {
    Ok(Json(state.db.read(settings::get_onboarding)?))
}

async fn put_onboarding(
    State(state): State<AppState>,
    ApiJson(input): ApiJson<UpdateOnboardingInput>,
) -> Result<Json<InitState>, ApiError> {
    let (onboarding, seeded) = state.db.transaction(|tx| {
        let onboarding = settings::update_onboarding(tx, &input)?;
        let seeded = if onboarding.completed || onboarding.skipped {
            seeding::initialize(tx, profile::get(tx)?.as_ref())?
        } else {
            false
        };
        Ok((onboarding, seeded))
    })?;
    if seeded {
        schedule_full_recompute(&state);
    }
    Ok(Json(onboarding))
}

#[cfg(test)]
mod tests {
    use crate::app::test_support::{TEST_TOKEN, TestServer};

    #[tokio::test]
    async fn onboarding_defaults_to_not_started() {
        let server = TestServer::start().await;
        let response = server
            .call("GET", "/api/onboarding", Some(TEST_TOKEN), None)
            .await;

        assert_eq!(response.status, 200);
        assert_eq!(
            response.json(),
            serde_json::json!({"completed": false, "skipped": false})
        );
    }

    #[tokio::test]
    async fn onboarding_is_a_partial_update() {
        let server = TestServer::start().await;

        let completed = server
            .call(
                "PUT",
                "/api/onboarding",
                Some(TEST_TOKEN),
                Some(r#"{"completed":true}"#),
            )
            .await;
        assert_eq!(completed.status, 200);
        assert_eq!(
            completed.json(),
            serde_json::json!({"completed": true, "skipped": false})
        );

        let skipped = server
            .call(
                "PUT",
                "/api/onboarding",
                Some(TEST_TOKEN),
                Some(r#"{"skipped":true}"#),
            )
            .await;
        assert_eq!(
            skipped.json(),
            serde_json::json!({"completed": true, "skipped": true}),
            "an absent field keeps its value"
        );
    }

    #[tokio::test]
    async fn a_non_boolean_flag_is_invalid_input() {
        let server = TestServer::start().await;
        let response = server
            .call(
                "PUT",
                "/api/onboarding",
                Some(TEST_TOKEN),
                Some(r#"{"completed":"yes"}"#),
            )
            .await;

        assert_eq!(response.status, 400);
        assert_eq!(response.json()["error"]["code"], "invalid_input");
    }
}
