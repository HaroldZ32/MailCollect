use std::future::Future;

use super::*;

pub(super) fn invalid(message: &str) -> ApiError {
    ApiError::new(ApiErrorCode::InvalidInput, message)
}
pub(super) fn missing() -> ApiError {
    ApiError::new(ApiErrorCode::NotFound, "文件夹不存在")
}
pub(super) fn conflict(message: &str) -> ApiError {
    invalid(message).with_status(StatusCode::CONFLICT)
}
pub(super) fn upstream(message: &str) -> ApiError {
    ApiError::new(ApiErrorCode::UpstreamError, message)
}
pub(super) fn provider_error(error: MailError) -> ApiError {
    if error.code() == MailErrorCode::Auth {
        ApiError::new(ApiErrorCode::Unauthorized, "邮件账号认证失败")
    } else {
        upstream("邮件服务器未确认文件夹操作，请先同步文件夹再重试")
    }
}

pub(super) fn commit_error(_error: StoreError) -> ApiError {
    ApiError::new(
        ApiErrorCode::Internal,
        "远端操作已确认，本地目录保存失败，请同步后再试",
    )
}

pub(super) fn folder(state: &AppState, id: &str) -> Result<FolderRecord, ApiError> {
    state
        .db
        .read(|conn| folders::by_id(conn, id))?
        .ok_or_else(missing)
}

pub(super) fn writable_source(
    state: &AppState,
    account_id: &str,
) -> Result<Arc<dyn MailSource>, ApiError> {
    ensure_no_pending(state, account_id)?;
    let source = crate::routes::accounts::source_for_account(state, account_id)?;
    if !source.supports_folder_writes() {
        return Err(upstream("当前邮件提供方未提供可确认的目录写入操作"));
    }
    Ok(source)
}

pub(super) async fn finish_write<T: Send + 'static>(
    operation: impl Future<Output = Result<T, ApiError>> + Send + 'static,
) -> Result<T, ApiError> {
    // A disconnected HTTP caller must not drop the account lock while native I/O continues.
    tokio::spawn(operation)
        .await
        .map_err(|_| ApiError::new(ApiErrorCode::Internal, "目录操作未完成，请先同步文件夹"))?
}

pub(super) fn ensure_no_pending(state: &AppState, account: &str) -> Result<(), ApiError> {
    if state.db.read(|conn| folders::pending(conn, account))? {
        return Err(conflict("目录操作等待核对，请先同步文件夹"));
    }
    Ok(())
}

pub(super) fn begin(
    state: &AppState,
    account: &str,
    intent: &folders::FolderIntent,
) -> Result<(), ApiError> {
    state
        .db
        .transaction(|tx| folders::begin(tx, account, intent))?;
    Ok(())
}

pub(super) async fn apply(
    state: &AppState,
    account: &str,
    source: &dyn MailSource,
    mutation: FolderMutation,
) -> Result<(), ApiError> {
    match source
        .mutate_folder(mutation)
        .await
        .map_err(provider_error)?
    {
        FolderMutationResult::Applied => Ok(()),
        FolderMutationResult::Rejected => {
            state.db.transaction(|tx| folders::clear(tx, account))?;
            Err(upstream("邮件服务器拒绝文件夹操作"))
        }
        FolderMutationResult::NotEmpty => {
            state.db.transaction(|tx| folders::clear(tx, account))?;
            Err(conflict("只能删除空文件夹"))
        }
    }
}

pub(super) fn valid_path(value: &str) -> Result<&str, ApiError> {
    if value.trim().is_empty() || value.len() > 1024 || value.chars().any(char::is_control) {
        Err(invalid("文件夹路径为空、过长或包含控制字符"))
    } else {
        Ok(value)
    }
}

pub(super) fn contains_path(entries: &[FolderEntry], path: &str) -> bool {
    entries.iter().any(|entry| {
        entry.info.id == path
            || (entry.info.id.eq_ignore_ascii_case("inbox") && path.eq_ignore_ascii_case("inbox"))
    })
}

pub(super) fn checked_path_parent<'a>(
    entries: &'a [FolderEntry],
    path: &str,
    delimiter: &str,
) -> Result<Option<&'a FolderEntry>, ApiError> {
    if path.split(delimiter).any(|part| part.trim().is_empty()) {
        return Err(invalid("文件夹路径包含空名称"));
    }
    path.rsplit_once(delimiter)
        .map(|(parent, _)| {
            entries
                .iter()
                .find(|entry| entry.info.id == parent)
                .ok_or_else(missing)
        })
        .transpose()
}

pub(super) fn ensure_unprotected(row: &FolderRecord) -> Result<(), ApiError> {
    if row.role == FolderRole::Other {
        Ok(())
    } else {
        Err(conflict("不能改动特殊文件夹"))
    }
}

pub(super) fn is_descendant(path: &str, ancestor: &str, delimiter: Option<&str>) -> bool {
    delimiter.is_some_and(|separator| {
        path.strip_prefix(ancestor)
            .is_some_and(|suffix| suffix.starts_with(separator))
    })
}
