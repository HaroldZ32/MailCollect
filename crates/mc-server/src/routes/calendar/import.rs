use std::{
    fs::OpenOptions,
    io::{BufReader, Seek, SeekFrom},
    path::PathBuf,
};

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Multipart, State, multipart::MultipartRejection},
    http::StatusCode,
    response::Response,
    routing::get,
};
use mc_shared::calendar::{CalendarInput, ImportReceipt};
use mc_store::{db::StoreError, repos::calendar};

use super::{invalid, publish_item};
use crate::{error::ApiError, state::AppState};

const UPLOAD_MAX: usize = 2 * 1024 * 1024 * 1024;

pub(super) fn router() -> Router<AppState> {
    Router::new().route(
        "/api/io/ics",
        get(export)
            .post(upload)
            .layer(DefaultBodyLimit::max(UPLOAD_MAX + 64 * 1024)),
    )
}

async fn export(State(state): State<AppState>) -> Result<Response, ApiError> {
    use crate::routes::io::streams;
    let mut file = tokio::task::spawn_blocking(move || -> Result<std::fs::File, ApiError> {
        let mut file = tempfile::tempfile().map_err(upload_io)?;
        state.db.read(|conn| write(conn, &mut file))?;
        file.rewind().map_err(upload_io)?;
        Ok(file)
    })
    .await
    .map_err(|_| streams::internal())??;
    file.rewind().map_err(upload_io)?;
    streams::download(file, "text/calendar; charset=utf-8", "calendar.ics")
}

pub(crate) fn write(
    conn: &rusqlite::Connection,
    output: impl std::io::Write,
) -> mc_store::db::Result<()> {
    let invalid = |_| StoreError::Data("cannot write calendar archive".into());
    let mut writer = mc_mail::ics::CalendarWriter::new(output).map_err(invalid)?;
    calendar::for_each(conn, |item| writer.item(&item).map_err(invalid))?;
    writer.finish().map_err(invalid)
}

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_file(&self.0)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(kind=?error.kind(),"cannot remove calendar upload scratch file");
        }
    }
}

async fn upload(
    State(state): State<AppState>,
    body: Result<Multipart, MultipartRejection>,
) -> Result<(StatusCode, Json<ImportReceipt>), ApiError> {
    let mut body = body.map_err(|error| {
        tracing::debug!(status=%error.status(), "invalid calendar multipart request");
        invalid()
    })?;
    let scratch = Scratch(
        state
            .data_dir
            .join(format!(".ics-upload-{}", uuid::Uuid::new_v4())),
    );
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(&scratch.0).map_err(upload_io)?;
    let mut file = tokio::fs::File::from_std(file);
    use tokio::io::AsyncWriteExt;
    let mut size = 0usize;
    let Some(mut field) = body.next_field().await.map_err(form_error)? else {
        return Err(ApiError::new(
            mc_shared::error::ApiErrorCode::InvalidInput,
            "缺少日历文件",
        ));
    };
    if field.name() != Some("file") {
        return Err(ApiError::new(
            mc_shared::error::ApiErrorCode::InvalidInput,
            "日历上传须使用 file 字段",
        ));
    }
    while let Some(block) = field.chunk().await.map_err(form_error)? {
        size = size
            .checked_add(block.len())
            .filter(|size| *size <= UPLOAD_MAX)
            .ok_or_else(invalid)?;
        file.write_all(&block).await.map_err(upload_io)?;
    }
    drop(field);
    if body.next_field().await.map_err(form_error)?.is_some() {
        return Err(ApiError::new(
            mc_shared::error::ApiErrorCode::InvalidInput,
            "一次只允许上传一份日历文件",
        ));
    }
    file.flush().await.map_err(upload_io)?;
    let file = file.into_std().await;
    let service = state.clone();
    let receipt = tokio::task::spawn_blocking(move || {
        let _scratch = scratch;
        apply_upload(&service, file)
    })
    .await
    .map_err(|_| ApiError::new(mc_shared::error::ApiErrorCode::Internal, "日历导入失败"))??;
    Ok((
        if receipt.imported == 0 {
            StatusCode::OK
        } else {
            StatusCode::CREATED
        },
        Json(receipt),
    ))
}

fn form_error(error: axum::extract::multipart::MultipartError) -> ApiError {
    tracing::warn!(status=%error.status(), "cannot read calendar multipart stream");
    ApiError::new(
        mc_shared::error::ApiErrorCode::InvalidInput,
        "无法读取日历上传内容",
    )
}

fn upload_io(error: std::io::Error) -> ApiError {
    tracing::warn!(kind=?error.kind(), "calendar upload scratch I/O failed");
    ApiError::new(mc_shared::error::ApiErrorCode::Internal, "日历导入暂不可用")
}

fn apply_upload(state: &AppState, file: std::fs::File) -> Result<ImportReceipt, ApiError> {
    let mut file = BufReader::new(file);
    let zone = state.db.read(|conn| {
        Ok(mc_store::repos::profile::get(conn)?
            .map_or_else(|| "UTC".to_owned(), |value| value.timezone))
    })?;
    file.seek(SeekFrom::Start(0)).map_err(upload_io)?;
    // Validate the full stream before the write transaction. The second pass retains only one record.
    visit(&mut file, &zone, |_, _| Ok(()))?;
    file.seek(SeekFrom::Start(0)).map_err(upload_io)?;
    let (receipt, changed) = state.db.transaction(|conn| {
        let mut receipt = ImportReceipt {
            imported: 0,
            duplicates: 0,
        };
        let mut changed = Vec::new();
        visit(&mut file, &zone, |uid, input| {
            let (record, mut ids) = calendar::import_items(conn, [(uid, input)])?;
            receipt.imported += record.imported;
            receipt.duplicates += record.duplicates;
            changed.append(&mut ids);
            Ok(())
        })?;
        Ok((receipt, changed))
    })?;
    for id in changed {
        publish_item(state, id);
    }
    Ok(receipt)
}

pub(crate) fn visit(
    input: impl std::io::BufRead,
    zone: &str,
    mut action: impl FnMut(String, CalendarInput) -> Result<(), StoreError>,
) -> Result<(), StoreError> {
    use mc_mail::ics::{self, Invalid, Method};
    let mut failure = None;
    let result = ics::records(input, |method, raw| {
        if method != Method::Other {
            return Err(Invalid);
        }
        let component = ics::parse_record(raw, zone, false)?;
        if let Err(error) = action(component.uid, component.input) {
            failure = Some(error);
            return Err(Invalid);
        }
        Ok(())
    });
    failure.map_or_else(
        || result.map_err(|_| StoreError::Data("invalid iCalendar upload".to_owned())),
        Err,
    )
}
