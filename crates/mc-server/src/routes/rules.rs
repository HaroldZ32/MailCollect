//! Rule endpoints (API contract §7.2, AC-M1-12/13) and the one-time seed pass.
//!
//! The handlers own the HTTP contract; persistence — name trimming, category
//! existence, AST shape guards, ordered display, change-log rows and the seed
//! tombstone — lives in `mc_store::repos::rules`. The route layer adds the
//! *full* AST validation the store deliberately leaves to it:
//! [`mc_rules::parse::parse_rule_tree`] checks the wire node against the frozen
//! field/operator vocabulary, the value-kind matrix, the `which` basis, the
//! semantic-expression length and the logical nesting limit
//! [`mc_shared::rules::RULE_MAX_DEPTH`] (8). Every rejection is a 400 whose
//! message carries the `path: code message` form of each typed [`RuleIssue`]
//! and never a panic.
//!
//! ## Seed rules
//!
//! The two starter rules (「点名给我」 / 「群发/通知」, `mc_rules::seeds`) are
//! exposed by `GET /api/rules` like ordinary rules, and both read routes run
//! [`ensure_seed_rules`] first. That pass is guarded by the store's
//! `rules_seeded` marker, so it creates the starter rows exactly once after the
//! first profile exists and never replays a rule the user deleted afterwards.
//! Boot-time seeding has not landed yet; doing the first pass lazily keeps the
//! frozen listing contract true on a fresh store, and the shared marker makes a
//! later boot implementation a no-op. Because the store's public create API
//! assigns fresh ids, the rows are ordinary rules with ordinary ids — the
//! `seed-rule-*` stable-id reconcile path (profile-save re-expansion, tree-hash
//! edit detection) still needs store support and is reported as a gap, not
//! faked here.
//!
//! Not implemented here: the `/api/rules/recompute` endpoints and the
//! "rule/category writes schedule a recompute" side effect. No recompute job
//! service exists in this build yet; the gap is reported to the lead instead of
//! shipping a route that pretends to have queued work.

use std::collections::HashMap;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use serde::Serialize;
use serde_json::{Map, Value, json};

use mc_rules::parse;
use mc_rules::seeds::{self, SeedIdentity};
use mc_shared::api::{
    CreateCategoryInput, CreateRuleInput, ReorderRulesInput, RuleListResponse, UpdateRuleInput,
};
use mc_shared::domain::{Rule, UNCATEGORIZED_ID, UNCATEGORIZED_NAME};
use mc_shared::error::ApiErrorCode;
use mc_shared::rules::RuleNode;
use mc_store::change_log::{self, Op};
use mc_store::db::StoreError;
use mc_store::repos::{categories, profile, rules};

use crate::error::{ApiError, ApiJson};
use crate::state::AppState;

/// Rule sub-router.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/rules", get(list_rules).post(create_rule))
        .route("/api/rules/reorder", post(reorder_rules))
        .route("/api/rules/{id}", patch(update_rule).delete(delete_rule))
}

/// `{ "rule": Rule }` for create/update.
#[derive(Debug, Serialize)]
struct RuleBody {
    rule: Rule,
}

/// `{ "items": Rule[] }` for reorder (the list DTO is reused for `GET`).
#[derive(Debug, Serialize)]
struct RulesBody {
    items: Vec<Rule>,
}

/// `{ "ok": true }` for delete.
#[derive(Debug, Serialize)]
struct OkBody {
    ok: bool,
}

fn invalid(message: impl Into<String>) -> ApiError {
    ApiError::new(ApiErrorCode::InvalidInput, message)
}

fn rule_not_found() -> ApiError {
    ApiError::new(ApiErrorCode::NotFound, "规则不存在")
}

fn reject_uncategorized(id: &str) -> Result<(), ApiError> {
    if id == UNCATEGORIZED_ID {
        return Err(invalid("「未分类」是计算态，不能作为规则目标分类"));
    }
    Ok(())
}

fn reject_computed_name(name: &str) -> Result<(), ApiError> {
    if name.trim() == UNCATEGORIZED_NAME {
        return Err(invalid("「未分类」是计算态，不能作为名称"));
    }
    Ok(())
}

