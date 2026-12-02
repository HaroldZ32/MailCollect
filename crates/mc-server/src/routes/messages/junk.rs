//! Manual junk transitions and account-scoped policy endpoints (§15.5).

mod policy;

use axum::{
    Json, Router,
    extract::{Path, State, rejection::PathRejection},
    routing::patch,
};
use mc_mail::{
    errors::{MailError, MailErrorCode},
    types::MessageRef,
};
use mc_shared::{domain::FolderRole, error::ApiErrorCode};
use mc_store::{
    db::StoreError,
    repos::{
        folders, junk,
        mail::{self, MessageDetail, MessageFlags, MessageLocator},
    },
};
use serde::{Deserialize, Serialize};

use super::{
    OpenMail, folder_path, invalid_path, lock_message, missing_message, reference, remote_error,
    unsupported,
};
use crate::{
    error::{ApiError, ApiJson},
    state::AppState,
};

const LOCAL: &str = "服务器位置不可用或协议不支持移动，本次只更新了本地邮箱";
const RESYNC: &str = "服务器已移动邮件，请重新同步以确认邮件位置";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SpamInput {
    is_junk: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SpamResponse {
    ok: bool,
    is_junk: bool,
    folder: String,
    warning: Option<&'static str>,
}

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/api/messages/{id}/spam", patch(spam))
        .merge(policy::router())
}

async fn spam(
    State(state): State<AppState>,
    path: Result<Path<String>, PathRejection>,
    ApiJson(input): ApiJson<SpamInput>,
) -> Result<Json<SpamResponse>, ApiError> {
    let Path(id) = path.map_err(invalid_path)?;
    let (folder, warning) = apply(&state, &id, input.is_junk, Action::Manual)
        .await
        .map_err(|failure| failure.error)?;
    Ok(Json(SpamResponse {
        ok: true,
        is_junk: input.is_junk,
        folder,
        warning,
    }))
}

#[derive(Clone, Copy)]
pub(crate) enum Action {
    Manual,
    Automatic { verify_source: bool },
}

pub(crate) struct Failure {
    pub error: ApiError,
    pub verify_source: bool,
}

impl From<ApiError> for Failure {
    fn from(error: ApiError) -> Self {
        Self {
            error,
            verify_source: false,
        }
    }
}

impl From<StoreError> for Failure {
    fn from(error: StoreError) -> Self {
        ApiError::from(error).into()
    }
}

fn remote_failure(error: &MailError) -> Failure {
    Failure {
        error: remote_error(error),
        verify_source: error.code() == MailErrorCode::Network,
    }
}

