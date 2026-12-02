//! Category endpoints (API contract §7.1, AC-M1-12).
//!
//! 「未分类」 is a computed state, never a row: it is absent from the list and
//! refused (400 `invalid_input`) as a create/rename target and as the addressed
//! id. Store semantics — trimming, uniqueness, cascade counts and the
//! change-log row per write — live in `mc_store::repos::categories`; these
//! handlers own the HTTP contract:
//!
//! * duplicate name → 409 with the frozen envelope (code `invalid_input`);
//! * `DELETE` with rules/mail tags still attached → 409 unless `confirm=true|1`,
//!   with a readable count in the message; confirmed delete cascades;
//! * the `GET` path first runs the one-time seed pass ([`super::rules::ensure_seed_rules`])
//!   so the two starter categories are exposed once the profile exists.
//!
//! Not wired here: the contract's "category writes schedule a rule recompute"
//! side effect. No recompute job service exists in this build yet, so there is
//! nothing to schedule; the gap is reported rather than faked with a silent
//! no-op route.

use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, patch};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use mc_shared::api::{CategoryListResponse, CreateCategoryInput, UpdateCategoryInput};
use mc_shared::domain::{Category, UNCATEGORIZED_ID, UNCATEGORIZED_NAME};
use mc_shared::error::ApiErrorCode;
use mc_store::repos::categories;

use crate::error::{ApiError, ApiJson};
use crate::state::AppState;

/// Category sub-router.
pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/api/categories",
            get(list_categories).post(create_category),
        )
        .route(
            "/api/categories/{id}",
            patch(update_category).delete(delete_category),
        )
        .route(
            "/api/categories/{id}/deletion",
            get(preview_deletion).delete(confirm_deletion),
        )
}

/// `{ "category": Category }` for create/update.
#[derive(Debug, Serialize)]
struct CategoryBody {
    category: Category,
}

/// `{ "ok": true }` for delete.
#[derive(Debug, Serialize)]
struct OkBody {
    ok: bool,
}

/// `DELETE /api/categories/:id?confirm=1|true`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeleteParams {
    confirm: Option<String>,
}

impl DeleteParams {
    /// The frozen rule: only the literals `true` / `1` confirm a cascade.
    fn confirmed(&self) -> bool {
        matches!(self.confirm.as_deref(), Some("true" | "1"))
    }
}

fn invalid(message: impl Into<String>) -> ApiError {
    ApiError::new(ApiErrorCode::InvalidInput, message)
}

fn not_found() -> ApiError {
    ApiError::new(ApiErrorCode::NotFound, "分类不存在")
}

/// Rejects the computed bucket wherever a real category id is required.
fn reject_uncategorized(id: &str) -> Result<(), ApiError> {
    if id == UNCATEGORIZED_ID {
        return Err(invalid("「未分类」是计算态，不能作为分类写入"));
    }
    Ok(())
}

fn reject_computed_name(name: &str) -> Result<(), ApiError> {
    if name.trim() == UNCATEGORIZED_NAME {
        return Err(invalid("「未分类」是计算态，不能作为分类名称"));
    }
    Ok(())
}

/// `GET /api/categories` — every persisted category, creation order.
async fn list_categories(
    State(state): State<AppState>,
) -> Result<Json<CategoryListResponse>, ApiError> {
    super::rules::ensure_seed_rules(&state)?;
    Ok(Json(CategoryListResponse {
        items: state.db.read(categories::list)?,
    }))
}

/// `POST /api/categories` — 201 with the stored category.
async fn create_category(
    State(state): State<AppState>,
    ApiJson(body): ApiJson<Value>,
) -> Result<(StatusCode, Json<CategoryBody>), ApiError> {
    super::rules::ensure_seed_rules(&state)?;
    let input = parse_create(body)?;
    let category = state.db.transaction(|tx| categories::create(tx, &input))?;
    super::rules::schedule_full_recompute(&state);
    Ok((StatusCode::CREATED, Json(CategoryBody { category })))
}

