use axum::Json;
use axum::extract::{
    Path, Query, State,
    rejection::{PathRejection, QueryRejection},
};
use mc_mail::types::{DeleteOptions, MessageFlagsPatch, MessageRef};
use mc_shared::api::{MoveMessageInput, UpdateMessageInput};
use mc_shared::domain::{Folder, FolderRole};
use mc_shared::error::ApiErrorCode;
use mc_store::repos::{
    folders,
    mail::{self, MessageDetail, MessageLocator},
};
use serde::Serialize;

use crate::error::{ApiError, ApiJson};
use crate::state::AppState;

use super::{
    OpenMail, folder_path, invalid_path, missing_message, reference, remote_error, unsupported,
};
use crate::routes::search::{QueryPairs, enabled, invalid_query};

const LOCAL_READ: &str = "邮件的服务器位置不可用，本次只更新了本地已读状态";
const LOCAL_MOVE: &str = "邮件的服务器位置不可用，本次只更新了本地文件夹";
const LOCAL_DELETE: &str = "邮件的服务器位置不可用，本次只删除了本地副本";
const UNSUPPORTED_MOVE: &str = "此协议不支持移动邮件，本次只更新了本地文件夹";
const RESYNC_MOVE: &str = "服务器已移动邮件，请重新同步目标文件夹以确认新位置";

pub(super) fn is_local(stored: &MessageDetail) -> bool {
    stored
        .message
        .remote_key
        .starts_with(mc_store::repos::eml::PREFIX)
}

#[derive(Serialize)]
pub(super) struct ReadResponse {
    ok: bool,
    pub(super) warning: Option<&'static str>,
}

#[derive(Serialize)]
pub(super) struct FolderResponse {
    ok: bool,
    pub(super) folder: Option<String>,
    pub(super) warning: Option<&'static str>,
}

pub(super) async fn set_read(
    State(state): State<AppState>,
    path: Result<Path<String>, PathRejection>,
    ApiJson(input): ApiJson<UpdateMessageInput>,
) -> Result<Json<ReadResponse>, ApiError> {
    let Path(id) = path.map_err(invalid_path)?;
    let (_guard, stored) = super::lock_message(&state, &id).await?;
    let is_read = input
        .is_read
        .ok_or_else(|| ApiError::new(ApiErrorCode::InvalidInput, "isRead 必须是布尔值"))?;
    apply_read(&state, &stored, is_read, false).await.map(Json)
}

pub(super) async fn remote_flags(
    state: &AppState,
    stored: &MessageDetail,
    patch: MessageFlagsPatch,
) -> Result<bool, ApiError> {
    let Some(reference) =
        reference(stored).filter(|_| !stored.message.remote_key.starts_with("pop3:"))
    else {
        return Ok(false);
    };
    let remote = OpenMail::open(state, &stored.message.account_id)?;
    let result = remote.source.set_flags(reference, patch).await;
    remote.close().await;
    match result {
        Ok(()) => Ok(true),
        Err(error) if unsupported(&error) => Ok(false),
        Err(error) => Err(remote_error(&error)),
    }
}

pub(super) async fn apply_read(
    state: &AppState,
    stored: &MessageDetail,
    is_read: bool,
    bulk: bool,
) -> Result<ReadResponse, ApiError> {
    let remote = remote_flags(
        state,
        stored,
        MessageFlagsPatch {
            read: Some(is_read),
            flagged: None,
        },
    )
    .await?;
    let warning = (!is_local(stored) && !remote && (bulk || reference(stored).is_none()))
        .then_some(LOCAL_READ);
    state
        .db
        .transaction(|tx| mail::set_read(tx, &stored.message.id, is_read))
        .map_err(|error| {
            if bulk && remote {
                mirror_error()
            } else {
                ApiError::from(error)
            }
        })?
        .ok_or_else(|| {
            if bulk && remote {
                mirror_error()
            } else {
                missing_message()
            }
        })?;
    Ok(ReadResponse { ok: true, warning })
}

pub(super) async fn move_message(
    State(state): State<AppState>,
    path: Result<Path<String>, PathRejection>,
    ApiJson(input): ApiJson<MoveMessageInput>,
) -> Result<Json<FolderResponse>, ApiError> {
    let Path(id) = path.map_err(invalid_path)?;
    let (_guard, stored) = super::lock_message(&state, &id).await?;
    let requested = input.folder.trim();
    if requested.is_empty() {
        return Err(ApiError::new(ApiErrorCode::InvalidInput, "folder 必填"));
    }
    let account_id = &stored.message.account_id;
    let target = state.db.read(|conn| {
        let path = mail::resolve_folder_path(conn, Some(account_id), Some(requested))?;
        if is_local(&stored) {
            return folders::list_records(conn, account_id)?
                .into_iter()
                .find(|folder| folder.id == requested || folder.path == path)
                .map(|folder| folder.path)
                .ok_or_else(|| mc_store::db::StoreError::NotFound("目录不存在".into()));
        }
        Ok(path)
    })?;
    apply_move(&state, &stored, &target, None).await.map(Json)
}

