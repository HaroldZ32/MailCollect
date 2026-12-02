//! Health probe endpoint (API contract §3.1).
//!
//! The only unauthenticated route. It performs reads only (no writes) and
//! always reports `ok` plus the frozen compatibility fields `status` and
//! `dbPath` (§10 D12).

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use mc_shared::api::HealthResponse;
use mc_store::repos::{accounts, profile};

use crate::error::ApiError;
use crate::state::AppState;

/// Health sub-router.
pub fn router() -> Router<AppState> {
    Router::new().route("/api/health", get(health))
}

async fn health(State(state): State<AppState>) -> Result<Json<HealthResponse>, ApiError> {
    let (has_profile, account_count) = state.db.read(|conn| {
        let has_profile = profile::exists(conn)?;
        let account_count = accounts::count(conn)?;
        Ok((has_profile, account_count))
    })?;

    Ok(Json(HealthResponse {
        ok: true,
        status: "ok".to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        db_path: "sqlite".to_owned(),
        has_profile,
        account_count,
    }))
}
