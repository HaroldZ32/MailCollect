use axum::{
    Json,
    body::Body,
    extract::{Path, State},
    http::Response,
};
use jiff::Timestamp;
use mc_mail::{
    mime::{parse_message, sanitize_html},
    types::{AttachmentData, AttachmentInfo, MessageBody as RawBody},
};
use mc_shared::{
    api::{AttachmentListResponse, MessageDetailResponse},
    domain::MessageBody,
};
use mc_store::repos::{attachments, eml, mail::MessageDetail};

use super::{not_found, unavailable};
use crate::routes::{
    attachments::{download_response, visible_attachments},
    messages::{folder_path, load_message},
};
use crate::{error::ApiError, state::AppState};

fn is_local(stored: &MessageDetail) -> bool {
    stored.message.remote_key.starts_with(eml::PREFIX)
}

/// The policy planner needs decoded, original HTML. The local HTTP endpoint sanitizes it below.
pub(crate) fn local_raw_body(
    state: &AppState,
    stored: &MessageDetail,
) -> Result<Option<RawBody>, ApiError> {
    if !is_local(stored) {
        return Ok(None);
    }
    let raw = state
        .db
        .read(|conn| eml::get_raw(conn, &stored.message.id))?
        .ok_or_else(unavailable)?;
    let parsed = parse_message(&raw).map_err(|_| unavailable())?;
    let sent_at = mc_shared::time::parse_instant(&stored.message.sent_at)
        .ok()
        .or(parsed.date)
        .unwrap_or_else(Timestamp::now);
    Ok(Some(RawBody {
        id: stored.message.id.clone(),
        folder_id: stored.message.folder_id.clone(),
        subject: parsed.subject,
        from_name: parsed.from_name,
        from_email: parsed.from_email,
        to: parsed.to,
        cc: parsed.cc,
        sent_at,
        received_at: None,
        is_read: stored.is_read,
        attachments: attachment_infos(state, &stored.message.id)?,
        text: parsed.text,
        html: parsed.html,
    }))
}

pub(super) async fn detail(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<MessageDetailResponse>, ApiError> {
    let stored = load_message(&state, &id)?;
    let raw = local_raw_body(&state, &stored)?.ok_or_else(not_found)?;
    let sanitized = raw
        .html
        .as_deref()
        .map(sanitize_html)
        .filter(|html| !html.is_empty())
        .map(|html| html.html);
    let sender_blocked = state.db.read(|conn| {
        mc_store::repos::junk::blocked(conn, &stored.message.account_id, &stored.message.from_email)
    })?;
    Ok(Json(MessageDetailResponse {
        message: stored.message.to_raw_email(),
        folder: folder_path(&stored).to_owned(),
        is_read: stored.is_read,
        is_junk: Some(stored.message.is_junk),
        sender_blocked: Some(sender_blocked),
        category_ids: stored.category_ids,
        reply_to: stored.message.reply_to,
        body: MessageBody {
            text: raw.text,
            html: sanitized,
        },
        attachments: visible_attachments(raw.attachments),
    }))
}

pub(super) async fn list_attachments(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<AttachmentListResponse>, ApiError> {
    if !is_local(&load_message(&state, &id)?) {
        return Err(not_found());
    }
    Ok(Json(AttachmentListResponse {
        items: visible_attachments(attachment_infos(&state, &id)?),
    }))
}

fn attachment_infos(state: &AppState, id: &str) -> Result<Vec<AttachmentInfo>, ApiError> {
    Ok(state
        .db
        .read(|conn| attachments::list(conn, id, true))?
        .into_iter()
        .map(|row| AttachmentInfo {
            id: row.id,
            filename: row.filename,
            mime_type: row.mime_type,
            size: row.size_bytes,
            inline: (row.disposition == attachments::Disposition::Inline),
        })
        .collect())
}

pub(super) async fn download(
    State(state): State<AppState>,
    Path((id, attachment)): Path<(String, String)>,
) -> Result<Response<Body>, ApiError> {
    if !is_local(&load_message(&state, &id)?) {
        return Err(not_found());
    }
    let row = state
        .db
        .read(|conn| attachments::get(conn, &attachment))?
        .filter(|row| row.message_id == id && row.disposition != attachments::Disposition::Inline)
        .ok_or_else(not_found)?;
    download_response(AttachmentData {
        info: AttachmentInfo {
            id: row.id,
            filename: row.filename,
            mime_type: row.mime_type,
            size: row.size_bytes,
            inline: false,
        },
        content: row.data.ok_or_else(unavailable)?,
    })
}