pub(super) async fn apply_move(
    state: &AppState,
    stored: &MessageDetail,
    target: &str,
    target_id: Option<&str>,
) -> Result<FolderResponse, ApiError> {
    let account_id = &stored.message.account_id;
    let imported = is_local(stored);
    if target == folder_path(stored)
        && target_id.is_none_or(|id| stored.message.folder_id.as_deref() == Some(id))
    {
        return Ok(FolderResponse {
            ok: true,
            folder: Some(target.to_owned()),
            warning: None,
        });
    }

    let (locator, warning) = match reference(stored) {
        Some(reference) if !stored.message.remote_key.starts_with("pop3:") => {
            move_remote(state, account_id, reference, target).await?
        }
        Some(_) => (MessageLocator::Unresolved, Some(UNSUPPORTED_MOVE)),
        None if imported => (MessageLocator::Unresolved, None),
        None => (MessageLocator::Unresolved, Some(LOCAL_MOVE)),
    };
    state
        .db
        .transaction(|tx| {
            let destination = match folders::get(tx, account_id, target)? {
                Some(folder) if target_id.is_some_and(|id| id != folder.id) => {
                    return Err(mc_store::db::StoreError::Data(
                        "destination changed after remote action".to_owned(),
                    ));
                }
                None if target_id.is_some() => {
                    return Err(mc_store::db::StoreError::Data(
                        "destination missing after remote action".to_owned(),
                    ));
                }
                Some(folder) => folder,
                None if imported => {
                    return Err(mc_store::db::StoreError::NotFound("目录不存在".into()));
                }
                None => folders::upsert(
                    tx,
                    &Folder {
                        account_id: account_id.clone(),
                        path: target.to_owned(),
                        role: FolderRole::Other,
                        unread: 0,
                    },
                )?,
            };
            let moved = mail::move_with_locator(
                tx,
                &stored.message.id,
                &destination.id,
                (!imported).then_some(&locator),
            )?;
            if target_id.is_some()
                && let Some(ref moved) = moved
                && !moved.is_read
            {
                mail::reflect_unread_relocation(
                    tx,
                    stored.message.folder_id.as_deref(),
                    Some(&destination.id),
                )?;
            }
            Ok(moved)
        })
        .map_err(|error| {
            if target_id.is_none() {
                ApiError::from(error)
            } else {
                mirror_error()
            }
        })?
        .ok_or_else(|| {
            if target_id.is_none() {
                missing_message()
            } else {
                mirror_error()
            }
        })?;
    Ok(FolderResponse {
        ok: true,
        folder: Some(target.to_owned()),
        warning,
    })
}

async fn move_remote(
    state: &AppState,
    account_id: &str,
    reference: MessageRef,
    target: &str,
) -> Result<(MessageLocator, Option<&'static str>), ApiError> {
    let remote = OpenMail::open(state, account_id)?;
    let result = remote.source.move_message(reference, target).await;
    remote.close().await;
    match result {
        Ok(Some(MessageRef { id, folder_id })) if !id.trim().is_empty() => Ok((
            MessageLocator::Resolved {
                id,
                folder_id: folder_id.or_else(|| Some(target.to_owned())),
            },
            None,
        )),
        Ok(_) => Ok((MessageLocator::Unresolved, Some(RESYNC_MOVE))),
        Err(error) if unsupported(&error) => {
            Ok((MessageLocator::Unresolved, Some(UNSUPPORTED_MOVE)))
        }
        Err(error) => Err(remote_error(&error)),
    }
}

pub(super) async fn delete(
    State(state): State<AppState>,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<QueryPairs>, QueryRejection>,
) -> Result<Json<FolderResponse>, ApiError> {
    let Path(id) = path.map_err(invalid_path)?;
    let Query(query) = query.map_err(invalid_query)?;
    let permanent = query
        .iter()
        .rev()
        .find(|(key, _)| key == "permanent")
        .is_some_and(|(_, value)| enabled(value));
    let (_guard, stored) = super::lock_message(&state, &id).await?;
    apply_delete(&state, &stored, permanent, false)
        .await
        .map(Json)
}

pub(super) async fn apply_delete(
    state: &AppState,
    stored: &MessageDetail,
    permanent: bool,
    bulk: bool,
) -> Result<FolderResponse, ApiError> {
    let id = &stored.message.id;
    let imported = is_local(stored);
    let account_id = &stored.message.account_id;
    let mut warning = None;
    match reference(stored) {
        Some(reference) if !stored.message.remote_key.starts_with("pop3:") => {
            let remote = OpenMail::open(state, account_id)?;
            let result = remote
                .source
                .delete(reference, DeleteOptions { permanent })
                .await;
            remote.close().await;
            if let Err(error) = result
                && !unsupported(&error)
            {
                return Err(remote_error(&error));
            }
        }
        None if imported => {}
        None => warning = Some(LOCAL_DELETE),
        Some(_) => {}
    }

    let folder = state
        .db
        .transaction(|tx| {
            if !permanent
                && let Some(trash) =
                    folders::list_records(tx, account_id)?
                        .into_iter()
                        .find(|folder| {
                            folder.role == FolderRole::Trash && folder.path != folder_path(stored)
                        })
            {
                let moved = mail::move_with_locator(
                    tx,
                    id,
                    &trash.id,
                    (!imported).then_some(&MessageLocator::Unresolved),
                )?;
                if bulk
                    && let Some(ref moved) = moved
                    && !moved.is_read
                {
                    mail::reflect_unread_relocation(
                        tx,
                        stored.message.folder_id.as_deref(),
                        Some(&trash.id),
                    )?;
                }
                return Ok(moved.map(|_| Some(trash.path)));
            }
            let deleted = mail::delete(tx, id)?;
            if bulk && deleted && !stored.is_read {
                mail::reflect_unread_relocation(tx, stored.message.folder_id.as_deref(), None)?;
            }
            Ok(deleted.then_some(None))
        })
        .map_err(|error| {
            if bulk {
                mirror_error()
            } else {
                ApiError::from(error)
            }
        })?
        .ok_or_else(|| {
            if bulk {
                mirror_error()
            } else {
                missing_message()
            }
        })?;
    Ok(FolderResponse {
        ok: true,
        folder,
        warning,
    })
}

pub(super) fn mirror_error() -> ApiError {
    ApiError::new(
        ApiErrorCode::Internal,
        "服务器操作后无法更新本地邮件，请重新同步",
    )
}
