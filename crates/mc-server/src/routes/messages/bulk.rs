use std::collections::HashSet;

use axum::{
    Json,
    extract::{Path, State, rejection::PathRejection},
    http::StatusCode,
};
use mc_mail::types::MessageFlagsPatch;
use mc_shared::api::m2_mail_actions::{
    BulkAction, BulkItem, BulkReceipt, BulkRequest, Flag, FlagReceipt,
};
use mc_shared::{domain::FolderRole, error::ApiErrorCode};
use mc_store::repos::{folders, mail, views};

use super::{actions, folder_path, invalid_path, lock_message};
use crate::{
    error::{ApiError, ApiJson},
    state::AppState,
};

#[cfg(test)]
#[path = "../../../tests/http/m2_mail_actions.rs"]
mod http_tests;

pub(super) async fn flag(
    State(state): State<AppState>,
    path: Result<Path<String>, PathRejection>,
    ApiJson(input): ApiJson<Flag>,
) -> Result<Json<FlagReceipt>, ApiError> {
    let Path(id) = path.map_err(invalid_path)?;
    let (_guard, stored) = lock_message(&state, &id).await?;
    let mut warning = None;
    if stored.message.is_starred != input.is_starred {
        let patch = MessageFlagsPatch {
            read: None,
            flagged: Some(input.is_starred),
        };
        if !actions::remote_flags(&state, &stored, patch).await? && !actions::is_local(&stored) {
            warning = Some("邮件服务器不可用或不支持星标，本次只更新了本地星标".to_owned());
        }
        state
            .db
            .transaction(|tx| {
                mail::update_flags(
                    tx,
                    &id,
                    &mail::MessageFlags {
                        starred: Some(input.is_starred),
                        ..mail::MessageFlags::default()
                    },
                )
            })
            .map_err(|_| actions::mirror_error())?
            .ok_or_else(actions::mirror_error)?;
    }
    Ok(Json(FlagReceipt {
        ok: true,
        is_starred: input.is_starred,
        warning,
    }))
}

fn invalid(message: &'static str) -> ApiError {
    ApiError::new(ApiErrorCode::InvalidInput, message)
}
fn missing(message: &'static str) -> ApiError {
    ApiError::new(ApiErrorCode::NotFound, message)
}

fn plan(state: &AppState, request: BulkRequest) -> Result<(Vec<String>, BulkAction), ApiError> {
    match request {
        BulkRequest::Explicit(explicit) => {
            if explicit.ids.is_empty() || explicit.ids.iter().any(|id| id.trim().is_empty()) {
                return Err(invalid("ids 必须包含非空邮件 ID"));
            }
            if matches!(&explicit.action, BulkAction::Move { folder_id } if folder_id.trim().is_empty())
            {
                return Err(invalid("folderId 必填"));
            }
            let mut seen = HashSet::new();
            let ids = explicit
                .ids
                .into_iter()
                .filter(|id| seen.insert(id.clone()))
                .collect();
            Ok((ids, explicit.action))
        }
        BulkRequest::View(view) => {
            if view.view_id.trim().is_empty()
                || !matches!(view.action, BulkAction::Read { is_read: true })
            {
                return Err(invalid("视图范围只支持全部标为已读"));
            }
            let filters = view
                .filters
                .normalize()
                .ok_or_else(|| invalid("邮件筛选条件不能为空"))?;
            let filters = views::ViewQuery::from(filters);
            let ids = state
                .db
                .read(|conn| views::matching_ids(conn, &view.view_id, &filters))?
                .ok_or_else(|| missing("邮件视图不存在"))?;
            Ok((ids, view.action))
        }
    }
}

pub(super) async fn execute(
    State(state): State<AppState>,
    ApiJson(request): ApiJson<BulkRequest>,
) -> Result<Json<BulkReceipt>, ApiError> {
    let (ids, action) = plan(&state, request)?;
    let mut items = Vec::with_capacity(ids.len());
    for id in ids {
        items.push(match apply(&state, &id, &action).await {
            Ok((warning, folder)) => BulkItem {
                id,
                ok: true,
                warning: Some(warning.map(str::to_owned)),
                folder,
                status: None,
                error: None,
            },
            Err(error) => BulkItem {
                id,
                ok: false,
                warning: None,
                folder: None,
                status: Some(error.status().as_u16()),
                error: Some(error.body().clone()),
            },
        });
    }
    Ok(Json(BulkReceipt { items }))
}

type Applied = (Option<&'static str>, Option<Option<String>>);

async fn apply(state: &AppState, id: &str, action: &BulkAction) -> Result<Applied, ApiError> {
    let (_guard, stored) = lock_message(state, id).await?;
    let account = &stored.message.account_id;
    match action {
        BulkAction::Read { is_read } => {
            if stored.is_read == *is_read {
                return Ok((None, None));
            }
            let receipt = actions::apply_read(state, &stored, *is_read, true).await?;
            Ok((receipt.warning, None))
        }
        BulkAction::Move { folder_id } => {
            let folder = state
                .db
                .read(|conn| folders::by_id(conn, folder_id))?
                .filter(|folder| folder.account_id == *account)
                .ok_or_else(|| missing("目标文件夹不存在"))?;
            let receipt =
                actions::apply_move(state, &stored, &folder.path, Some(&folder.id)).await?;
            Ok((receipt.warning, Some(receipt.folder)))
        }
        BulkAction::Archive => {
            let folder = state
                .db
                .read(|conn| folders::list_records(conn, account))?
                .into_iter()
                .find(|folder| folder.role == FolderRole::Archive)
                .ok_or_else(|| {
                    invalid("当前账号没有归档文件夹").with_status(StatusCode::CONFLICT)
                })?;
            let receipt =
                actions::apply_move(state, &stored, &folder.path, Some(&folder.id)).await?;
            Ok((receipt.warning, Some(receipt.folder)))
        }
        BulkAction::Delete { permanent } => {
            if !permanent
                && let Some(id) = stored.message.folder_id.as_deref()
                && state
                    .db
                    .read(|conn| folders::by_id(conn, id))?
                    .is_some_and(|folder| {
                        folder.account_id == *account && folder.role == FolderRole::Trash
                    })
            {
                return Ok((None, Some(Some(folder_path(&stored).to_owned()))));
            }
            let receipt = actions::apply_delete(state, &stored, *permanent, true).await?;
            Ok((receipt.warning, Some(receipt.folder)))
        }
    }
}
