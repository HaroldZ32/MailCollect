//! Calendar, invitation and ICS endpoints.

mod import;
pub(crate) use import::{visit as visit_ics, write as write_ics};

use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::QueryRejection},
    http::StatusCode,
    routing::{get, post},
};
use mc_shared::{
    calendar::{
        CalendarInput, CalendarOccurrence, CalendarPatch, InviteView, Item, Items, Receipt,
        Respond, time,
    },
    error::ApiErrorCode,
    events::ServerEvent,
};
use mc_store::{db::StoreError, repos::calendar};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    error::{ApiError, ApiJson},
    state::AppState,
};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/calendar", get(list).post(create))
        .route("/api/calendar/{id}", get(load).patch(patch).delete(delete))
        .route("/api/invites", get(invites))
        .route("/api/invites/{id}/respond", post(respond))
        .merge(import::router())
}

pub(crate) fn invalid() -> ApiError {
    ApiError::new(ApiErrorCode::InvalidInput, "日历数据或范围不合法")
}
fn not_found() -> ApiError {
    ApiError::new(ApiErrorCode::NotFound, "日历项或邀请不存在")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Range {
    from: String,
    to: String,
}

async fn list(
    State(state): State<AppState>,
    query: Result<Query<Range>, QueryRejection>,
) -> Result<Json<Items<CalendarOccurrence>>, ApiError> {
    let Query(query) = query.map_err(|_| invalid())?;
    let (from, to) = time::range(&query.from, &query.to).map_err(|_| invalid())?;
    let items = state
        .db
        .read(|conn| calendar::occurrences(conn, from, to))?;
    Ok(Json(Items { items }))
}

async fn create(
    State(state): State<AppState>,
    ApiJson(input): ApiJson<CalendarInput>,
) -> Result<(StatusCode, Json<Item>), ApiError> {
    let item = state.db.transaction(|conn| calendar::create(conn, input))?;
    publish_item(&state, item.id.clone());
    Ok((StatusCode::CREATED, Json(Item { item })))
}

async fn load(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Item>, ApiError> {
    let item = state
        .db
        .read(|conn| calendar::get(conn, &id))?
        .ok_or_else(not_found)?;
    Ok(Json(Item { item }))
}

async fn patch(
    State(state): State<AppState>,
    Path(id): Path<String>,
    ApiJson(patch): ApiJson<CalendarPatch>,
) -> Result<Json<Item>, ApiError> {
    let (item, changed) = state.db.transaction(|conn| {
        let old = calendar::get(conn, &id)?;
        let next = calendar::patch(conn, &id, patch)?;
        let changed =
            old.as_ref().map(|item| &item.revision) != next.as_ref().map(|item| &item.revision);
        Ok((next, changed))
    })?;
    let item = item.ok_or_else(not_found)?;
    if changed {
        publish_item(&state, item.id.clone());
    }
    Ok(Json(Item { item }))
}

async fn delete(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    if !state.db.transaction(|conn| calendar::delete(conn, &id))? {
        return Err(not_found());
    }
    publish_item(&state, id);
    Ok(Json(json!({"ok":true})))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct InviteQuery {
    message_id: String,
}

async fn invites(
    State(state): State<AppState>,
    query: Result<Query<InviteQuery>, QueryRejection>,
) -> Result<Json<Items<InviteView>>, ApiError> {
    let Query(query) = query.map_err(|_| invalid())?;
    let items = state
        .db
        .read(|conn| calendar::list_invites(conn, &query.message_id))?
        .ok_or_else(not_found)?;
    Ok(Json(Items { items }))
}

async fn respond(
    State(state): State<AppState>,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<Respond>,
) -> Result<(StatusCode, Json<Receipt>), ApiError> {
    if input.revision.is_empty() || input.revision.len() > 128 {
        return Err(invalid());
    }
    let status = input.status;
    let _transition = state
        .outbox_transition
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let result = state
        .db
        .transaction(|conn| {
            calendar::respond(conn, &id, input, |invite, event, attendee| {
                mc_mail::imip::outgoing(invite, event, attendee, status)
                    .map_err(|_| StoreError::Conflict("invalid invite reply address".to_owned()))
            })
        })?
        .ok_or_else(not_found)?;
    publish_changes(&state, result.changes);
    if let Some(item) = result.outbox {
        super::send::announce(&state, &item, None, None);
        state.outbox_ready.notify_one();
    }
    Ok((StatusCode::ACCEPTED, Json(result.receipt)))
}

pub(crate) fn receive(
    conn: &rusqlite::Connection,
    account_id: &str,
    message_id: &str,
    mime: &[u8],
    zone: &str,
) -> mc_store::db::Result<Vec<calendar::Changes>> {
    let mut changes = Vec::new();
    for (method, parsed) in mc_mail::imip::invitations(mime, zone) {
        if let Some(organizer) = parsed.organizer {
            changes.push(calendar::receive(
                conn,
                calendar::Incoming {
                    account_id: account_id.to_owned(),
                    message_id: message_id.to_owned(),
                    uid: parsed.uid,
                    organizer,
                    sequence: parsed.sequence,
                    input: parsed.input,
                    cancelled: method == mc_mail::ics::Method::Cancel,
                    actionable: parsed.actionable,
                    has_time: parsed.has_time,
                },
            )?);
        }
    }
    Ok(changes)
}

pub(crate) fn publish_changes(state: &AppState, changes: calendar::Changes) {
    if let Some(id) = changes.item {
        publish_item(state, id);
    }
    if let Some(invite) = changes.invite {
        state.events.publish(ServerEvent::InviteChanged {
            invite_id: invite.id,
            message_id: invite.message_id,
        });
    }
}

fn publish_item(state: &AppState, id: String) {
    state
        .events
        .publish(ServerEvent::CalendarChanged { item_id: id });
}
