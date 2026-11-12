//! Router assembly for the local HTTP API.

use axum::Router;

use crate::routes;
use crate::state::AppState;

/// Builds the application router with `state` attached.
pub fn router(state: AppState) -> Router {
    routes::router().with_state(state)
}