/// `PATCH /api/categories/:id` — 200 with the stored category.
async fn update_category(
    State(state): State<AppState>,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<Value>,
) -> Result<Json<CategoryBody>, ApiError> {
    reject_uncategorized(&id)?;
    let patch = parse_update(body)?;
    let category = state
        .db
        .transaction(|tx| categories::update(tx, &id, &patch))?
        .ok_or_else(not_found)?;
    super::rules::schedule_full_recompute(&state);
    Ok(Json(CategoryBody { category }))
}

/// `DELETE /api/categories/:id` — cascade guarded by `confirm`.
async fn delete_category(
    State(state): State<AppState>,
    Path(id): Path<String>,
    query: Result<Query<DeleteParams>, QueryRejection>,
) -> Result<Json<OkBody>, ApiError> {
    reject_uncategorized(&id)?;
    let query = query.map_err(|_| invalid("查询参数不合法"))?;

    let result = state.db.transaction(|tx| {
        let Some(counts) = categories::cascade_counts(tx, &id)? else {
            return Ok(None);
        };
        if !query.0.confirmed() && (counts.rules > 0 || counts.mail_categories > 0) {
            return Ok(Some(Some(counts)));
        }
        categories::delete(tx, &id)?;
        Ok(Some(None))
    })?;
    match result {
        None => Err(not_found()),
        Some(Some(counts)) => Err(invalid(format!(
            "该分类下还有 {} 条规则、{} 封邮件标签，确认后一并删除",
            counts.rules, counts.mail_categories
        ))
        .with_status(StatusCode::CONFLICT)),
        Some(None) => Ok(deleted(&state)),
    }
}

fn deleted(state: &AppState) -> Json<OkBody> {
    super::rules::schedule_full_recompute(state);
    super::rules::task_dates::schedule_after_category_delete(state);
    Json(OkBody { ok: true })
}

#[derive(Debug, Deserialize)]
struct PreviewDeleteParams {
    confirm: Option<String>,
    revision: Option<String>,
}

