//! Sender and rule policy routes for junk handling.

use std::collections::BTreeSet;

use crate::{
    error::{ApiError, ApiJson},
    routes::search::invalid_query,
    state::AppState,
};
use axum::{
    Json, Router,
    extract::{Query, State, rejection::QueryRejection},
    routing::{get, post},
};
use mc_shared::error::ApiErrorCode;
use mc_store::repos::junk;
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Sender {
    account_id: String,
    email: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Rules {
    rule_ids: BTreeSet<String>,
}

#[derive(Serialize)]
struct OkResponse {
    ok: bool,
}

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/api/senders/block", post(block).delete(unblock))
        .route("/api/settings/junk-rules", get(get_rules).put(put_rules))
}

async fn block(
    State(state): State<AppState>,
    ApiJson(sender): ApiJson<Sender>,
) -> Result<Json<OkResponse>, ApiError> {
    set_blocked(&state, sender, true)
}

async fn unblock(
    State(state): State<AppState>,
    query: Result<Query<Sender>, QueryRejection>,
) -> Result<Json<OkResponse>, ApiError> {
    let Query(sender) = query.map_err(invalid_query)?;
    set_blocked(&state, sender, false)
}

fn set_blocked(
    state: &AppState,
    sender: Sender,
    block: bool,
) -> Result<Json<OkResponse>, ApiError> {
    let email = sender.email.trim().to_ascii_lowercase();
    let valid = email.split_once('@').is_some_and(|(local, domain)| {
        !local.is_empty() && !domain.is_empty() && !domain.contains('@')
    }) && !email.chars().any(|character| {
        character.is_whitespace() || character.is_control() || "<>,;".contains(character)
    });
    if !valid || sender.account_id.trim().is_empty() {
        return Err(ApiError::new(
            ApiErrorCode::InvalidInput,
            "需要账号和有效的发件邮箱地址",
        ));
    }
    state
        .db
        .transaction(|tx| junk::set_blocked(tx, sender.account_id.trim(), &email, block))?;
    Ok(Json(OkResponse { ok: true }))
}

async fn get_rules(State(state): State<AppState>) -> Result<Json<Rules>, ApiError> {
    Ok(Json(Rules {
        rule_ids: state.db.read(junk::rule_ids)?,
    }))
}

async fn put_rules(
    State(state): State<AppState>,
    ApiJson(input): ApiJson<Rules>,
) -> Result<Json<Rules>, ApiError> {
    if input.rule_ids.iter().any(|id| id.trim().is_empty()) {
        return Err(ApiError::new(
            ApiErrorCode::InvalidInput,
            "规则标识不能为空",
        ));
    }
    state
        .db
        .transaction(|tx| junk::replace_rules(tx, &input.rule_ids))?;
    Ok(Json(input))
}
