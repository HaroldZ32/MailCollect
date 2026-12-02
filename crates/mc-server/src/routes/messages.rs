//! Message details and mailbox mutations (API contract §5.3, §5.6–5.9).

mod actions;
mod bulk;
pub(crate) mod junk;

use std::sync::Arc;

use axum::extract::{Path, State, rejection::PathRejection};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use mc_mail::errors::{MailError, MailErrorCode};
use mc_mail::mime::{sanitize_html, strip_quoted};
use mc_mail::types::{MailSource, MessageBody as RemoteBody, MessageRef};
use mc_shared::api::MessageDetailResponse;
use mc_shared::domain::MessageBody;
use mc_shared::error::ApiErrorCode;
use mc_shared::events::{ErrorEventData, ServerEvent};
use mc_store::repos::mail::{self, MessageDetail, MessageLocator};

use crate::error::ApiError;
use crate::state::AppState;

use super::accounts::source_for_account;
use super::attachments::visible_attachments;

/// Message detail and action routes. The collection GET is in `search`.
pub fn router() -> Router<AppState> {
    Router::new()
        .merge(junk::router())
        .route(
            "/api/messages/{id}",
            get(detail).patch(actions::set_read).delete(actions::delete),
        )
        .route("/api/messages/{id}/move", post(actions::move_message))
        .route("/api/messages/{id}/flag", patch(bulk::flag))
        .route("/api/messages/bulk", post(bulk::execute))
}

pub(super) fn missing_message() -> ApiError {
    ApiError::new(ApiErrorCode::NotFound, "邮件不存在")
}

pub(super) fn invalid_path(_: PathRejection) -> ApiError {
    ApiError::new(ApiErrorCode::InvalidInput, "路径参数不合法")
}

pub(super) fn load_message(state: &AppState, id: &str) -> Result<MessageDetail, ApiError> {
    state
        .db
        .read(|conn| mail::detail(conn, id))?
        .ok_or_else(missing_message)
}

async fn lock_message(
    state: &AppState,
    id: &str,
) -> Result<(tokio::sync::OwnedMutexGuard<()>, MessageDetail), ApiError> {
    let account = load_message(state, id)?.message.account_id;
    let guard = state.services.lock_folders(&account).await;
    Ok((guard, load_message(state, id)?))
}

pub(super) fn folder_path(detail: &MessageDetail) -> &str {
    detail.folder.as_deref().unwrap_or("INBOX")
}

pub(super) fn reference(detail: &MessageDetail) -> Option<MessageRef> {
    let message = &detail.message;
    if message.remote_key.starts_with(mc_store::repos::eml::PREFIX) {
        return None;
    }
    match message.move_locator() {
        Some(MessageLocator::Unresolved) => return None,
        Some(MessageLocator::Resolved { id, folder_id }) => {
            return Some(MessageRef { id, folder_id });
        }
        None => {}
    }
    if let Some(key) = message.remote_key.strip_prefix("imap:") {
        let (identity, uid) = key.rsplit_once(':')?;
        let (folder, _) = identity.rsplit_once(':')?;
        if folder != folder_path(detail) {
            return None;
        }
        return Some(MessageRef::in_folder(uid, folder));
    }
    let (protocol, id) = message.remote_key.split_once(':')?;
    match protocol {
        "pop3" | "graph" | "ews" if !id.trim().is_empty() => Some(MessageRef::new(id)),
        _ => None,
    }
}

pub(super) fn remote_error(error: &MailError) -> ApiError {
    match error.code() {
        MailErrorCode::Auth => {
            ApiError::new(ApiErrorCode::Unauthorized, "邮件账号认证失败，请重新登录")
        }
        _ => ApiError::new(ApiErrorCode::UpstreamError, "邮件服务器操作失败"),
    }
}

pub(super) fn unsupported(error: &MailError) -> bool {
    matches!(
        error.code(),
        MailErrorCode::Unsupported | MailErrorCode::NotSupported
    )
}

pub(super) struct OpenMail {
    pub(super) source: Arc<dyn MailSource>,
    temporary: bool,
}

impl OpenMail {
    pub(super) fn open(state: &AppState, account_id: &str) -> Result<Self, ApiError> {
        if let Some(source) = state.services.mail_source(account_id) {
            return Ok(Self {
                source,
                temporary: false,
            });
        }
        let source = source_for_account(state, account_id).map_err(|error| {
            if error.code() == ApiErrorCode::Unauthorized {
                ApiError::new(ApiErrorCode::Unauthorized, "邮件账号认证失败，请重新登录")
            } else {
                ApiError::new(ApiErrorCode::UpstreamError, "当前没有可用的邮件服务器连接")
            }
        })?;
        Ok(Self {
            source,
            temporary: true,
        })
    }

    pub(super) async fn close(self) {
        if self.temporary
            && let Err(error) = self.source.close().await
        {
            tracing::debug!(code = ?error.code(), "closing temporary mail adapter failed");
        }
    }
}

pub(super) fn require_reference(detail: &MessageDetail) -> Result<MessageRef, ApiError> {
    reference(detail).ok_or_else(|| {
        ApiError::new(
            ApiErrorCode::UpstreamError,
            "邮件的服务器位置不可用，请重新同步",
        )
    })
}

pub(super) async fn remote_body(
    state: &AppState,
    stored: &MessageDetail,
) -> Result<RemoteBody, ApiError> {
    let reference = require_reference(stored)?;
    let remote = OpenMail::open(state, &stored.message.account_id)?;
    let result = remote.source.get_message(reference).await;
    remote.close().await;
    result.map_err(|error| remote_error(&error))
}

async fn detail(
    State(state): State<AppState>,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<MessageDetailResponse>, ApiError> {
    let Path(id) = path.map_err(invalid_path)?;
    let stored = load_message(&state, &id)?;
    let mut body = MessageBody {
        text: stored.body.text.clone(),
        html: None,
    };
    let protected = state
        .db
        .read(|conn| mc_store::repos::eml::get_raw(conn, &id))?
        .is_some_and(|raw| {
            mc_mail::security::inspect(&raw).encryption != mc_shared::security::Encryption::None
        });
    let attachments = if protected {
        body.text.clear();
        Vec::new()
    } else {
        match remote_body(&state, &stored).await {
            Ok(remote) => {
                if body.text.trim().is_empty() {
                    body.text = strip_quoted(&remote.text);
                }
                body.html = remote.html.as_deref().and_then(|raw| {
                    let sanitized = sanitize_html(raw);
                    (!sanitized.is_empty()).then_some(sanitized.html)
                });
                visible_attachments(remote.attachments)
            }
            Err(error) => {
                state.events.publish(ServerEvent::Error(ErrorEventData {
                    message: error.message().to_owned(),
                }));
                Vec::new()
            }
        }
    };
    let sender_blocked = state.db.read(|conn| {
        mc_store::repos::junk::blocked(conn, &stored.message.account_id, &stored.message.from_email)
    })?;
    Ok(Json(MessageDetailResponse {
        message: stored.message.to_raw_email(),
        reply_to: stored.message.reply_to.clone(),
        body,
        attachments,
        folder: folder_path(&stored).to_owned(),
        is_read: stored.is_read,
        is_junk: Some(stored.message.is_junk),
        sender_blocked: Some(sender_blocked),
        category_ids: stored.category_ids,
    }))
}

#[cfg(test)]
#[path = "../../tests/http/mail_routes.rs"]
mod http_tests;
