//! Installed theme manifests and effective selection (THEMES.md).

#[cfg(test)]
mod tests;

use axum::{
    Json, Router,
    body::to_bytes,
    extract::{Path, Request, State, rejection::PathRejection},
    http::StatusCode,
    routing::{get, put},
};
use mc_shared::{
    error::ApiErrorCode,
    events::ServerEvent,
    themes::{
        ActivateTheme, ActiveTheme, DeleteTheme, MAX_MANIFEST_BYTES, ThemeManifest, ThemeResponse,
        ThemeView, ThemesResponse,
    },
};
use mc_store::repos::themes;

use crate::{
    error::{ApiError, ApiJson},
    state::AppState,
};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/themes", get(list).post(install))
        .route(
            "/api/themes/active",
            put(activate).get(active_item).delete(delete_active_item),
        )
        .route("/api/themes/{id}", get(detail).delete(delete))
}

async fn list(State(state): State<AppState>) -> Result<Json<ThemesResponse>, ApiError> {
    Ok(Json(state.db.read(themes::list)?))
}

fn path(id: Result<Path<String>, PathRejection>) -> Result<String, ApiError> {
    id.map(|Path(id)| id)
        .map_err(|_| ApiError::new(ApiErrorCode::InvalidInput, "主题路径无效"))
}

async fn detail(
    State(state): State<AppState>,
    id: Result<Path<String>, PathRejection>,
) -> Result<Json<ThemeResponse>, ApiError> {
    item(&state, &path(id)?)
}

async fn active_item(State(state): State<AppState>) -> Result<Json<ThemeResponse>, ApiError> {
    item(&state, "active")
}

fn item(state: &AppState, id: &str) -> Result<Json<ThemeResponse>, ApiError> {
    let theme = state.db.read(|conn| themes::get(conn, id))?;
    Ok(Json(ThemeResponse { theme }))
}

async fn install(
    State(state): State<AppState>,
    request: Request,
) -> Result<(StatusCode, Json<ThemeResponse>), ApiError> {
    let json = request
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"));
    if !json {
        return Err(ApiError::new(
            ApiErrorCode::InvalidInput,
            "主题清单需使用 JSON",
        ));
    }
    let bytes = to_bytes(request.into_body(), MAX_MANIFEST_BYTES)
        .await
        .map_err(|_| ApiError::new(ApiErrorCode::InvalidInput, "主题清单无法读取或超过 32 KiB"))?;
    let manifest = ThemeManifest::parse_import(&bytes)
        .map_err(|message| ApiError::new(ApiErrorCode::InvalidInput, message))?;
    let active = state.db.transaction(|tx| {
        themes::install(tx, &manifest)?;
        themes::effective_id(tx)
    })?;
    publish(&state, active);
    Ok((
        StatusCode::CREATED,
        Json(ThemeResponse {
            theme: ThemeView {
                manifest,
                built_in: false,
            },
        }),
    ))
}

async fn activate(
    State(state): State<AppState>,
    ApiJson(input): ApiJson<ActivateTheme>,
) -> Result<Json<ActiveTheme>, ApiError> {
    let active_id = input.theme_id;
    if state
        .db
        .transaction(|tx| themes::activate(tx, &active_id))?
    {
        publish(&state, active_id.clone());
    }
    Ok(Json(ActiveTheme { active_id }))
}

async fn delete(
    State(state): State<AppState>,
    id: Result<Path<String>, PathRejection>,
) -> Result<Json<DeleteTheme>, ApiError> {
    remove(&state, &path(id)?)
}

async fn delete_active_item(State(state): State<AppState>) -> Result<Json<DeleteTheme>, ApiError> {
    remove(&state, "active")
}

fn remove(state: &AppState, id: &str) -> Result<Json<DeleteTheme>, ApiError> {
    let active_id = state.db.transaction(|tx| themes::delete(tx, id))?;
    publish(state, active_id.clone());
    Ok(Json(DeleteTheme {
        ok: true,
        active_id,
    }))
}

pub(super) fn publish(state: &AppState, active_id: String) {
    state
        .events
        .publish(ServerEvent::ThemesChanged { active_id });
}