/// Runs the one-time starter-rule pass after the first profile exists.
///
/// Guarded by the store's `rules_seeded` marker, and every created row goes
/// through the ordinary repositories, so the change log and the tombstones are
/// the same as for any user write. A profile-less store is left alone: the
/// frozen starter set is created "after first-run onboarding" (contract §7.2).
///
/// # Errors
///
/// Returns [`ApiError`] for a store failure, or a 500 when the built-in seed
/// trees somehow fail the AST boundary (a programming error, logged).
pub(crate) fn ensure_seed_rules(state: &AppState) -> Result<(), ApiError> {
    let Some(profile) = state.db.read(profile::get)? else {
        return Ok(());
    };
    let identity = SeedIdentity {
        names: std::iter::once(profile.display_name)
            .chain(profile.aliases)
            .collect(),
        emails: profile.emails,
    };

    state.db.transaction(|tx| {
        if rules::seed_marker(tx, seeds::META_RULES_SEEDED)?.is_some() {
            return Ok(());
        }
        let entities = seeds::build_seed_entities(Some(&identity)).map_err(|error| {
            tracing::error!(error = %error, "built-in seed rules failed the AST boundary");
            StoreError::Data("seed rules could not be built".to_owned())
        })?;

        // Categories first: reuse a same-named row the user already created
        // instead of failing on the unique name.
        for seed_category in &entities.categories {
            let exists = categories::list(tx)?
                .iter()
                .any(|category| category.name == seed_category.name);
            if exists {
                continue;
            }
            categories::create(
                tx,
                &CreateCategoryInput {
                    name: seed_category.name.clone(),
                    enter_todo: seed_category.enter_todo,
                    broadcast: seed_category.broadcast,
                },
            )?;
        }

        // The seed entities carry stable placeholder ids for their categories;
        // the stored rows own their ids, so map stable id -> name -> stored row.
        let category_names: HashMap<&str, &str> = entities
            .categories
            .iter()
            .map(|category| (category.id.as_str(), category.name.as_str()))
            .collect();
        let stored = categories::list(tx)?;
        let existing_rules = rules::list(tx)?;
        for seed_rule in &entities.rules {
            if existing_rules
                .iter()
                .any(|rule| rule.name == seed_rule.name)
            {
                continue;
            }
            let Some(category_name) = category_names.get(seed_rule.category_id.as_str()) else {
                continue;
            };
            let Some(category) = stored
                .iter()
                .find(|category| &category.name == category_name)
            else {
                continue;
            };
            rules::create(
                tx,
                &CreateRuleInput {
                    name: seed_rule.name.clone(),
                    category_id: category.id.clone(),
                    tree: seed_rule.tree.clone(),
                    enabled: Some(seed_rule.enabled),
                    order: Some(seed_rule.order),
                },
            )?;
        }

        // The marker is the "created exactly once" contract (C3): a deleted
        // seed is never replayed, whatever rows the user removed afterwards.
        if rules::set_seed_marker(tx, seeds::META_RULES_SEEDED)? {
            change_log::append(
                tx,
                "seed_markers",
                seeds::META_RULES_SEEDED,
                Op::Insert,
                &json!({ "key": seeds::META_RULES_SEEDED }).to_string(),
            )?;
        }
        Ok(())
    })?;
    Ok(())
}

/// `GET /api/rules` — every rule in display order, seeds included.
async fn list_rules(State(state): State<AppState>) -> Result<Json<RuleListResponse>, ApiError> {
    ensure_seed_rules(&state)?;
    Ok(Json(RuleListResponse {
        items: state.db.read(rules::list)?,
    }))
}

/// `POST /api/rules` — 201 with the stored rule.
async fn create_rule(
    State(state): State<AppState>,
    ApiJson(body): ApiJson<Value>,
) -> Result<(StatusCode, Json<RuleBody>), ApiError> {
    // Seed before the insert so a user rule is appended AFTER the starter set
    // (order 2, 3, ...) instead of colliding with it on a fresh store.
    ensure_seed_rules(&state)?;
    let input = parse_create(body)?;
    let rule = state.db.transaction(|tx| rules::create(tx, &input))?;
    Ok((StatusCode::CREATED, Json(RuleBody { rule })))
}

/// `PATCH /api/rules/:id` — 200 with the stored rule; absent fields unchanged.
async fn update_rule(
    State(state): State<AppState>,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<Value>,
) -> Result<Json<RuleBody>, ApiError> {
    let patch = parse_update(body)?;
    let rule = state
        .db
        .transaction(|tx| rules::update(tx, &id, &patch))?
        .ok_or_else(rule_not_found)?;
    Ok(Json(RuleBody { rule }))
}

