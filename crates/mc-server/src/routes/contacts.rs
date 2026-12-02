//! Authenticated local address book routes (API contract §15.3).

use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, patch};
use axum::{Json, Router};
use mc_shared::contacts::{
    Contact, ContactGroup, ContactResponse, CreateContact, CreateGroup, GroupResponse, List,
    Suggestion, UpdateContact, UpdateGroup,
};
use mc_shared::error::ApiErrorCode;
use mc_store::repos::contacts;
use serde::{Deserialize, Serialize};

use crate::error::{ApiError, ApiJson};
use crate::state::AppState;

/// Local contacts and groups sub-router.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/contacts", get(list_contacts).post(create_contact))
        .route(
            "/api/contacts/{id}",
            patch(update_contact).delete(delete_contact),
        )
        .route("/api/contacts/groups", get(list_groups).post(create_group))
        .route(
            "/api/contacts/groups/{id}",
            patch(update_group).delete(delete_group),
        )
        .route("/api/contacts/autocomplete", get(autocomplete))
}

#[derive(Serialize)]
struct Deleted {
    ok: bool,
}

async fn list_contacts(State(state): State<AppState>) -> Result<Json<List<Contact>>, ApiError> {
    Ok(Json(List {
        items: state.db.read(contacts::list)?,
    }))
}

async fn create_contact(
    State(state): State<AppState>,
    ApiJson(input): ApiJson<CreateContact>,
) -> Result<(StatusCode, Json<ContactResponse>), ApiError> {
    let contact = state.db.transaction(|tx| contacts::create(tx, &input))?;
    Ok((StatusCode::CREATED, Json(ContactResponse { contact })))
}

async fn update_contact(
    State(state): State<AppState>,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<UpdateContact>,
) -> Result<Json<ContactResponse>, ApiError> {
    let contact = state
        .db
        .transaction(|tx| contacts::update(tx, &id, &input))?;
    Ok(Json(ContactResponse { contact }))
}

async fn delete_contact(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Deleted>, ApiError> {
    state.db.transaction(|tx| contacts::delete(tx, &id))?;
    Ok(Json(Deleted { ok: true }))
}

async fn list_groups(State(state): State<AppState>) -> Result<Json<List<ContactGroup>>, ApiError> {
    Ok(Json(List {
        items: state.db.read(contacts::list_groups)?,
    }))
}

async fn create_group(
    State(state): State<AppState>,
    ApiJson(input): ApiJson<CreateGroup>,
) -> Result<(StatusCode, Json<GroupResponse>), ApiError> {
    let group = state
        .db
        .transaction(|tx| contacts::create_group(tx, &input))?;
    Ok((StatusCode::CREATED, Json(GroupResponse { group })))
}

async fn update_group(
    State(state): State<AppState>,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<UpdateGroup>,
) -> Result<Json<GroupResponse>, ApiError> {
    let group = state
        .db
        .transaction(|tx| contacts::update_group(tx, &id, &input))?;
    Ok(Json(GroupResponse { group }))
}

async fn delete_group(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Deleted>, ApiError> {
    state.db.transaction(|tx| contacts::delete_group(tx, &id))?;
    Ok(Json(Deleted { ok: true }))
}

#[derive(Deserialize)]
struct SuggestionQuery {
    #[serde(default)]
    q: String,
    limit: Option<usize>,
}

async fn autocomplete(
    State(state): State<AppState>,
    query: Result<Query<SuggestionQuery>, QueryRejection>,
) -> Result<Json<List<Suggestion>>, ApiError> {
    let Query(query) =
        query.map_err(|_| ApiError::new(ApiErrorCode::InvalidInput, "补全查询参数无效"))?;
    let items = state
        .db
        .read(|conn| contacts::autocomplete(conn, &query.q, query.limit.unwrap_or(20)))?;
    Ok(Json(List { items }))
}
