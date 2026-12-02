use axum::{
    Json, Router,
    body::Body,
    extract::{Path, State},
    http::Response,
    routing::{get, post},
};
use mc_mail::{
    mime::{parse_message, sanitize_html},
    security::{self, Protection},
    types::{AttachmentData, AttachmentInfo},
};
use mc_shared::{
    domain::{AttachmentMeta, MessageBody},
    error::ApiErrorCode,
    security::{Encryption, KeyScheme, MailScheme, MailSecurity, OpenSecurityResponse},
};
use mc_store::repos::{eml, keys, mail::MessageDetail};

use super::{conflict, operation, ready, session};
use crate::{
    error::ApiError,
    routes::{
        attachments::download_response,
        messages::{OpenMail, load_message, require_reference},
    },
    state::AppState,
};

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/api/messages/{id}/security", get(status))
        .route("/api/messages/{id}/security/open", post(open))
        .route(
            "/api/messages/{id}/security/attachments/{attachment}",
            get(attachment),
        )
}

async fn original(state: &AppState, stored: &MessageDetail) -> Result<Option<Vec<u8>>, ApiError> {
    if let Some(raw) = state
        .db
        .read(|conn| eml::get_raw(conn, &stored.message.id))?
    {
        return Ok(Some(raw));
    }
    let Ok(reference) = require_reference(stored) else {
        return Ok(None);
    };
    let remote = OpenMail::open(state, &stored.message.account_id)?;
    let result = remote
        .source
        .get_raw_message(reference, stored.message.uid_validity)
        .await;
    remote.close().await;
    match result {
        Ok(raw) => Ok(Some(raw)),
        Err(error) if crate::routes::messages::unsupported(&error) => Ok(None),
        Err(error) => Err(crate::routes::messages::remote_error(&error)),
    }
}

async fn inspect(state: &AppState, id: &str, may_decrypt: bool) -> Result<Protection, ApiError> {
    let stored = load_message(state, id)?;
    let Some(raw) = original(state, &stored).await? else {
        return Ok(Protection {
            state: MailSecurity::default(),
            clear: None,
        });
    };
    let scheme = match security::inspect(&raw).scheme {
        MailScheme::Pgp => KeyScheme::Pgp,
        MailScheme::Smime => KeyScheme::Smime,
        MailScheme::None => {
            return Ok(Protection {
                state: MailSecurity::default(),
                clear: None,
            });
        }
    };
    let rows = state.db.read(|conn| keys::list(conn, scheme))?;
    let public: Vec<_> = rows.iter().map(|row| row.public.clone()).collect();
    let private: Vec<_> = rows
        .iter()
        .filter(|row| row.view.has_private)
        .map(|row| row.public.clone())
        .collect();
    let mut unlocked = Vec::new();
    if may_decrypt {
        for row in rows.into_iter().filter(|row| row.view.has_private) {
            match ready(state, row) {
                Ok(key) => unlocked.push(key),
                Err(error) if error.status() == axum::http::StatusCode::CONFLICT => {}
                Err(error) => return Err(error),
            }
        }
    }
    operation(move || {
        let material = unlocked
            .iter()
            .map(|key| key.material())
            .collect::<Vec<_>>();
        security::open(&raw, &public, &material, &private)
    })
    .await
}

async fn status(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<MailSecurity>, ApiError> {
    Ok(Json(inspect(&state, &id, false).await?.state))
}

async fn open(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response<Body>, ApiError> {
    let result = inspect(&state, &id, true).await?;
    let current = session(&state);
    *current
        .opened
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) =
        (result.state.encryption == Encryption::Decrypted).then_some(id);
    let mut response = OpenSecurityResponse {
        security: result.state,
        body: None,
        attachments: Vec::new(),
    };
    if let Some(raw) = result.clear {
        let parsed = parse_message(&raw).map_err(|_| conflict("无法解析受保护邮件"))?;
        response.body = Some(MessageBody {
            text: parsed.text,
            html: parsed
                .html
                .as_deref()
                .map(sanitize_html)
                .filter(|html| !html.is_empty())
                .map(|html| html.html),
        });
        response.attachments = parsed
            .attachments
            .into_iter()
            .enumerate()
            .filter(|(_, part)| !part.inline)
            .map(|(index, part)| AttachmentMeta {
                id: index.to_string(),
                filename: part.filename,
                mime_type: part.mime_type,
                size: part.data.len() as u64,
            })
            .collect();
    }
    let body = serde_json::to_vec(&response).map_err(|_| conflict("无法生成安全状态响应"))?;
    Response::builder()
        .header("content-type", "application/json")
        .header("cache-control", "private, no-store")
        .body(Body::from(body))
        .map_err(|_| conflict("无法生成安全状态响应"))
}

async fn attachment(
    State(state): State<AppState>,
    Path((id, attachment)): Path<(String, String)>,
) -> Result<Response<Body>, ApiError> {
    if session(&state)
        .opened
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_deref()
        != Some(id.as_str())
    {
        return Err(conflict("请先打开该加密邮件"));
    }
    let result = inspect(&state, &id, true).await?;
    if result.state.encryption != Encryption::Decrypted {
        return Err(conflict("请先解锁并打开加密邮件"));
    }
    let not_found = || ApiError::new(ApiErrorCode::NotFound, "附件不属于这封邮件");
    let raw = result.clear.ok_or_else(not_found)?;
    let index = attachment.parse::<usize>().map_err(|_| not_found())?;
    let part = parse_message(&raw)
        .map_err(|_| not_found())?
        .attachments
        .into_iter()
        .nth(index)
        .filter(|part| !part.inline)
        .ok_or_else(not_found)?;
    download_response(AttachmentData {
        info: AttachmentInfo {
            id: attachment,
            filename: part.filename,
            mime_type: part.mime_type,
            size: part.data.len() as u64,
            inline: false,
        },
        content: part.data,
    })
}
