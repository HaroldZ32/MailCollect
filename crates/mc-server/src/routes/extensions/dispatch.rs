use std::{
    collections::{BTreeSet, VecDeque},
    sync::{Mutex, OnceLock, PoisonError},
    time::{Duration, Instant},
};

use axum::{
    Json,
    extract::{Path, State},
};
use mc_ext::{Host, Module};
use mc_shared::extensions::{
    Capability, ColumnInput, ColumnItem, ColumnOutput, ColumnRequest, ColumnResults, CommandInput,
    CommandResult, ComposeText, HookResult, MAX_CALL, MAX_COLUMN_ROWS,
};
use mc_store::repos::{
    extensions::{self as store, Installed},
    mail,
};

use super::{invalid, missing, unavailable};
use crate::{
    error::{ApiError, ApiJson},
    state::AppState,
};

static HOST: OnceLock<Result<Host, mc_ext::Error>> = OnceLock::new();
static COMPILED: Mutex<VecDeque<(String, Module)>> = Mutex::new(VecDeque::new());

pub(super) fn host() -> Result<&'static Host, ApiError> {
    HOST.get_or_init(Host::new)
        .as_ref()
        .map_err(|_| unavailable())
}

pub(super) fn remember(hash: String, module: Module) {
    let mut cache = COMPILED.lock().unwrap_or_else(PoisonError::into_inner);
    if cache.iter().any(|(key, _)| key == &hash) {
        return;
    }
    if cache.len() >= 32 {
        cache.pop_front();
    }
    cache.push_back((hash, module));
}

async fn compile(installed: &Installed) -> Result<Module, ApiError> {
    let module = COMPILED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .find(|(hash, _)| hash == &installed.hash)
        .map(|(_, module)| module.clone());
    if let Some(module) = module {
        return Ok(module);
    }
    if store::fingerprint(&installed.module) != installed.hash {
        return Err(unavailable());
    }
    let module = host()?
        .compile(installed.module.clone(), installed.view.manifest.clone())
        .await
        .map_err(|_| unavailable())?;
    remember(installed.hash.clone(), module.clone());
    Ok(module)
}

fn authorized(
    state: &AppState,
    id: &str,
    hook: &str,
    capability: Capability,
) -> Result<Installed, ApiError> {
    let installed = state
        .db
        .read(|db| store::get(db, id))?
        .ok_or_else(missing)?;
    if !installed.view.manifest.has_hook(capability, hook) {
        return Err(missing());
    }
    if !installed.view.ready() {
        return Err(unavailable());
    }
    Ok(installed)
}

fn check_current(state: &AppState, id: &str, installed: &Installed) -> Result<(), ApiError> {
    if state
        .db
        .read(|db| store::current(db, id, &installed.revision))?
    {
        Ok(())
    } else {
        Err(unavailable())
    }
}

fn plain(value: &str, max: usize) -> bool {
    value.chars().count() <= max && !value.chars().any(char::is_control)
}

fn guest_error(error: mc_ext::Error) -> ApiError {
    match error {
        mc_ext::Error::InvalidInput => invalid(),
        mc_ext::Error::Execution | mc_ext::Error::InvalidPackage => unavailable(),
    }
}

pub(super) async fn command(
    State(state): State<AppState>,
    Path((id, hook)): Path<(String, String)>,
    ApiJson(input): ApiJson<CommandInput>,
) -> Result<Json<HookResult<CommandResult>>, ApiError> {
    let installed = authorized(&state, &id, &hook, Capability::Command)?;
    let module = compile(&installed).await?;
    check_current(&state, &id, &installed)?;
    let result: CommandResult = host()?
        .invoke(
            module,
            Capability::Command,
            &hook,
            input,
            Instant::now() + Duration::from_millis(100),
        )
        .await
        .map_err(guest_error)?;
    if result
        .notice
        .as_ref()
        .is_some_and(|value| !plain(value, 256))
    {
        return Err(unavailable());
    }
    check_current(&state, &id, &installed)?;
    Ok(Json(HookResult { result }))
}

