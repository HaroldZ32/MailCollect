use std::io::SeekFrom;

use axum::{
    body::Body,
    extract::multipart::Field,
    http::{Response, header},
};
use mc_shared::error::ApiErrorCode;
use tokio::{
    fs::File,
    io::{AsyncSeekExt, AsyncWriteExt},
};
use tokio_util::io::ReaderStream;

use crate::error::ApiError;

pub(crate) const MAX_FILE: u64 = 2 * 1024 * 1024 * 1024;
pub(crate) const MAX_REQUEST: usize = MAX_FILE as usize + 1024 * 1024;

pub(crate) fn invalid() -> ApiError {
    ApiError::new(ApiErrorCode::InvalidInput, "归档格式不正确或超出限额")
}

pub(crate) fn internal() -> ApiError {
    ApiError::new(ApiErrorCode::Internal, "无法读写归档临时空间")
}

pub(crate) async fn identifier(mut field: Field<'_>) -> Result<String, ApiError> {
    let mut data = Vec::new();
    while let Some(chunk) = field.chunk().await.map_err(|_| invalid())? {
        if chunk.len() > 512 - data.len() {
            return Err(invalid());
        }
        data.extend_from_slice(&chunk);
    }
    let text = std::str::from_utf8(&data).map_err(|_| invalid())?.trim();
    if text.is_empty() || text.chars().any(char::is_control) {
        return Err(invalid());
    }
    Ok(text.to_owned())
}

pub(crate) async fn spool(mut field: Field<'_>) -> Result<std::fs::File, ApiError> {
    let mut file = File::from_std(tempfile::tempfile().map_err(|_| internal())?);
    let mut total = 0u64;
    while let Some(chunk) = field.chunk().await.map_err(|_| invalid())? {
        total += chunk.len() as u64;
        if total > MAX_FILE {
            return Err(invalid());
        }
        file.write_all(&chunk).await.map_err(|_| internal())?;
    }
    file.flush().await.map_err(|_| internal())?;
    file.seek(SeekFrom::Start(0))
        .await
        .map_err(|_| internal())?;
    Ok(file.into_std().await)
}

pub(crate) fn download(
    file: std::fs::File,
    kind: &str,
    name: &str,
) -> Result<Response<Body>, ApiError> {
    let length = file.metadata().map_err(|_| internal())?.len();
    let disposition =
        crate::routes::attachments::content_disposition(name).map_err(|_| internal())?;
    Response::builder()
        .header(header::CONTENT_TYPE, kind)
        .header(header::CONTENT_DISPOSITION, disposition)
        .header(header::CONTENT_LENGTH, length)
        .header(header::CACHE_CONTROL, "private, no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Body::from_stream(ReaderStream::with_capacity(
            File::from_std(file),
            64 * 1024,
        )))
        .map_err(|_| internal())
}

#[derive(Default, serde::Serialize)]
pub(crate) struct Counts {
    pub(crate) imported: u64,
    pub(crate) duplicates: u64,
}

impl Counts {
    pub(crate) fn status(&self) -> axum::http::StatusCode {
        if self.imported == 0 {
            axum::http::StatusCode::OK
        } else {
            axum::http::StatusCode::CREATED
        }
    }

    pub(crate) fn add(&mut self, duplicate: bool) {
        if duplicate {
            self.duplicates += 1;
        } else {
            self.imported += 1;
        }
    }
}
