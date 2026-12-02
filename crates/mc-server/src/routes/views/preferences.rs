use axum::{Json, extract::State};
use mc_shared::{
    api::m2_mail_actions::{Preferences, PreferencesPatch, PreferencesResponse, ViewFilters},
    error::ApiErrorCode,
};
use mc_store::{db::StoreError, repos::settings};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    error::{ApiError, ApiJson},
    state::AppState,
};

const PREFS_KEY: &str = "m2.views.preferences";

#[derive(Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stored {
    #[serde(flatten)]
    preferences: Preferences,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pinned_filters: Option<ViewFilters>,
}

impl From<Stored> for PreferencesResponse {
    fn from(stored: Stored) -> Self {
        Self {
            preferences: stored.preferences,
            pinned_filters: stored.pinned_filters,
        }
    }
}

fn decode(value: Option<Value>) -> Result<Stored, StoreError> {
    value.map_or_else(
        || Ok(Stored::default()),
        |value| {
            serde_json::from_value(value)
                .map_err(|_| StoreError::Data("invalid mailbox preferences".to_owned()))
        },
    )
}

pub(super) async fn load(
    State(state): State<AppState>,
) -> Result<Json<PreferencesResponse>, ApiError> {
    let response = state
        .db
        .read(|conn| decode(settings::get(conn, PREFS_KEY)?))?;
    Ok(Json(response.into()))
}

pub(super) async fn update(
    State(state): State<AppState>,
    ApiJson(patch): ApiJson<PreferencesPatch>,
) -> Result<Json<PreferencesResponse>, ApiError> {
    let provided_filters = patch
        .pinned_filters
        .map(|filters| {
            filters
                .normalize()
                .ok_or_else(|| ApiError::new(ApiErrorCode::InvalidInput, "固定的筛选条件不能为空"))
        })
        .transpose()?;
    if patch.filter_pinned == Some(false) && provided_filters.is_some() {
        return Err(ApiError::new(
            ApiErrorCode::InvalidInput,
            "取消固定时不能提交筛选条件",
        ));
    }
    let response = state.db.transaction(|tx| {
        let previous = decode(settings::get(tx, PREFS_KEY)?)?;
        let old = previous.preferences;
        let preferences = Preferences {
            layout: patch.layout.unwrap_or(old.layout),
            sort: patch.sort.unwrap_or(old.sort),
            direction: patch.direction.unwrap_or(old.direction),
            filter_pinned: patch.filter_pinned.unwrap_or(old.filter_pinned),
        };
        if !preferences.filter_pinned && provided_filters.is_some() {
            return Err(StoreError::Data("filters require pinning".to_owned()));
        }
        let pinned_filters = if preferences.filter_pinned {
            provided_filters.or_else(|| previous.pinned_filters.clone())
        } else {
            None
        };
        let updated = Stored {
            preferences,
            pinned_filters,
        };
        if updated != previous {
            settings::set_with_summary(tx, PREFS_KEY, &json!(updated), &json!(preferences))?;
        }
        Ok(updated.into())
    })?;
    Ok(Json(response))
}
