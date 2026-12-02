//! Settings endpoints (API contract §3.4, D2).
//!
//! `GET` always returns the complete default-filled object; `PUT` accepts a
//! partial object, rejects unknown keys and the read-only `schemaVersion`, and
//! returns the merged object.

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use mc_shared::api::{AppSettings, SettingsResponse, UpdateSettingsInput};
use mc_shared::error::ApiErrorCode;
use mc_store::repos::{remote_content, settings, themes};
use serde_json::{Map, Value};

use crate::error::{ApiError, ApiJson};
use crate::state::AppState;

/// Settings sub-router.
pub fn router() -> Router<AppState> {
    Router::new().route("/api/settings", get(get_settings).put(put_settings))
}

async fn get_settings(State(state): State<AppState>) -> Result<Json<SettingsResponse>, ApiError> {
    let stored = state.db.read(settings::load)?;
    Ok(Json(SettingsResponse {
        settings: to_settings(stored)?,
    }))
}

async fn put_settings(
    State(state): State<AppState>,
    ApiJson(input): ApiJson<UpdateSettingsInput>,
) -> Result<Json<SettingsResponse>, ApiError> {
    let mut patch = to_patch(input)?;
    let (merged, invalidation, theme_change) = state.db.transaction(|tx| {
        let prior_theme = themes::effective_id(tx)?;
        let key = remote_content::DEFAULT_KEY;
        if patch.get(key).and_then(Value::as_str) == Some("block")
            && settings::get(tx, key)?.is_none()
        {
            patch.remove(key);
        }
        let prior = remote_content::revision(tx)?;
        let theme_value = patch.get("themeId");
        let same_theme_value =
            theme_value.is_some() && settings::get(tx, "themeId")?.as_ref() == theme_value;
        let merged = settings::update(tx, &patch)?;
        if let Some(value) = theme_value
            && let Some(id) = value.as_str()
            && themes::confirm_selection(tx, id)?
            && same_theme_value
        {
            settings::set(tx, "themeId", value)?;
        }
        let next = remote_content::revision(tx)?;
        let next_theme = themes::effective_id(tx)?;
        Ok((
            merged,
            (prior != next).then_some(next),
            (prior_theme != next_theme).then_some(next_theme),
        ))
    })?;
    if let Some(revision) = invalidation {
        super::remote_content::invalidate(&state, &revision);
    }
    if let Some(active) = theme_change {
        super::themes::publish(&state, active);
    }
    Ok(Json(SettingsResponse {
        settings: to_settings(merged)?,
    }))
}

/// Converts a partial input into exactly the keys the request carries: absent
/// options serialise as `null` and are dropped, so only real changes are
/// validated and written.
fn to_patch(input: UpdateSettingsInput) -> Result<Map<String, Value>, ApiError> {
    let value = serde_json::to_value(input)
        .map_err(|_| ApiError::new(ApiErrorCode::Internal, "服务端内部错误"))?;
    let Value::Object(mut patch) = value else {
        return Err(ApiError::new(ApiErrorCode::Internal, "服务端内部错误"));
    };
    patch.retain(|_, value| !value.is_null());
    Ok(patch)
}

/// Builds the complete response object from the stored/default-filled map.
fn to_settings(stored: Map<String, Value>) -> Result<AppSettings, ApiError> {
    serde_json::from_value(Value::Object(stored))
        .map_err(|_| ApiError::new(ApiErrorCode::Internal, "设置数据损坏"))
}

#[cfg(test)]
mod tests {
    use crate::app::test_support::{TEST_TOKEN, TestServer};

    fn defaults() -> serde_json::Value {
        serde_json::json!({
            "settings": {
                "schemaVersion": 1,
                "themeId": "default",
                "notificationsEnabled": true,
                "notificationSound": true,
                "remoteContentDefault": "block",
                "htmlComposeDefault": false
            }
        })
    }

    #[tokio::test]
    async fn defaults_are_complete_and_untouched_by_a_read() {
        let server = TestServer::start().await;
        let response = server
            .call("GET", "/api/settings", Some(TEST_TOKEN), None)
            .await;

        assert_eq!(response.status, 200);
        assert_eq!(response.json(), defaults());
    }

    #[tokio::test]
    async fn a_partial_update_merges_and_returns_the_full_object() {
        let server = TestServer::start().await;
        let response = server
            .call(
                "PUT",
                "/api/settings",
                Some(TEST_TOKEN),
                Some(r#"{"themeId":"dark","notificationsEnabled":false}"#),
            )
            .await;

        assert_eq!(response.status, 200);
        let settings = &response.json()["settings"];
        assert_eq!(settings["themeId"], "dark");
        assert_eq!(settings["notificationsEnabled"], false);
        assert_eq!(
            settings["notificationSound"], true,
            "absent key keeps its default"
        );
        assert_eq!(settings["schemaVersion"], 1);
    }

    #[tokio::test]
    async fn schema_version_and_unknown_keys_are_rejected() {
        let server = TestServer::start().await;
        for body in [
            r#"{"schemaVersion":2}"#,
            r#"{"bogus":true}"#,
            r#"{"remoteContentDefault":"sometimes"}"#,
        ] {
            let response = server
                .call("PUT", "/api/settings", Some(TEST_TOKEN), Some(body))
                .await;
            assert_eq!(response.status, 400, "{body}");
            assert_eq!(response.json()["error"]["code"], "invalid_input", "{body}");
        }
    }

    #[tokio::test]
    async fn an_empty_object_is_allowed_but_an_empty_body_is_not() {
        let server = TestServer::start().await;

        let empty_object = server
            .call("PUT", "/api/settings", Some(TEST_TOKEN), Some("{}"))
            .await;
        assert_eq!(empty_object.status, 200);
        assert_eq!(empty_object.json(), defaults());

        let empty_body = server
            .call("PUT", "/api/settings", Some(TEST_TOKEN), None)
            .await;
        assert_eq!(empty_body.status, 400);
        assert_eq!(empty_body.json()["error"]["code"], "invalid_input");
    }
}
