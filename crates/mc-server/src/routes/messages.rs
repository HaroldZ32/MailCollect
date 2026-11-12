//! Message list, detail and mutation endpoints.

use axum::Router;

use crate::state::AppState;

/// Sub-router mounted under the API prefix; the owning lane adds the handlers.
pub fn router() -> Router<AppState> {
    Router::new()
}