async fn preview_deletion(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<mc_shared::task_rules::CategoryDeletionPreview>, ApiError> {
    reject_uncategorized(&id)?;
    state
        .db
        .read(|conn| categories::deletion_preview(conn, &id))?
        .map(Json)
        .ok_or_else(not_found)
}

async fn confirm_deletion(
    State(state): State<AppState>,
    Path(id): Path<String>,
    query: Result<Query<PreviewDeleteParams>, QueryRejection>,
) -> Result<Json<OkBody>, ApiError> {
    reject_uncategorized(&id)?;
    let Query(query) = query.map_err(|_| invalid("查询参数不合法"))?;
    // Evaluate the preview and remove all associations under one write lock.
    let result = state.db.transaction(|tx| {
        let Some(preview) = categories::deletion_preview(tx, &id)? else {
            return Ok(Err(not_found()));
        };
        let conflict = || invalid("请重新预览并确认删除此分类").with_status(StatusCode::CONFLICT);
        if query.confirm.as_deref() != Some("true") {
            return Ok(Err(conflict()));
        }
        let Some(revision) = query.revision.as_deref().filter(|value| !value.is_empty()) else {
            return Ok(Err(invalid("revision 必填")));
        };
        if revision != preview.revision {
            return Ok(Err(conflict()));
        }
        categories::delete(tx, &id)?;
        Ok(Ok(()))
    })?;
    result.map(|()| deleted(&state))
}

/// Turns the request body into [`CreateCategoryInput`], rejecting wrong shapes
/// with a readable 400 (the store would also reject, with a generic message).
fn parse_create(body: Value) -> Result<CreateCategoryInput, ApiError> {
    let Value::Object(mut object) = body else {
        return Err(invalid("请求体必须是 JSON 对象"));
    };
    let name = match object.remove("name") {
        Some(Value::String(name)) => name,
        _ => return Err(invalid("分类名称必填")),
    };
    reject_computed_name(&name)?;
    let enter_todo = match object.remove("enterTodo") {
        Some(Value::Bool(value)) => value,
        _ => return Err(invalid("enterTodo 必须是布尔值")),
    };
    let broadcast = match object.remove("broadcast") {
        Some(Value::Bool(value)) => value,
        _ => return Err(invalid("broadcast 必须是布尔值")),
    };
    Ok(CreateCategoryInput {
        name,
        enter_todo,
        broadcast,
    })
}

/// Turns the request body into [`UpdateCategoryInput`]; absent fields stay
/// absent so the store keeps their current value.
fn parse_update(body: Value) -> Result<UpdateCategoryInput, ApiError> {
    let Value::Object(mut object) = body else {
        return Err(invalid("请求体必须是 JSON 对象"));
    };
    let name = match object.remove("name") {
        Some(Value::String(name)) => {
            reject_computed_name(&name)?;
            Some(name)
        }
        Some(_) => return Err(invalid("分类名称必须是字符串")),
        None => None,
    };
    let enter_todo = match object.remove("enterTodo") {
        Some(Value::Bool(value)) => Some(value),
        Some(_) => return Err(invalid("enterTodo 必须是布尔值")),
        None => None,
    };
    let broadcast = match object.remove("broadcast") {
        Some(Value::Bool(value)) => Some(value),
        Some(_) => return Err(invalid("broadcast 必须是布尔值")),
        None => None,
    };
    Ok(UpdateCategoryInput {
        name,
        enter_todo,
        broadcast,
    })
}

#[cfg(test)]
mod tests {
    use crate::app::test_support::{TEST_TOKEN, TestServer};

    const PROFILE: &str =
        r#"{"displayName":"张三","aliases":["San Zhang"],"emails":["me@example.com"]}"#;

    async fn onboard(server: &TestServer) {
        let response = server
            .call("PUT", "/api/profile", Some(TEST_TOKEN), Some(PROFILE))
            .await;
        assert_eq!(response.status, 200, "profile saves");
    }

    async fn create(server: &TestServer, body: &str) -> (u16, serde_json::Value) {
        let response = server
            .call("POST", "/api/categories", Some(TEST_TOKEN), Some(body))
            .await;
        (response.status, response.json())
    }

    async fn items(server: &TestServer) -> Vec<serde_json::Value> {
        let response = server
            .call("GET", "/api/categories", Some(TEST_TOKEN), None)
            .await;
        assert_eq!(response.status, 200);
        response.json()["items"]
            .as_array()
            .cloned()
            .expect("items array")
    }

    #[test]
    fn the_frozen_uncategorized_constants_are_the_shared_ones() {
        assert_eq!(mc_shared::domain::UNCATEGORIZED_ID, "__uncategorized__");
        assert_eq!(mc_shared::domain::UNCATEGORIZED_NAME, "未分类");
    }

    #[tokio::test]
    async fn listing_before_onboarding_is_empty_and_after_onboarding_exposes_the_seed_categories() {
        let server = TestServer::start().await;

        assert!(
            items(&server).await.is_empty(),
            "no seeds before a profile exists"
        );

        onboard(&server).await;
        let seeded = items(&server).await;
        let names: Vec<&str> = seeded
            .iter()
            .filter_map(|category| category["name"].as_str())
            .collect();
        assert_eq!(names, ["点名给我", "群发/通知"], "both starter categories");

        // A second read must not duplicate anything (the seed marker).
        assert_eq!(items(&server).await.len(), 2);
    }

    #[tokio::test]
    async fn create_trims_flags_and_rejects_duplicates_and_the_computed_bucket() {
        let server = TestServer::start().await;

        let (status, body) = create(
            &server,
            r#"{"name":"  工作 ","enterTodo":true,"broadcast":false}"#,
        )
        .await;
        assert_eq!(status, 201);
        assert_eq!(body["category"]["name"], "工作");
        assert_eq!(body["category"]["enterTodo"], true);
        assert_eq!(body["category"]["broadcast"], false);
        assert!(
            body["category"]["id"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
        );

        let (status, body) = create(
            &server,
            r#"{"name":"工作","enterTodo":false,"broadcast":false}"#,
        )
        .await;
        assert_eq!(status, 409, "duplicate name is a conflict");
        assert_eq!(body["error"]["code"], "invalid_input");

        let (status, _) = create(
            &server,
            r#"{"name":"未分类","enterTodo":false,"broadcast":false}"#,
        )
        .await;
        assert_eq!(status, 400, "the computed bucket cannot be a category");

        let (status, _) = create(
            &server,
            r#"{"name":"   ","enterTodo":false,"broadcast":false}"#,
        )
        .await;
        assert_eq!(status, 400);

        let (status, _) = create(&server, r#"{"name":"x","enterTodo":"yes"}"#).await;
        assert_eq!(status, 400, "a wrong flag type is invalid input");
    }

    #[tokio::test]
    async fn patch_is_partial_and_refuses_the_computed_bucket() {
        let server = TestServer::start().await;
        let (_, created) = create(
            &server,
            r#"{"name":"工作","enterTodo":true,"broadcast":false}"#,
        )
        .await;
        let id = created["category"]["id"].as_str().expect("id").to_owned();

        let response = server
            .call(
                "PATCH",
                &format!("/api/categories/{id}"),
                Some(TEST_TOKEN),
                Some(r#"{"name":"私事"}"#),
            )
            .await;
        assert_eq!(response.status, 200);
        assert_eq!(response.json()["category"]["name"], "私事");
        assert_eq!(
            response.json()["category"]["enterTodo"],
            true,
            "absent fields keep their value"
        );

        let response = server
            .call(
                "PATCH",
                "/api/categories/__uncategorized__",
                Some(TEST_TOKEN),
                Some(r#"{"name":"x"}"#),
            )
            .await;
        assert_eq!(response.status, 400);

        let response = server
            .call(
                "PATCH",
                "/api/categories/missing",
                Some(TEST_TOKEN),
                Some(r#"{"name":"x"}"#),
            )
            .await;
        assert_eq!(response.status, 404);

        let response = server
            .call(
                "PATCH",
                &format!("/api/categories/{id}"),
                Some(TEST_TOKEN),
                Some(r#"{"name":"未分类"}"#),
            )
            .await;
        assert_eq!(response.status, 400);
    }

    #[tokio::test]
    async fn deleting_a_non_empty_category_needs_confirmation_and_cascades_its_rules() {
        let server = TestServer::start().await;
        let (_, created) = create(
            &server,
            r#"{"name":"工作","enterTodo":true,"broadcast":false}"#,
        )
        .await;
        let category_id = created["category"]["id"].as_str().expect("id").to_owned();

        let rule = serde_json::json!({
            "name": "发票",
            "categoryId": category_id,
            "tree": {"kind": "field", "field": "subject", "op": "contains", "value": "发票"},
        })
        .to_string();
        let response = server
            .call("POST", "/api/rules", Some(TEST_TOKEN), Some(&rule))
            .await;
        assert_eq!(response.status, 201);

        let response = server
            .call(
                "DELETE",
                &format!("/api/categories/{category_id}"),
                Some(TEST_TOKEN),
                None,
            )
            .await;
        assert_eq!(response.status, 409, "a non-empty category needs a confirm");
        let message = response.json()["error"]["message"]
            .as_str()
            .expect("message")
            .to_owned();
        assert!(
            message.contains('1'),
            "the message names the cascade size: {message}"
        );

        let response = server
            .call(
                "DELETE",
                &format!("/api/categories/{category_id}?confirm=1"),
                Some(TEST_TOKEN),
                None,
            )
            .await;
        assert_eq!(response.status, 200);
        assert_eq!(response.json(), serde_json::json!({"ok": true}));

        let rules = server
            .call("GET", "/api/rules", Some(TEST_TOKEN), None)
            .await;
        assert_eq!(rules.status, 200);
        assert!(
            rules.json()["items"]
                .as_array()
                .expect("items")
                .iter()
                .all(|rule| rule["name"] != "发票"),
            "the confirmed delete cascaded the rule"
        );
    }

    #[tokio::test]
    async fn delete_refuses_the_computed_bucket_and_unknown_ids() {
        let server = TestServer::start().await;

        let response = server
            .call(
                "DELETE",
                "/api/categories/__uncategorized__?confirm=true",
                Some(TEST_TOKEN),
                None,
            )
            .await;
        assert_eq!(response.status, 400);

        let response = server
            .call("DELETE", "/api/categories/missing", Some(TEST_TOKEN), None)
            .await;
        assert_eq!(response.status, 404);
    }
}
