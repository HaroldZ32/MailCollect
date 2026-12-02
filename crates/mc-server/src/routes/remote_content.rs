//! M2 remote image authorizations and inert reader plans.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use axum::extract::{Path, State};
use axum::routing::{delete, get};
use axum::{Json, Router};
use mc_mail::mime::sanitize::inert_remote_images;
use mc_shared::error::ApiErrorCode;
use mc_shared::events::{ErrorEventData, ServerEvent};
use mc_shared::remote_content::{
    ExceptionInput, MAX_RESOURCES, Plan, Policy, RemovedException, Resource, SavedException, Scope,
    http_url, origin_key, sender_key,
};
use mc_store::repos::remote_content;

use crate::error::{ApiError, ApiJson};
use crate::state::AppState;

use super::messages;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/settings/remote-content", get(policy).put(save))
        .route("/api/settings/remote-content/{id}", delete(remove))
        .route("/api/messages/{id}/remote-content", get(plan))
}

async fn policy(State(state): State<AppState>) -> Result<Json<Policy>, ApiError> {
    Ok(Json(state.db.read(remote_content::read)?))
}

async fn save(
    State(state): State<AppState>,
    ApiJson(mut input): ApiJson<ExceptionInput>,
) -> Result<Json<SavedException>, ApiError> {
    if input.account_id.trim().is_empty() {
        return Err(invalid_key());
    }
    input.key = match input.scope {
        Scope::Message if !input.key.trim().is_empty() => Some(input.key),
        Scope::Message => None,
        Scope::Site => origin_key(&input.key),
        Scope::Sender => sender_key(&input.key),
    }
    .ok_or_else(invalid_key)?;
    let (saved, changed) = state.db.transaction(|tx| {
        let (exception, changed) = remote_content::put(tx, input)?;
        Ok((
            SavedException {
                exception,
                revision: remote_content::revision(tx)?,
            },
            changed,
        ))
    })?;
    if changed {
        invalidate(&state, &saved.revision);
    }
    Ok(Json(saved))
}

async fn remove(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<RemovedException>, ApiError> {
    let (revision, changed) = state.db.transaction(|tx| {
        let changed = remote_content::delete(tx, &id)?;
        Ok((remote_content::revision(tx)?, changed))
    })?;
    if changed {
        invalidate(&state, &revision);
    }
    Ok(Json(RemovedException { ok: true, revision }))
}

pub(super) fn invalidate(state: &AppState, revision: &str) {
    state.events.publish(ServerEvent::RemoteContentChanged {
        revision: revision.to_owned(),
    });
}

fn invalid_key() -> ApiError {
    ApiError::new(ApiErrorCode::InvalidInput, "远程内容例外的标识不合法")
}

async fn plan(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Plan>, ApiError> {
    let stored = messages::load_message(&state, &id)?;
    let body = match super::io::local_raw_body(&state, &stored) {
        Ok(Some(body)) => Ok(body),
        Ok(None) => messages::remote_body(&state, &stored).await,
        Err(error) => Err(error),
    };
    let raw = match body {
        Ok(remote) => remote.html,
        Err(_) => {
            state.events.publish(ServerEvent::Error(ErrorEventData {
                message: "无法取得邮件 HTML 正文，远程内容保持阻止".to_owned(),
            }));
            None
        }
    };
    let message = &stored.message;
    let policy = state
        .db
        .read(|conn| remote_content::for_message(conn, &id, &message.account_id))?
        .ok_or_else(messages::missing_message)?;
    let plan = make_plan(
        raw.as_deref(),
        policy,
        message.account_id.clone(),
        id,
        message.from_email.clone(),
    )?;
    Ok(Json(plan))
}

#[derive(Default)]
struct Resources {
    allowed: Vec<Resource>,
    blocked: BTreeSet<String>,
}

fn make_plan(
    raw: Option<&str>,
    policy: Policy,
    account: String,
    message: String,
    sender: String,
) -> Result<Plan, ApiError> {
    let revision = policy.revision.clone();
    let mut plan = Plan {
        html: None,
        resources: vec![],
        blocked_origins: vec![],
        revision,
    };
    let Some(raw) = raw.filter(|raw| !raw.trim().is_empty()) else {
        return Ok(plan);
    };
    let resources = Arc::new(Mutex::new(Resources::default()));
    let collector = Arc::clone(&resources);
    let html = inert_remote_images(raw, move |source| {
        let url = http_url(source)?;
        let origin = url.origin().ascii_serialization();
        let mut resources = collector.lock().ok()?;
        if !policy.permits(&account, &message, &sender, &origin) {
            if resources.blocked.len() < MAX_RESOURCES {
                resources.blocked.insert(origin);
            }
            return None;
        }
        let url = url.to_string();
        if let Some(existing) = resources.allowed.iter().find(|record| record.url == url) {
            return Some(existing.id.clone());
        }
        if resources.allowed.len() == MAX_RESOURCES {
            return None;
        }
        let id = format!("mc-remote-{}", resources.allowed.len());
        resources.allowed.push(Resource {
            id: id.clone(),
            origin,
            url,
        });
        Some(id)
    });
    let mut resources = resources
        .lock()
        .map_err(|_| ApiError::new(ApiErrorCode::Internal, "远程内容计划不可用"))?;
    plan.html = (!html.trim().is_empty()).then_some(html);
    plan.resources = std::mem::take(&mut resources.allowed);
    plan.blocked_origins = std::mem::take(&mut resources.blocked).into_iter().collect();
    Ok(plan)
}

#[cfg(test)]
mod tests;
