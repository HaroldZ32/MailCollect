use super::*;

pub(super) enum Change {
    Path(String),
    Parent(Option<String>),
}

pub(super) async fn rename(
    state: &AppState,
    row: FolderRecord,
    operation: Change,
) -> Result<FolderView, ApiError> {
    let account = &row.account_id;
    let parent = match &operation {
        Change::Parent(Some(id)) => Some(parent_for(state, account, id)?),
        _ => None,
    };
    if let Change::Parent(parent_id) = &operation
        && row.hierarchy_delimiter.is_some()
        && row.parent_id.as_ref() == parent_id.as_ref()
    {
        return Ok(row.to_view());
    }
    if let Change::Path(path) = &operation
        && row.path == valid_path(path)?
    {
        return Ok(row.to_view());
    }
    ensure_unprotected(&row)?;
    let source = writable_source(state, account)?;
    let live = source.folder_tree().await.map_err(provider_error)?;
    let root = live
        .iter()
        .find(|entry| entry.info.id == row.path)
        .ok_or_else(missing)?;
    if root.info.role != mc_mail::types::FolderRole::Other {
        return Err(conflict("不能改动特殊文件夹"));
    }
    let delimiter = root.delimiter.as_deref();
    let destination = match operation {
        Change::Path(path) => path,
        Change::Parent(_) => {
            let separator = delimiter.ok_or_else(|| upstream("服务器未提供可移动的目录层级"))?;
            if let Some(parent) = parent {
                if parent.id == row.id || is_descendant(&parent.path, &row.path, delimiter) {
                    return Err(conflict("不能移动到自身或子目录"));
                }
                let native_parent = live
                    .iter()
                    .find(|entry| entry.info.id == parent.path)
                    .ok_or_else(missing)?;
                if native_parent.delimiter.as_deref() != Some(separator) {
                    return Err(upstream("服务器未确认目标目录与源目录使用同一层级"));
                }
                format!("{}{separator}{}", parent.path, root.info.name)
            } else {
                root.info.name.clone()
            }
        }
    };
    valid_path(&destination)?;
    if destination == row.path {
        return Ok(row.to_view());
    }
    if is_descendant(&destination, &row.path, delimiter) {
        return Err(conflict("不能移动到自身或子目录"));
    }
    let parent_id = if let Some(separator) = delimiter {
        checked_path_parent(&live, &destination, separator)?
            .map(|entry| {
                state
                    .db
                    .read(|conn| folders::get(conn, account, &entry.info.id))
            })
            .transpose()?
            .flatten()
            .map(|parent| parent.id)
    } else {
        None
    };
    let name = delimiter
        .and_then(|separator| destination.rsplit_once(separator))
        .map_or(destination.as_str(), |(_, name)| name);
    let remote_changes = native_changes(&live, &row, &destination, delimiter)?;
    let changes = stored_changes(state, &row, &remote_changes, name, parent_id, delimiter)?;
    begin(
        state,
        account,
        &folders::FolderIntent::Rename {
            changes,
            paths: remote_changes.clone(),
        },
    )?;
    apply(
        state,
        account,
        source.as_ref(),
        FolderMutation::Rename {
            from: row.path.clone(),
            to: destination,
        },
    )
    .await?;
    let confirmed = source.folder_tree().await.map_err(provider_error)?;
    if remote_changes.iter().any(|(before, after)| {
        contains_path(&confirmed, before) || !contains_path(&confirmed, after)
    }) {
        return Err(upstream("未确认完整子目录被保留，请先同步文件夹"));
    }
    let entries = folder_catalog(account, confirmed);
    persist_catalog(state, account, &entries).map_err(commit_error)?;
    Ok(folder(state, &row.id)?.to_view())
}

fn parent_for(state: &AppState, account: &str, id: &str) -> Result<FolderRecord, ApiError> {
    if id.is_empty() || id.starts_with("unified:") || id.starts_with("view:") {
        return Err(invalid("目标必须是真实文件夹"));
    }
    let parent = folder(state, id)?;
    if parent.account_id != account {
        return Err(missing());
    }
    Ok(parent)
}

fn native_changes(
    live: &[FolderEntry],
    row: &FolderRecord,
    to: &str,
    delimiter: Option<&str>,
) -> Result<Vec<(String, String)>, ApiError> {
    let mut changes = vec![(row.path.clone(), to.to_owned())];
    for entry in live
        .iter()
        .filter(|entry| is_descendant(&entry.info.id, &row.path, delimiter))
    {
        if entry.info.role != mc_mail::types::FolderRole::Other {
            return Err(conflict("不能移动包含特殊文件夹的目录"));
        }
        let suffix = entry
            .info
            .id
            .strip_prefix(&row.path)
            .ok_or_else(|| upstream("无法确认子目录层级"))?;
        changes.push((entry.info.id.clone(), format!("{to}{suffix}")));
    }
    if changes.iter().any(|(_, path)| contains_path(live, path)) {
        return Err(conflict("目标文件夹名称已存在"));
    }
    Ok(changes)
}

fn stored_changes(
    state: &AppState,
    root: &FolderRecord,
    remote: &[(String, String)],
    name: &str,
    parent: Option<String>,
    delimiter: Option<&str>,
) -> Result<Vec<PathChange>, ApiError> {
    let rows = state
        .db
        .read(|conn| folders::list_records(conn, &root.account_id))?;
    let mut changes = Vec::new();
    for row in &rows {
        if remote.iter().any(|(_, after)| after == &row.path) {
            return Err(conflict("目标目录已存在，请同步后重试"));
        }
        if row.id != root.id && !is_descendant(&row.path, &root.path, delimiter) {
            continue;
        }
        let Some((_, path)) = remote.iter().find(|(before, _)| before == &row.path) else {
            return Err(upstream("目录快照与服务器不一致，请先同步文件夹"));
        };
        changes.push(PathChange {
            id: row.id.clone(),
            old_path: row.path.clone(),
            path: path.clone(),
            name: if row.id == root.id {
                name.to_owned()
            } else {
                row.name.clone()
            },
            parent_id: if row.id == root.id {
                parent.clone()
            } else {
                row.parent_id.clone()
            },
        });
    }
    Ok(changes)
}