/// `DELETE /api/rules/:id` — 200 `{ok:true}`; the store writes the tombstone.
async fn delete_rule(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<OkBody>, ApiError> {
    if !state.db.transaction(|tx| rules::delete(tx, &id))? {
        return Err(rule_not_found());
    }
    Ok(Json(OkBody { ok: true }))
}

/// `POST /api/rules/reorder` — 200 with the list in its new order.
async fn reorder_rules(
    State(state): State<AppState>,
    ApiJson(body): ApiJson<ReorderRulesInput>,
) -> Result<Json<RulesBody>, ApiError> {
    let items = state.db.transaction(|tx| rules::reorder(tx, &body.ids))?;
    Ok(Json(RulesBody { items }))
}

/* ------------------------------- body parsing -------------------------------- */

/// Turns the request body into [`CreateRuleInput`], validating the tree through
/// the frozen AST boundary before the store sees it.
fn parse_create(body: Value) -> Result<CreateRuleInput, ApiError> {
    let Value::Object(mut object) = body else {
        return Err(invalid("请求体必须是 JSON 对象"));
    };
    let name = take_string(&mut object, "name", "规则名称")?;
    reject_computed_name(&name)?;
    let category_id = take_string(&mut object, "categoryId", "目标分类")?;
    reject_uncategorized(&category_id)?;
    let tree = take_required_tree(&mut object)?;
    let enabled = take_optional_bool(&mut object, "enabled")?;
    let order = take_optional_order(&mut object)?;
    Ok(CreateRuleInput {
        name,
        category_id,
        tree,
        enabled,
        order,
    })
}

/// Turns the request body into [`UpdateRuleInput`]; absent fields stay absent.
fn parse_update(body: Value) -> Result<UpdateRuleInput, ApiError> {
    let Value::Object(mut object) = body else {
        return Err(invalid("请求体必须是 JSON 对象"));
    };
    let name = take_optional_string(&mut object, "name", "规则名称")?;
    if let Some(name) = &name {
        reject_computed_name(name)?;
    }
    let category_id = take_optional_string(&mut object, "categoryId", "目标分类")?;
    if let Some(category_id) = &category_id {
        reject_uncategorized(category_id)?;
    }
    let tree = take_optional_tree(&mut object)?;
    let enabled = take_optional_bool(&mut object, "enabled")?;
    let order = take_optional_order(&mut object)?;
    Ok(UpdateRuleInput {
        name,
        category_id,
        tree,
        enabled,
        order,
    })
}

fn take_string(
    object: &mut Map<String, Value>,
    key: &str,
    label: &str,
) -> Result<String, ApiError> {
    match object.remove(key) {
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Err(invalid(format!("{label}不能为空")))
            } else {
                Ok(trimmed.to_owned())
            }
        }
        Some(_) => Err(invalid(format!("{label}必须是字符串"))),
        None => Err(invalid(format!("{label}必填"))),
    }
}

fn take_optional_string(
    object: &mut Map<String, Value>,
    key: &str,
    label: &str,
) -> Result<Option<String>, ApiError> {
    match object.remove(key) {
        None => Ok(None),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Err(invalid(format!("{label}不能为空")))
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
        Some(_) => Err(invalid(format!("{label}必须是字符串"))),
    }
}

fn take_optional_bool(
    object: &mut Map<String, Value>,
    key: &str,
) -> Result<Option<bool>, ApiError> {
    match object.remove(key) {
        None => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(value)),
        Some(_) => Err(invalid(format!("{key} 必须是布尔值"))),
    }
}

fn take_optional_order(object: &mut Map<String, Value>) -> Result<Option<i32>, ApiError> {
    match object.remove("order") {
        None => Ok(None),
        Some(Value::Number(number)) => {
            let order = number
                .as_i64()
                .and_then(|value| i32::try_from(value).ok())
                .ok_or_else(|| invalid("order 必须是 32 位整数"))?;
            Ok(Some(order))
        }
        Some(_) => Err(invalid("order 必须是 32 位整数")),
    }
}

fn take_required_tree(object: &mut Map<String, Value>) -> Result<RuleNode, ApiError> {
    let value = object.remove("tree").ok_or_else(|| invalid("条件树必填"))?;
    validate_tree(&value)
}

fn take_optional_tree(object: &mut Map<String, Value>) -> Result<Option<RuleNode>, ApiError> {
    match object.remove("tree") {
        None => Ok(None),
        Some(value) => validate_tree(&value).map(Some),
    }
}

