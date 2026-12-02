use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use mc_mail::{
    errors::{MailError, MailErrorCode},
    types::{FolderEntry, FolderMutation, FolderMutationResult, MailSource},
};
use mc_shared::{
    api::m2_folders::{
        ChangeFolder, CreateFolder, FolderDetails, FolderPreferences, FolderResult, FolderView,
    },
    domain::FolderRole,
    error::ApiErrorCode,
};
use mc_store::{
    db::StoreError,
    repos::{
        accounts,
        folders::{self, FolderRecord, PathChange},
    },
};
use serde_json::{Value, json};

use super::{folder_catalog, persist_catalog};
use crate::{
    error::{ApiError, ApiJson},
    state::AppState,
};

mod support;
use support::*;

pub(super) async fn details(state: &AppState, id: &str) -> Result<Json<FolderDetails>, ApiError> {
    let _guard = state.services.lock_folders(id).await;
    let account = state
        .db
        .read(|conn| accounts::get(conn, id))?
        .ok_or_else(|| ApiError::new(ApiErrorCode::NotFound, "账号不存在"))?;
    let mut rows = state.db.read(|conn| folders::list_records(conn, id))?;
    let needs_metadata = account.account.provider == mc_shared::domain::MailProvider::Imap
        && rows.iter().any(|row| row.hierarchy_delimiter.is_none());
    if rows.is_empty() || needs_metadata || state.db.read(|conn| folders::pending(conn, id))? {
        let source = super::super::accounts::source_for_account(state, id)?;
        match source.folder_tree().await {
            Ok(entries) => {
                let entries = folder_catalog(id, entries);
                match persist_catalog(state, id, &entries) {
                    Ok(_) => rows = state.db.read(|conn| folders::list_records(conn, id))?,
                    Err(error) if rows.is_empty() => return Err(error.into()),
                    Err(_) => {}
                }
            }
            Err(error) if rows.is_empty() => return Err(provider_error(error)),
            Err(_) => {}
        }
    }
    Ok(Json(FolderDetails {
        items: rows.iter().map(FolderRecord::to_view).collect(),
    }))
}

pub(super) async fn preferences(
    State(state): State<AppState>,
    Path(id): Path<String>,
    ApiJson(patch): ApiJson<FolderPreferences>,
) -> Result<Json<FolderResult>, ApiError> {
    if patch == FolderPreferences::default() {
        return Err(invalid("至少指定一项文件夹偏好"));
    }
    let row = state
        .db
        .transaction(|tx| folders::set_preferences(tx, &id, &patch))?;
    Ok(Json(FolderResult {
        folder: row.to_view(),
    }))
}

pub(super) async fn create(
    State(state): State<AppState>,
    ApiJson(input): ApiJson<CreateFolder>,
) -> Result<(StatusCode, Json<FolderResult>), ApiError> {
    finish_write(create_native(state, input)).await
}

async fn create_native(
    state: AppState,
    input: CreateFolder,
) -> Result<(StatusCode, Json<FolderResult>), ApiError> {
    let id = input.account_id.trim();
    let path = valid_path(&input.path)?;
    if id.is_empty() {
        return Err(invalid("accountId 必填"));
    }
    let _guard = state.services.lock_folders(id).await;
    let source = writable_source(&state, id)?;
    let live = source.folder_tree().await.map_err(provider_error)?;
    if contains_path(&live, path) {
        return Err(conflict("文件夹名称已存在"));
    }
    if let Some(separator) = live
        .iter()
        .find(|entry| entry.parent_path.is_none())
        .and_then(|entry| entry.delimiter.as_deref())
    {
        let _parent = checked_path_parent(&live, path, separator)?;
    }
    begin(
        &state,
        id,
        &folders::FolderIntent::Create {
            path: path.to_owned(),
        },
    )?;
    apply(
        &state,
        id,
        source.as_ref(),
        FolderMutation::Create(path.to_owned()),
    )
    .await?;
    let confirmed = source.folder_tree().await.map_err(provider_error)?;
    if !contains_path(&confirmed, path) {
        return Err(upstream("无法确认新目录，请先同步文件夹"));
    }
    let entries = folder_catalog(id, confirmed);
    let folder = state
        .db
        .transaction(|tx| {
            folders::reconcile_catalog(tx, id, &entries)?;
            folders::get(tx, id, path)?
                .map(|row| row.to_view())
                .ok_or_else(|| StoreError::NotFound("created folder".into()))
        })
        .map_err(commit_error)?;
    Ok((StatusCode::CREATED, Json(FolderResult { folder })))
}

pub(super) async fn change(
    State(state): State<AppState>,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<ChangeFolder>,
) -> Result<Json<FolderResult>, ApiError> {
    finish_write(change_native(state, id, input)).await
}

async fn change_native(
    state: AppState,
    id: String,
    input: ChangeFolder,
) -> Result<Json<FolderResult>, ApiError> {
    let operation = match (input.path, input.parent_id) {
        (Some(path), None) => Change::Path(path),
        (None, Some(parent)) => Change::Parent(parent),
        _ => return Err(invalid("必须指定 path 或 parentId，且只能指定一项")),
    };
    let account_id = folder(&state, &id)?.account_id;
    let _guard = state.services.lock_folders(&account_id).await;
    ensure_no_pending(&state, &account_id)?;
    let row = folder(&state, &id)?;
    let folder = rename(&state, row, operation).await?;
    Ok(Json(FolderResult { folder }))
}

pub(super) async fn delete(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    finish_write(delete_native(state, id)).await
}

async fn delete_native(state: AppState, id: String) -> Result<Json<Value>, ApiError> {
    let account_id = folder(&state, &id)?.account_id;
    let _guard = state.services.lock_folders(&account_id).await;
    let row = folder(&state, &id)?;
    ensure_unprotected(&row)?;
    if !state.db.read(|conn| folders::is_empty(conn, &id))? {
        return Err(conflict("只能删除空文件夹"));
    }
    let source = writable_source(&state, &account_id)?;
    let live = source.folder_tree().await.map_err(provider_error)?;
    let target = live
        .iter()
        .find(|entry| entry.info.id == row.path)
        .ok_or_else(missing)?;
    if target.info.role != mc_mail::types::FolderRole::Other {
        return Err(conflict("不能删除特殊文件夹"));
    }
    if live.iter().any(|entry| {
        entry.parent_path.as_deref() == Some(&row.path)
            || is_descendant(&entry.info.id, &row.path, target.delimiter.as_deref())
    }) {
        return Err(conflict("只能删除空文件夹"));
    }
    begin(
        &state,
        &account_id,
        &folders::FolderIntent::Delete {
            id,
            path: row.path.clone(),
        },
    )?;
    apply(
        &state,
        &account_id,
        source.as_ref(),
        FolderMutation::DeleteEmpty(row.path.clone()),
    )
    .await?;
    let confirmed = source.folder_tree().await.map_err(provider_error)?;
    if contains_path(&confirmed, &row.path) {
        return Err(upstream("无法确认文件夹已删除，请先同步文件夹"));
    }
    persist_catalog(&state, &account_id, &folder_catalog(&account_id, confirmed))
        .map_err(commit_error)?;
    Ok(Json(json!({"ok": true})))
}

mod rename;
use rename::{Change, rename};
