//! M3 authenticated printing and offline PDF export.

mod jobs;
mod projection;

use axum::{
    Json, Router,
    body::Body,
    extract::State,
    http::{Response, StatusCode, header},
    routing::{get, post},
};
use mc_print::{PdfDocument, PrintError, RenderError};
use mc_shared::{
    error::ApiErrorCode,
    print::{PrintDocument, PrintInput, PrintJob, Printer, Printers, SubmitPrint},
};

use crate::{
    error::{ApiError, ApiJson},
    state::AppState,
};

pub(crate) use jobs::PrintService;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/print/printers", get(printers))
        .route("/api/print/preview", post(pdf))
        .route("/api/export/pdf", post(pdf))
        .route("/api/print", post(submit))
}

async fn printers(State(state): State<AppState>) -> Json<Printers> {
    let Some(cups) = &state.print.cups else {
        return Json(Printers::default());
    };
    let listing = cups.printers().await;
    Json(Printers {
        system_available: listing.system_available,
        items: listing
            .items
            .into_iter()
            .map(|item| Printer {
                id: item.id,
                name: item.name,
                is_default: item.is_default,
            })
            .collect(),
    })
}

async fn pdf(
    State(state): State<AppState>,
    ApiJson(input): ApiJson<PrintInput>,
) -> Result<Response<Body>, ApiError> {
    let data = render(&state, &input.document).await?.into_bytes();
    Response::builder()
        .header(header::CONTENT_TYPE, "application/pdf")
        .header(
            header::CONTENT_DISPOSITION,
            "attachment; filename=\"mailcollect.pdf\"",
        )
        .header(header::CONTENT_LENGTH, data.len())
        .header(header::CACHE_CONTROL, "private, no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Body::from(data))
        .map_err(|_| internal())
}

async fn submit(
    State(state): State<AppState>,
    ApiJson(input): ApiJson<SubmitPrint>,
) -> Result<(StatusCode, Json<PrintJob>), ApiError> {
    let result = state.print.submit(&state, input).await?;
    Ok((StatusCode::ACCEPTED, Json(result)))
}

async fn render(state: &AppState, document: &PrintDocument) -> Result<PdfDocument, ApiError> {
    let guard = state
        .print
        .render_slots
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| internal())?;
    let state = state.clone();
    let document = document.clone();
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        match document {
            PrintDocument::Message { message_id } => {
                valid_id(&message_id)?;
                projection::message(&state, &message_id)
            }
            PrintDocument::Calendar { from, to, timezone } => {
                projection::calendar(&state, &from, &to, &timezone)
            }
        }
    })
    .await
    .map_err(|_| internal())?
}

fn valid_id(id: &str) -> Result<(), ApiError> {
    if id.trim().is_empty() || id.len() > 512 || id.chars().any(char::is_control) {
        return Err(invalid("标识不合法"));
    }
    Ok(())
}

fn invalid(message: &str) -> ApiError {
    ApiError::new(ApiErrorCode::InvalidInput, message)
}
fn conflict(message: &str) -> ApiError {
    invalid(message).with_status(StatusCode::CONFLICT)
}
fn internal() -> ApiError {
    ApiError::new(ApiErrorCode::Internal, "无法生成完整 PDF")
}

fn render_error(error: RenderError) -> ApiError {
    match error {
        RenderError::Limit => invalid("打印内容超出页数或体积上限，请缩小范围"),
        RenderError::Font | RenderError::Pdf => internal(),
    }
}

fn print_error(error: PrintError) -> ApiError {
    match error {
        PrintError::Copies => invalid("打印份数必须为 1–10"),
        PrintError::Unavailable => conflict("没有可用的本机打印队列，仍可导出 PDF"),
        PrintError::UnknownPrinter => {
            ApiError::new(ApiErrorCode::NotFound, "打印机不存在，请刷新队列")
        }
        PrintError::Rejected => ApiError::new(ApiErrorCode::UpstreamError, "打印调度器拒绝了作业"),
        PrintError::UnknownOutcome => ApiError::new(
            ApiErrorCode::UpstreamError,
            "确认打印结果失败，请先检查本机队列",
        ),
    }
}