/// Validates one wire tree with the frozen AST boundary and returns the bare
/// wire node the store persists.
///
/// A rejection carries the typed issues in `path: code message` form, so the
/// UI can point at the offending node.
fn validate_tree(value: &Value) -> Result<RuleNode, ApiError> {
    parse::parse_rule_tree(value)
        .map(|tree| tree.to_wire())
        .map_err(|error| invalid(format!("条件树不合法：{error}")))
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use crate::app::test_support::{TEST_TOKEN, TestServer};

    const PROFILE: &str =
        r#"{"displayName":"张三","aliases":["San Zhang"],"emails":["me@example.com"]}"#;

    async fn onboard(server: &TestServer) {
        let response = server
            .call("PUT", "/api/profile", Some(TEST_TOKEN), Some(PROFILE))
            .await;
        assert_eq!(response.status, 200, "profile saves");
    }

    async fn rule_items(server: &TestServer) -> Vec<Value> {
        let response = server
            .call("GET", "/api/rules", Some(TEST_TOKEN), None)
            .await;
        assert_eq!(response.status, 200);
        response.json()["items"]
            .as_array()
            .cloned()
            .expect("items array")
    }

    async fn create_category(server: &TestServer, name: &str) -> String {
        let body = json!({"name": name, "enterTodo": true, "broadcast": false}).to_string();
        let response = server
            .call("POST", "/api/categories", Some(TEST_TOKEN), Some(&body))
            .await;
        assert_eq!(response.status, 201, "category created");
        response.json()["category"]["id"]
            .as_str()
            .expect("category id")
            .to_owned()
    }

    fn field_tree(field: &str, op: &str, value: Option<Value>) -> Value {
        let mut node = json!({"kind": "field", "field": field, "op": op});
        if let Some(value) = value {
            node["value"] = value;
        }
        node
    }

    async fn create_rule(
        server: &TestServer,
        name: &str,
        category_id: &str,
        tree: Value,
    ) -> (u16, Value) {
        let body = json!({
            "name": name,
            "categoryId": category_id,
            "tree": tree,
        })
        .to_string();
        let response = server
            .call("POST", "/api/rules", Some(TEST_TOKEN), Some(&body))
            .await;
        (response.status, response.json())
    }

    /// `depth` nested single-child AND groups around one field leaf.
    fn nested(depth: usize) -> Value {
        let mut node = field_tree("subject", "contains", Some(json!("x")));
        for _ in 0..depth {
            node = json!({"kind": "and", "children": [node]});
        }
        node
    }

    #[tokio::test]
    async fn seed_rules_appear_once_after_onboarding_in_frozen_order() {
        let server = TestServer::start().await;

        assert!(
            rule_items(&server).await.is_empty(),
            "no starter rules before a profile exists"
        );

        onboard(&server).await;
        let seeded = rule_items(&server).await;
        let names: Vec<&str> = seeded
            .iter()
            .filter_map(|rule| rule["name"].as_str())
            .collect();
        assert_eq!(names, ["点名给我", "群发/通知"]);
        let orders: Vec<i64> = seeded
            .iter()
            .map(|rule| rule["order"].as_i64().expect("order"))
            .collect();
        assert_eq!(orders, [0, 1], "the frozen seed order");
        assert!(seeded.iter().all(|rule| rule["enabled"] == true));
        assert!(
            seeded
                .iter()
                .all(|rule| rule["categoryId"].as_str().is_some_and(|id| !id.is_empty())),
            "each seed rule targets a stored category"
        );
        assert!(
            seeded.iter().all(|rule| rule["tree"]["kind"]
                .as_str()
                .is_some_and(|kind| !kind.is_empty())),
            "the tree is exposed in its bare wire form"
        );

        assert_eq!(
            rule_items(&server).await.len(),
            2,
            "no replay on repeated reads"
        );
    }

    #[tokio::test]
    async fn a_deleted_seed_rule_is_never_replayed() {
        let server = TestServer::start().await;
        onboard(&server).await;

        let seeded = rule_items(&server).await;
        let personal = seeded
            .iter()
            .find(|rule| rule["name"] == "点名给我")
            .expect("personal seed")
            .clone();
        let id = personal["id"].as_str().expect("id").to_owned();

        let response = server
            .call(
                "DELETE",
                &format!("/api/rules/{id}"),
                Some(TEST_TOKEN),
                None,
            )
            .await;
        assert_eq!(response.status, 200);
        assert_eq!(response.json(), json!({"ok": true}));

        let remaining = rule_items(&server).await;
        assert_eq!(remaining.len(), 1, "the deleted seed stays deleted");
        assert_eq!(remaining[0]["name"], "群发/通知");
    }

    #[tokio::test]
    async fn create_defaults_enabled_and_appends_the_order() {
        let server = TestServer::start().await;
        onboard(&server).await;
        let category_id = create_category(&server, "工作").await;

        let tree = field_tree("subject", "contains", Some(json!("发票")));
        let (status, body) = create_rule(&server, "发票", &category_id, tree.clone()).await;
        assert_eq!(status, 201);
        assert_eq!(body["rule"]["enabled"], true, "enabled defaults to true");
        assert_eq!(body["rule"]["order"], 2, "appended after the two seeds");
        assert_eq!(body["rule"]["categoryId"], category_id);
        assert_eq!(body["rule"]["tree"], tree);
    }

    #[tokio::test]
    async fn the_ast_boundary_rejects_depth_over_eight_and_bad_leaf_shapes() {
        let server = TestServer::start().await;
        onboard(&server).await;
        let category_id = create_category(&server, "工作").await;

        let (status, body) = create_rule(&server, "ok", &category_id, nested(8)).await;
        assert_eq!(status, 201, "depth 8 is the inclusive limit: {body}");

        let (status, body) = create_rule(&server, "too-deep", &category_id, nested(9)).await;
        assert_eq!(status, 400);
        let message = body["error"]["message"].as_str().expect("message");
        assert!(
            message.contains("depth_exceeded"),
            "typed issue code in the message: {message}"
        );
        assert!(
            message.contains("children.0") && message.contains(".kind"),
            "the issue carries a dotted path to the offending node: {message}"
        );

        let (status, body) = create_rule(
            &server,
            "bad-op",
            &category_id,
            field_tree("subject", "gt", Some(json!(1))),
        )
        .await;
        assert_eq!(status, 400);
        assert!(
            body["error"]["message"]
                .as_str()
                .expect("message")
                .contains("operator_not_allowed")
        );

        let (status, body) = create_rule(
            &server,
            "missing-value",
            &category_id,
            field_tree("subject", "contains", None),
        )
        .await;
        assert_eq!(status, 400);
        assert!(
            body["error"]["message"]
                .as_str()
                .expect("message")
                .contains("value_missing")
        );

        let (status, _) = create_rule(
            &server,
            "empty-group",
            &category_id,
            json!({"kind":"and","children":[]}),
        )
        .await;
        assert_eq!(status, 400);

        let (status, _) = create_rule(&server, "not-an-object", &category_id, json!("nope")).await;
        assert_eq!(status, 400);

        let body = json!({"name": "no-tree", "categoryId": category_id}).to_string();
        let response = server
            .call("POST", "/api/rules", Some(TEST_TOKEN), Some(&body))
            .await;
        assert_eq!(response.status, 400, "tree is required");
    }

    #[tokio::test]
    async fn create_rejects_unknown_and_computed_categories() {
        let server = TestServer::start().await;
        onboard(&server).await;
        let tree = field_tree("subject", "contains", Some(json!("x")));

        let (status, _) = create_rule(&server, "missing", "missing-category", tree.clone()).await;
        assert_eq!(status, 404);

        let (status, body) = create_rule(&server, "uncat", "__uncategorized__", tree.clone()).await;
        assert_eq!(status, 400);
        assert_eq!(body["error"]["code"], "invalid_input");

        let (status, _) = create_rule(&server, "   ", "missing-category", tree).await;
        assert_eq!(status, 400, "a blank name is invalid input");
    }

    #[tokio::test]
    async fn patch_is_partial_and_revalidates_the_tree_and_target() {
        let server = TestServer::start().await;
        onboard(&server).await;
        let category_id = create_category(&server, "工作").await;
        let other_category = create_category(&server, "私事").await;
        let tree = field_tree("subject", "contains", Some(json!("发票")));
        let (_, created) = create_rule(&server, "发票", &category_id, tree.clone()).await;
        let id = created["rule"]["id"].as_str().expect("id").to_owned();

        let response = server
            .call(
                "PATCH",
                &format!("/api/rules/{id}"),
                Some(TEST_TOKEN),
                Some(r#"{"enabled":false,"categoryId":"__placeholder__"}"#),
            )
            .await;
        assert_eq!(
            response.status, 404,
            "the placeholder category does not exist"
        );

        let patch = json!({"enabled": false, "name": "  发票提醒  "}).to_string();
        let response = server
            .call(
                "PATCH",
                &format!("/api/rules/{id}"),
                Some(TEST_TOKEN),
                Some(&patch),
            )
            .await;
        assert_eq!(response.status, 200);
        assert_eq!(response.json()["rule"]["name"], "发票提醒");
        assert_eq!(response.json()["rule"]["enabled"], false);
        assert_eq!(
            response.json()["rule"]["tree"],
            tree,
            "an absent tree is kept"
        );
        assert_eq!(response.json()["rule"]["categoryId"], category_id);

        let rebind = json!({"categoryId": other_category}).to_string();
        let response = server
            .call(
                "PATCH",
                &format!("/api/rules/{id}"),
                Some(TEST_TOKEN),
                Some(&rebind),
            )
            .await;
        assert_eq!(response.status, 200);
        assert_eq!(response.json()["rule"]["categoryId"], other_category);

        let bad_tree = json!({"tree": nested(9)}).to_string();
        let response = server
            .call(
                "PATCH",
                &format!("/api/rules/{id}"),
                Some(TEST_TOKEN),
                Some(&bad_tree),
            )
            .await;
        assert_eq!(response.status, 400);
        assert!(
            response.json()["error"]["message"]
                .as_str()
                .expect("message")
                .contains("depth_exceeded")
        );

        let response = server
            .call(
                "PATCH",
                "/api/rules/missing",
                Some(TEST_TOKEN),
                Some(r#"{"enabled":true}"#),
            )
            .await;
        assert_eq!(response.status, 404);
    }

    #[tokio::test]
    async fn reorder_rewrites_display_order_and_folds_duplicates() {
        let server = TestServer::start().await;
        onboard(&server).await;
        let category_id = create_category(&server, "工作").await;
        let (_, created) = create_rule(
            &server,
            "发票",
            &category_id,
            field_tree("subject", "contains", Some(json!("发票"))),
        )
        .await;
        assert_eq!(created["rule"]["order"], 2);

        let before = rule_items(&server).await;
        let mut ids: Vec<String> = before
            .iter()
            .filter_map(|rule| rule["id"].as_str().map(str::to_owned))
            .collect();
        ids.reverse();
        let body = json!({"ids": ids}).to_string();
        let response = server
            .call("POST", "/api/rules/reorder", Some(TEST_TOKEN), Some(&body))
            .await;
        assert_eq!(response.status, 200);
        let body = response.json();
        let after_ids: Vec<&str> = body["items"]
            .as_array()
            .expect("items")
            .iter()
            .filter_map(|rule| rule["id"].as_str())
            .collect();
        assert_eq!(after_ids, ids, "the list follows the requested order");

        // Duplicates are folded to their first position (frozen §7.2).
        let duplicate_body = json!({"ids": [ids[0], ids[0], ids[1]]}).to_string();
        let response = server
            .call(
                "POST",
                "/api/rules/reorder",
                Some(TEST_TOKEN),
                Some(&duplicate_body),
            )
            .await;
        assert_eq!(response.status, 200);
        let body = response.json();
        let listed: Vec<&str> = body["items"]
            .as_array()
            .expect("items")
            .iter()
            .filter_map(|rule| rule["id"].as_str())
            .collect();
        assert_eq!(listed.len(), 3, "every rule stays listed");
        let mut unique = listed.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), 3, "no rule appears twice");

        let body = json!({"ids": ["missing"]}).to_string();
        let response = server
            .call("POST", "/api/rules/reorder", Some(TEST_TOKEN), Some(&body))
            .await;
        assert_eq!(response.status, 404);
    }

    #[tokio::test]
    async fn deleting_a_rule_answers_ok_and_unknown_is_404() {
        let server = TestServer::start().await;
        onboard(&server).await;
        let category_id = create_category(&server, "工作").await;
        let (_, created) = create_rule(
            &server,
            "临时",
            &category_id,
            field_tree("subject", "equals", Some(json!("x"))),
        )
        .await;
        let id = created["rule"]["id"].as_str().expect("id").to_owned();

        let response = server
            .call(
                "DELETE",
                &format!("/api/rules/{id}"),
                Some(TEST_TOKEN),
                None,
            )
            .await;
        assert_eq!(response.status, 200);
        assert_eq!(response.json(), json!({"ok": true}));

        let response = server
            .call(
                "DELETE",
                &format!("/api/rules/{id}"),
                Some(TEST_TOKEN),
                None,
            )
            .await;
        assert_eq!(response.status, 404);
    }
}
