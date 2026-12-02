//! Extension installation, grants, and user-facing hook endpoints.

mod dispatch;

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Multipart, Path, State, multipart::MultipartRejection},
    http::StatusCode,
    routing::{get, patch, post},
};
use mc_shared::{
    error::ApiErrorCode,
    events::ServerEvent,
    extensions::{ExtensionBody, ExtensionList, Hooks, MAX_MANIFEST, MAX_MODULE, Patch},
};
use mc_store::repos::extensions::{self as store, Refusal};
use serde::Serialize;

use crate::{
    error::{ApiError, ApiJson},
    state::AppState,
};

pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/api/extensions",
            get(list)
                .post(install)
                .layer(DefaultBodyLimit::max(MAX_MANIFEST + MAX_MODULE + 16 * 1024)),
        )
        .route("/api/extensions/hooks", get(hooks))
        .route("/api/extensions/{id}", patch(update).delete(delete))
        .route(
            "/api/extensions/{id}/commands/{hook}/run",
            post(dispatch::command),
        )
        .route(
            "/api/extensions/{id}/columns/{hook}/render",
            post(dispatch::column),
        )
        .route(
            "/api/extensions/{id}/transforms/{hook}/preview",
            post(dispatch::transform).layer(DefaultBodyLimit::max(mc_shared::extensions::MAX_CALL)),
        )
}

fn invalid() -> ApiError {
    ApiError::new(ApiErrorCode::InvalidInput, "无效的扩展请求或安装包")
}

fn unavailable() -> ApiError {
    ApiError::new(ApiErrorCode::InvalidInput, "扩展当前无法执行此操作")
        .with_status(StatusCode::CONFLICT)
}

fn missing() -> ApiError {
    ApiError::new(ApiErrorCode::NotFound, "扩展或目标不存在")
}

fn refusal(error: Refusal) -> ApiError {
    match error {
        Refusal::Missing => missing(),
        Refusal::Invalid => invalid(),
        Refusal::Conflict => unavailable(),
    }
}

fn changed(state: &AppState, id: &str) {
    state.events.publish(ServerEvent::ExtensionsChanged {
        extension_id: id.to_owned(),
    });
}

async fn list(State(state): State<AppState>) -> Result<Json<ExtensionList>, ApiError> {
    Ok(Json(ExtensionList {
        items: state.db.read(store::list)?,
    }))
}

async fn hooks(State(state): State<AppState>) -> Result<Json<Hooks>, ApiError> {
    Ok(Json(state.db.read(store::hooks)?))
}

async fn install(
    State(state): State<AppState>,
    body: Result<Multipart, MultipartRejection>,
) -> Result<(StatusCode, Json<ExtensionBody>), ApiError> {
    let mut body = body.map_err(|_| invalid())?;
    let mut manifest = None;
    let mut module = None;
    while let Some(mut field) = body.next_field().await.map_err(|_| invalid())? {
        let (destination, maximum) = match field.name() {
            Some("manifest") if manifest.is_none() => (&mut manifest, MAX_MANIFEST),
            Some("module") if module.is_none() => (&mut module, MAX_MODULE),
            _ => return Err(invalid()),
        };
        let mut bytes = Vec::new();
        while let Some(chunk) = field.chunk().await.map_err(|_| invalid())? {
            if chunk.len() > maximum.saturating_sub(bytes.len()) {
                return Err(invalid());
            }
            bytes.extend_from_slice(&chunk);
        }
        *destination = Some(bytes);
    }
    let manifest = mc_ext::manifest(&manifest.ok_or_else(invalid)?).map_err(|_| invalid())?;
    let module = module.ok_or_else(invalid)?;
    let compiled = dispatch::host()?
        .compile(module.clone(), manifest.clone())
        .await
        .map_err(|error| match error {
            mc_ext::Error::InvalidPackage | mc_ext::Error::InvalidInput => invalid(),
            mc_ext::Error::Execution => unavailable(),
        })?;
    let extension = state
        .db
        .transaction(|tx| store::install(tx, manifest, &module))?
        .map_err(refusal)?;
    dispatch::remember(store::fingerprint(&module), compiled);
    changed(&state, &extension.manifest.id);
    Ok((StatusCode::CREATED, Json(ExtensionBody { extension })))
}

async fn update(
    State(state): State<AppState>,
    Path(id): Path<String>,
    ApiJson(patch): ApiJson<Patch>,
) -> Result<Json<ExtensionBody>, ApiError> {
    let (extension, modified) = state
        .db
        .transaction(|tx| store::update(tx, &id, patch))?
        .map_err(refusal)?;
    if modified {
        dispatch::forget_columns(&id);
        changed(&state, &id);
    }
    Ok(Json(ExtensionBody { extension }))
}

#[derive(Serialize)]
struct Deleted {
    ok: bool,
}

async fn delete(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Deleted>, ApiError> {
    if !state.db.transaction(|tx| store::delete(tx, &id))? {
        return Err(missing());
    }
    dispatch::forget_columns(&id);
    changed(&state, &id);
    Ok(Json(Deleted { ok: true }))
}

#[cfg(test)]
mod tests;
