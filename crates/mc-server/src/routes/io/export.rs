use std::collections::HashSet;
use std::io::Write;

use axum::{
    body::Body,
    extract::{Path, State},
    http::{Response, header},
};
use mc_shared::{api::EmlExportInput, error::ApiErrorCode};
use mc_store::repos::{eml, mail::MessageDetail};
use uuid::Uuid;

use super::unavailable;
use crate::routes::{
    attachments::content_disposition,
    messages::{OpenMail, load_message, require_reference},
};
use crate::{
    error::{ApiError, ApiJson},
    state::AppState,
};

const ORIGINAL: &str = "original";
const SOURCE_HEADER: &str = "x-mailcollect-eml-source";

pub(super) struct Document {
    name: String,
    pub(super) bytes: Vec<u8>,
}

pub(super) async fn document(
    state: &AppState,
    message: &MessageDetail,
) -> Result<Document, ApiError> {
    let bytes = match state
        .db
        .read(|conn| eml::get_raw(conn, &message.message.id))?
    {
        Some(bytes) => bytes,
        None => {
            let reference = require_reference(message).map_err(|_| unavailable())?;
            let connection =
                OpenMail::open(state, &message.message.account_id).map_err(|_| unavailable())?;
            let result = connection
                .source
                .get_raw_message(reference, message.message.uid_validity)
                .await;
            connection.close().await;
            let bytes = result.map_err(|_| unavailable())?;
            if bytes.is_empty() {
                return Err(unavailable());
            }
            // A stripped cached body or provider metadata cannot reconstruct an RFC 5322 original.
            bytes
        }
    };
    let base: String = message.message.subject.trim().chars().take(120).collect();
    let name = if base.is_empty() {
        "message.eml".to_owned()
    } else {
        format!("{base}.eml")
    };
    Ok(Document { name, bytes })
}

pub(super) async fn single(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response<Body>, ApiError> {
    let file = document(&state, &load_message(&state, &id)?).await?;
    let name = disposition(&file.name)?;
    response("message/rfc822", &name, Some(ORIGINAL), file.bytes)
}

pub(super) async fn batch(
    State(state): State<AppState>,
    ApiJson(input): ApiJson<EmlExportInput>,
) -> Result<Response<Body>, ApiError> {
    if input.ids.is_empty()
        || input.ids.len() > 256
        || input.ids.iter().any(|id| id.trim().is_empty())
    {
        return Err(ApiError::new(
            ApiErrorCode::InvalidInput,
            "请选择 1 至 256 封邮件",
        ));
    }
    let mut seen = HashSet::new();
    let messages = input
        .ids
        .iter()
        .filter(|id| seen.insert(id.as_str()))
        .map(|id| load_message(&state, id))
        .collect::<Result<Vec<_>, _>>()?;
    let boundary = format!("mc-eml-{}", Uuid::new_v4().simple());
    let mut bytes = Vec::new();
    for message in messages {
        let file = document(&state, &message).await?;
        let name = disposition(&file.name)?;
        write!(bytes,"--{boundary}\r\nContent-Type: message/rfc822\r\nContent-Disposition: {name}\r\nX-MailCollect-Eml-Source: {ORIGINAL}\r\n\r\n").map_err(|_| internal())?;
        bytes.extend(file.bytes);
        bytes.extend_from_slice(b"\r\n");
    }
    write!(bytes, "--{boundary}--\r\n").map_err(|_| internal())?;
    response(
        &format!("multipart/mixed; boundary={boundary}"),
        &disposition("messages.mime")?,
        None,
        bytes,
    )
}

fn disposition(name: &str) -> Result<String, ApiError> {
    content_disposition(name).map_err(|_| internal())
}

fn internal() -> ApiError {
    ApiError::new(ApiErrorCode::Internal, "无法生成 EML 下载响应")
}

fn response(
    kind: &str,
    disposition: &str,
    source: Option<&str>,
    bytes: Vec<u8>,
) -> Result<Response<Body>, ApiError> {
    let mut response = Response::builder()
        .header(header::CONTENT_TYPE, kind)
        .header(header::CONTENT_DISPOSITION, disposition)
        .header(header::CONTENT_LENGTH, bytes.len())
        .header(header::CACHE_CONTROL, "private, no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    if let Some(source) = source {
        response = response.header(SOURCE_HEADER, source);
    }
    response.body(Body::from(bytes)).map_err(|_| internal())
}