pub(crate) async fn apply(
    state: &AppState,
    id: &str,
    is_junk: bool,
    action: Action,
) -> Result<(String, Option<&'static str>), Failure> {
    let (_guard, stored) = lock_message(state, id).await?;
    let (current_role, target) = state.db.read(|conn| {
        let folders = folders::list_records(conn, &stored.message.account_id)?;
        let current_role = folders
            .iter()
            .find(|folder| Some(folder.id.as_str()) == stored.message.folder_id.as_deref())
            .map(|folder| folder.role);
        let target_role = if is_junk {
            Some(FolderRole::Junk)
        } else if current_role == Some(FolderRole::Junk) {
            Some(FolderRole::Inbox)
        } else {
            None
        };
        let target = target_role
            .map(|role| {
                folders
                    .into_iter()
                    .find(|folder| folder.role == role)
                    .ok_or_else(|| {
                        StoreError::Conflict("本账号未配置需要的垃圾邮件或收件箱目录".into())
                    })
            })
            .transpose()?;
        Ok((current_role, target))
    })?;
    if matches!(action, Action::Automatic { .. }) {
        let still_eligible = state
            .db
            .read(|conn| Ok(junk::pending(conn, id)? && junk::manual(conn, id)?.is_none()))?;
        if !still_eligible || current_role != Some(FolderRole::Inbox) {
            state.db.transaction(|tx| junk::finish(tx, id))?;
            return Ok((folder_path(&stored).to_owned(), None));
        }
    }
    let destination =
        target.filter(|folder| Some(folder.id.as_str()) != stored.message.folder_id.as_deref());
    let (locator, warning) = match &destination {
        Some(folder) => transfer(state, &stored, &folder.path, action).await?,
        None => (None, None),
    };
    let committed = state.db.transaction(|tx| {
        let updated = mail::get(tx, id)?;
        let Some(updated) = updated else {
            return Ok(false);
        };
        if updated.folder_id != stored.message.folder_id
            || updated.move_locator() != stored.message.move_locator()
        {
            return Err(StoreError::Data("邮件位置已改变，请刷新后重试".into()));
        }
        if let Some(folder) = &destination {
            mail::move_junk(tx, &updated, &folder.id, locator.as_ref())?;
            junk::finish_move(tx, id)?;
        }
        mail::update_flags(
            tx,
            id,
            &MessageFlags {
                junk: Some(is_junk),
                ..MessageFlags::default()
            },
        )?;
        if matches!(action, Action::Manual) {
            junk::set_manual(tx, id, is_junk)?;
        }
        junk::finish(tx, id)?;
        Ok(true)
    });
    match committed {
        Ok(true) => Ok((
            destination.map_or_else(|| folder_path(&stored).to_owned(), |folder| folder.path),
            warning,
        )),
        Ok(false) => Err(missing_message().into()),
        Err(error) if destination.is_some() => {
            tracing::warn!(%error, "saving junk move did not commit");
            Err(Failure {
                error: ApiError::new(ApiErrorCode::Internal, "邮件状态未保存，请重新同步"),
                verify_source: true,
            })
        }
        Err(error) => Err(error.into()),
    }
}

async fn transfer(
    state: &AppState,
    stored: &MessageDetail,
    target: &str,
    action: Action,
) -> Result<(Option<MessageLocator>, Option<&'static str>), Failure> {
    let verify = matches!(
        action,
        Action::Automatic {
            verify_source: true
        }
    );
    if stored
        .message
        .remote_key
        .starts_with(mc_store::repos::eml::PREFIX)
    {
        return Ok((None, None));
    }
    if stored.message.remote_key.starts_with("pop3:") {
        return Ok((Some(MessageLocator::Unresolved), Some(LOCAL)));
    }
    let Some(original) = reference(stored) else {
        if stored.message.move_locator() == Some(MessageLocator::Unresolved) {
            return Err(Failure {
                error: ApiError::new(
                    ApiErrorCode::UpstreamError,
                    "邮件的服务器位置不可用，请重新同步",
                ),
                verify_source: true,
            });
        }
        return Ok((None, Some(LOCAL)));
    };
    let remote = OpenMail::open(state, &stored.message.account_id)?;
    let prior = state
        .db
        .transaction(|tx| junk::begin_move(tx, &stored.message.id));
    let prior = match prior {
        Ok(prior) => prior,
        Err(error) => {
            remote.close().await;
            return Err(error.into());
        }
    };
    if (verify || prior)
        && let Err(error) = remote.source.get_message(original.clone()).await
    {
        remote.close().await;
        return Err(Failure {
            error: remote_error(&error),
            verify_source: true,
        });
    }
    let moved = remote.source.move_message(original, target).await;
    remote.close().await;
    match moved {
        Ok(Some(MessageRef { id, folder_id })) if !id.trim().is_empty() => Ok((
            Some(MessageLocator::Resolved {
                id,
                folder_id: folder_id.or_else(|| Some(target.to_owned())),
            }),
            None,
        )),
        Ok(_) => Ok((Some(MessageLocator::Unresolved), Some(RESYNC))),
        Err(error) if unsupported(&error) => Ok((None, Some(LOCAL))),
        Err(error) => {
            let failure = remote_failure(&error);
            if !failure.verify_source {
                state
                    .db
                    .transaction(|tx| junk::finish_move(tx, &stored.message.id))?;
            }
            Err(failure)
        }
    }
}
