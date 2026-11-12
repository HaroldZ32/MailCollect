//! Health probe endpoint.

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;

use crate::state::AppState;

/// Payload returned by `GET /api/health`.
#[derive(Debug, Serialize)]
pub struct HealthResponse {
    /// Liveness marker; `ok` while the process serves requests.
    pub status: &'static str,
    /// Binary version taken from the crate metadata.
    pub version: &'static str,
    /// Whether the configured data directory exists.
    pub storage: &'static str,
}

/// Health sub-router.
pub fn router() -> Router<AppState> {
    Router::new().route("/api/health", get(health))
}

async fn health(State(state): State<AppState>) -> Json<HealthResponse> {
    let storage = if state.data_dir.is_dir() {
        "ready"
    } else {
        "missing"
    };

    Json(HealthResponse {
        status: "ok",
        version: env!("CARGO_PKG_VERSION"),
        storage,
    })
}
