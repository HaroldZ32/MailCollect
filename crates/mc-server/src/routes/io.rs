//! EML routes. Original MIME bytes only leave the download endpoints.

mod export;
mod import;
mod local;
mod mbox;
mod profile;
pub(super) mod streams;
mod vcard;

use axum::{
    Router,
    extract::DefaultBodyLimit,
    routing::{get, post},
};
use mc_shared::error::ApiErrorCode;

use crate::{error::ApiError, state::AppState};

pub(crate) use local::local_raw_body;

pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/api/io/profile",
            get(profile::download)
                .post(profile::restore)
                .layer(DefaultBodyLimit::max(streams::MAX_REQUEST)),
        )
        .route(
            "/api/io/eml",
            post(import::upload).layer(DefaultBodyLimit::max(import::MAX_REQUEST)),
        )
        .route("/api/io/eml/export", post(export::batch))
        .route(
            "/api/io/mbox",
            post(mbox::upload).layer(DefaultBodyLimit::max(streams::MAX_REQUEST)),
        )
        .route("/api/io/mbox/export", post(mbox::download))
        .route(
            "/api/io/vcard",
            get(vcard::download)
                .post(vcard::upload)
                .layer(DefaultBodyLimit::max(streams::MAX_REQUEST)),
        )
        .route("/api/messages/{id}/eml", get(export::single))
        .route("/api/messages/{id}/local", get(local::detail))
        .route(
            "/api/messages/{id}/local/attachments",
            get(local::list_attachments),
        )
        .route(
            "/api/messages/{id}/local/attachments/{attachment}",
            get(local::download),
        )
}

fn not_found() -> ApiError {
    ApiError::new(ApiErrorCode::NotFound, "邮件、目录或附件不存在")
}

fn unavailable() -> ApiError {
    ApiError::new(ApiErrorCode::UpstreamError, "无法取得完整邮件原件")
}