pub(super) async fn transform(
    State(state): State<AppState>,
    Path((id, hook)): Path<(String, String)>,
    ApiJson(mut input): ApiJson<ComposeText>,
) -> Result<Json<HookResult<ComposeText>>, ApiError> {
    let installed = authorized(&state, &id, &hook, Capability::Transform)?;
    if !valid_compose(&input) {
        return Err(invalid());
    }
    normalize_html(&mut input);
    let module = compile(&installed).await?;
    check_current(&state, &id, &installed)?;
    let mut result: ComposeText = host()?
        .invoke(
            module,
            Capability::Transform,
            &hook,
            input,
            Instant::now() + Duration::from_millis(100),
        )
        .await
        .map_err(guest_error)?;
    if !valid_compose(&result) {
        return Err(unavailable());
    }
    normalize_html(&mut result);
    if !valid_compose(&result) {
        return Err(unavailable());
    }
    check_current(&state, &id, &installed)?;
    Ok(Json(HookResult { result }))
}

fn valid_compose(value: &ComposeText) -> bool {
    let size = value.subject.len()
        + value.body_text.len()
        + value.body_html.as_ref().map_or(0, String::len);
    size <= MAX_CALL
        && !value.subject.chars().any(char::is_control)
        && !value.body_text.contains('\0')
}

fn normalize_html(value: &mut ComposeText) {
    if let Some(html) = value.body_html.take() {
        value.body_html = Some(mc_mail::mime::sanitize::sanitize_html(&html).html);
    }
}

pub(super) async fn column(
    State(state): State<AppState>,
    Path((id, hook)): Path<(String, String)>,
    ApiJson(input): ApiJson<ColumnRequest>,
) -> Result<Json<ColumnResults>, ApiError> {
    let installed = authorized(&state, &id, &hook, Capability::Column)?;
    if input.message_ids.len() > MAX_COLUMN_ROWS
        || input
            .message_ids
            .iter()
            .any(|id| id.is_empty() || id.len() > 256)
    {
        return Err(invalid());
    }
    let mut seen = BTreeSet::new();
    let requests = state
        .db
        .read(|db| {
            let mut rows = Vec::new();
            for message_id in input
                .message_ids
                .into_iter()
                .filter(|id| seen.insert(id.clone()))
            {
                let Some(row) = mail::get(db, &message_id)? else {
                    return Ok(None);
                };
                rows.push((
                    message_id,
                    ColumnInput {
                        subject: row.subject,
                        from_name: row.from_name,
                        from_email: row.from_email,
                        sent_at: row.sent_at,
                        is_read: row.is_read,
                        has_attachments: row.has_attachments,
                    },
                ));
            }
            Ok(Some(rows))
        })?
        .ok_or_else(missing)?;
    let limit = Instant::now() + Duration::from_secs(1);
    let module = compile(&installed).await?;
    let mut items = Vec::with_capacity(requests.len());
    for (message_id, input) in requests {
        check_current(&state, &id, &installed)?;
        let text = if Instant::now() >= limit {
            None
        } else {
            column_text(&installed, &id, &hook, module.clone(), input, limit).await
        };
        items.push(ColumnItem { message_id, text });
    }
    check_current(&state, &id, &installed)?;
    Ok(Json(ColumnResults { items }))
}

struct Cell {
    extension: String,
    revision: String,
    hook: String,
    input: Vec<u8>,
    text: Option<String>,
}

static CELLS: Mutex<VecDeque<Cell>> = Mutex::new(VecDeque::new());

pub(super) fn forget_columns(id: &str) {
    CELLS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|cell| cell.extension != id);
}

async fn column_text(
    installed: &Installed,
    id: &str,
    hook: &str,
    module: Module,
    input: ColumnInput,
    limit: Instant,
) -> Option<String> {
    let key = serde_json::to_vec(&input).ok()?;
    if key.len() > 4 * 1024 {
        return None;
    }
    let cached = CELLS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .find(|cell| {
            cell.extension == id
                && cell.revision == installed.revision
                && cell.hook == hook
                && cell.input == key
        })
        .map(|cell| cell.text.clone());
    if let Some(text) = cached {
        return text;
    }
    let result: ColumnOutput = host()
        .ok()?
        .invoke(module, Capability::Column, hook, input, limit)
        .await
        .ok()?;
    if result.text.as_ref().is_some_and(|value| !plain(value, 80)) {
        return None;
    }
    let mut cache = CELLS.lock().unwrap_or_else(PoisonError::into_inner);
    if cache.len() >= 512 {
        cache.pop_front();
    }
    cache.push_back(Cell {
        extension: id.into(),
        revision: installed.revision.clone(),
        hook: hook.into(),
        input: key,
        text: result.text.clone(),
    });
    result.text
}
