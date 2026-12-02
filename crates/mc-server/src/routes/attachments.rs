//! Attachment metadata and download endpoints (API contract §5.4–5.5).

use std::fmt::Write;

use axum::body::Body;
use axum::extract::{Path, State, rejection::PathRejection};
use axum::http::{Response, header};
use axum::routing::get;
use axum::{Json, Router};
use mc_mail::types::{AttachmentData, AttachmentInfo};
use mc_shared::api::AttachmentListResponse;
use mc_shared::domain::AttachmentMeta;
use mc_shared::error::ApiErrorCode;

use crate::error::ApiError;
use crate::state::AppState;

use super::messages::{OpenMail, invalid_path, load_message, remote_error, require_reference};

/// Attachment sub-router mounted by the server.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/messages/{id}/attachments", get(list))
        .route(
            "/api/messages/{id}/attachments/{attachment_id}",
            get(download),
        )
}

pub(super) fn visible_attachments(attachments: Vec<AttachmentInfo>) -> Vec<AttachmentMeta> {
    attachments
        .into_iter()
        .filter(|info| !info.inline)
        .map(|info| AttachmentMeta {
            id: info.id,
            filename: info.filename,
            mime_type: info.mime_type,
            size: info.size,
        })
        .collect()
}

async fn list(
    State(state): State<AppState>,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<AttachmentListResponse>, ApiError> {
    let Path(id) = path.map_err(invalid_path)?;
    let stored = load_message(&state, &id)?;
    let reference = require_reference(&stored)?;
    let remote = OpenMail::open(&state, &stored.message.account_id)?;
    let result = remote.source.get_message(reference).await;
    remote.close().await;
    let message = result.map_err(|error| remote_error(&error))?;
    Ok(Json(AttachmentListResponse {
        items: visible_attachments(message.attachments),
    }))
}

async fn download(
    State(state): State<AppState>,
    path: Result<Path<(String, String)>, PathRejection>,
) -> Result<Response<Body>, ApiError> {
    let Path((id, attachment_id)) = path.map_err(invalid_path)?;
    let stored = load_message(&state, &id)?;
    let reference = require_reference(&stored)?;
    let remote = OpenMail::open(&state, &stored.message.account_id)?;
    let result = async {
        let message = remote
            .source
            .get_message(reference.clone())
            .await
            .map_err(|error| remote_error(&error))?;
        if !message
            .attachments
            .iter()
            .any(|info| info.id == attachment_id)
        {
            return Err(ApiError::new(
                ApiErrorCode::NotFound,
                "附件不存在或不属于这封邮件",
            ));
        }
        remote
            .source
            .get_attachment(reference, &attachment_id)
            .await
            .map_err(|error| remote_error(&error))
    }
    .await;
    remote.close().await;
    download_response(result?)
}

pub(super) fn download_response(data: AttachmentData) -> Result<Response<Body>, ApiError> {
    let name = content_disposition(&data.info.filename)
        .map_err(|_| ApiError::new(ApiErrorCode::Internal, "无法生成附件下载响应"))?;
    Response::builder()
        .header(header::CONTENT_TYPE, safe_mime(&data.info.mime_type))
        .header(header::CONTENT_DISPOSITION, name)
        .header(header::CONTENT_LENGTH, data.content.len())
        .header(header::CACHE_CONTROL, "private, no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Body::from(data.content))
        .map_err(|_| ApiError::new(ApiErrorCode::Internal, "无法生成附件下载响应"))
}

fn safe_mime(mime: &str) -> String {
    let normalized = mime
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match normalized.as_str() {
        "application/pdf"
        | "application/zip"
        | "application/json"
        | "application/msword"
        | "application/vnd.ms-excel"
        | "application/vnd.ms-powerpoint"
        | "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
        | "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
        | "application/vnd.openxmlformats-officedocument.presentationml.presentation"
        | "image/avif"
        | "image/bmp"
        | "image/gif"
        | "image/jpeg"
        | "image/png"
        | "image/tiff"
        | "image/webp"
        | "message/rfc822"
        | "text/calendar"
        | "text/csv"
        | "text/markdown"
        | "text/plain" => normalized,
        _ => "application/octet-stream".to_owned(),
    }
}

pub(super) fn content_disposition(filename: &str) -> Result<String, std::fmt::Error> {
    let safe: String = filename
        .trim()
        .chars()
        .map(|character| {
            if character.is_control() || matches!(character, '"' | '\\' | '/') {
                '_'
            } else {
                character
            }
        })
        .collect();
    let safe = if safe.is_empty() { "attachment" } else { &safe };
    let fallback: String = safe
        .chars()
        .map(|character| if character.is_ascii() { character } else { '_' })
        .collect();
    let mut value = format!("attachment; filename=\"{fallback}\"; filename*=UTF-8''");
    for byte in safe.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~!#$&+^`|".contains(&byte) {
            value.push(char::from(byte));
        } else {
            write!(&mut value, "%{byte:02X}")?;
        }
    }
    Ok(value)
}
