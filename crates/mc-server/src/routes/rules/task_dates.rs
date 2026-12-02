//! Scoped task rule CRUD, task label projection, and recompute jobs.

use std::collections::{BTreeSet, VecDeque};
use std::sync::{Mutex, PoisonError};

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, patch};
use axum::{Json, Router};
use mc_rules::date::{DateContext, resolve_timezone};
use mc_rules::task_dates;
use mc_shared::api::{RecomputeProgress, RecomputeResponse, TaskListQuery};
use mc_shared::domain::Task;
use mc_shared::task_rules::{
    CreateTaskRule, TaskRule, TaskRuleList, TaskRuleNode, TaskRuleResponse, UpdateTaskRule,
};
use mc_store::db::{Connection, Result as StoreResult, StoreError};
use mc_store::repos::{profile, task_labels, task_rules, todos};
use serde::Deserialize;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{
    OkBody, invalid, reject_computed_name, reject_uncategorized, rule_not_found,
    take_optional_bool, take_optional_order, take_optional_string, take_string,
};
use crate::error::{ApiError, ApiJson};
use crate::state::AppState;

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/api/rules/tasks", get(list).post(create))
        .route("/api/rules/tasks/{id}", patch(update).delete(delete))
        .route("/api/rules/tasks/recompute", axum::routing::post(recompute))
        .route("/api/rules/tasks/recompute/{job_id}", get(progress))
}

fn object(body: Value) -> Result<Map<String, Value>, ApiError> {
    match body {
        Value::Object(object) => Ok(object),
        _ => Err(invalid("请求体必须是 JSON 对象")),
    }
}

pub(crate) fn parse_tree(value: Value) -> Result<TaskRuleNode, ApiError> {
    let tree = serde_json::from_value(value)
        .map_err(|error| invalid(format!("$: invalid_task_date_rule: {error}")))?;
    let context = DateContext::from_now(resolve_timezone(Some("UTC")).timezone);
    task_dates::validate(&tree, &context).map_err(|error| invalid(error.to_string()))?;
    Ok(tree)
}

async fn list(State(state): State<AppState>) -> Result<Json<TaskRuleList>, ApiError> {
    Ok(Json(TaskRuleList {
        items: state.db.read(task_rules::list)?,
    }))
}

async fn create(
    State(state): State<AppState>,
    ApiJson(body): ApiJson<Value>,
) -> Result<(StatusCode, Json<TaskRuleResponse>), ApiError> {
    let mut object = object(body)?;
    let name = take_string(&mut object, "name", "规则名称")?;
    reject_computed_name(&name)?;
    let category_id = take_string(&mut object, "categoryId", "目标分类")?;
    reject_uncategorized(&category_id)?;
    let tree = parse_tree(object.remove("tree").ok_or_else(|| invalid("条件树必填"))?)?;
    let input = CreateTaskRule {
        name,
        category_id,
        tree,
        enabled: take_optional_bool(&mut object, "enabled")?,
        order: take_optional_order(&mut object)?,
    };
    let rule = state.db.transaction(|tx| {
        let rule = task_rules::create(tx, input)?;
        recompute_in(tx, None)?;
        Ok(rule)
    })?;
    Ok((StatusCode::CREATED, Json(TaskRuleResponse { rule })))
}

async fn update(
    State(state): State<AppState>,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<Value>,
) -> Result<Json<TaskRuleResponse>, ApiError> {
    let mut object = object(body)?;
    let name = take_optional_string(&mut object, "name", "规则名称")?;
    if let Some(name) = &name {
        reject_computed_name(name)?;
    }
    let category_id = take_optional_string(&mut object, "categoryId", "目标分类")?;
    if let Some(category_id) = &category_id {
        reject_uncategorized(category_id)?;
    }
    let patch = UpdateTaskRule {
        name,
        category_id,
        tree: object.remove("tree").map(parse_tree).transpose()?,
        enabled: take_optional_bool(&mut object, "enabled")?,
        order: take_optional_order(&mut object)?,
    };
    let rule = state
        .db
        .transaction(|tx| {
            let rule = task_rules::update(tx, &id, patch)?;
            if rule.is_some() {
                recompute_in(tx, None)?;
            }
            Ok(rule)
        })?
        .ok_or_else(rule_not_found)?;
    Ok(Json(TaskRuleResponse { rule }))
}

async fn delete(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<OkBody>, ApiError> {
    let deleted = state.db.transaction(|tx| {
        let deleted = task_rules::delete(tx, &id)?;
        if deleted {
            recompute_in(tx, None)?;
        }
        Ok(deleted)
    })?;
    if !deleted {
        return Err(rule_not_found());
    }
    Ok(Json(OkBody { ok: true }))
}

/// Projects tags after task timestamps have been persisted, in the same transaction.
pub(crate) fn retag(conn: &Connection, tasks: &[Task]) -> StoreResult<()> {
    if tasks.is_empty() {
        return Ok(());
    }
    let rules = task_rules::list(conn)?;
    let zone = profile::get(conn)?;
    let context = DateContext::from_now(
        resolve_timezone(zone.as_ref().map(|it| it.timezone.as_str())).timezone,
    );
    let mut desired = task_labels::Labels::new();
    for task in tasks {
        let mut categories = BTreeSet::new();
        for rule in rules.iter().filter(|rule| rule.enabled) {
            if matching(rule, task, &context)? {
                categories.insert(rule.category_id.clone());
            }
        }
        desired.insert(task.id.clone(), categories);
    }
    task_labels::replace(conn, desired)
}

fn matching(rule: &TaskRule, task: &Task, context: &DateContext) -> StoreResult<bool> {
    task_dates::matches(&rule.tree, task, context)
        .map_err(|_| StoreError::Data("invalid persisted task date rule".into()))
}

pub(crate) fn recompute_in(conn: &Connection, ids: Option<BTreeSet<String>>) -> StoreResult<u32> {
    // Reading the rules, categories and tasks and replacing tags all under the
    // same DB transaction prevents a stale projection from being committed.
    let mut tasks = todos::list(conn, &TaskListQuery::default())?.items;
    if let Some(ids) = ids {
        tasks.retain(|task| ids.contains(&task.id));
    }
    retag(conn, &tasks)?;
    u32::try_from(tasks.len()).map_err(|_| StoreError::Data("too many tasks to recompute".into()))
}

/// Refreshes surviving categories after the category transaction commits.
pub(crate) fn schedule_after_category_delete(state: &AppState) {
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || {
        if db.transaction(|tx| recompute_in(tx, None)).is_err() {
            tracing::warn!("task rule recompute after category deletion failed");
        }
    });
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecomputeInput {
    #[serde(default, deserialize_with = "ids_when_present")]
    task_ids: Option<BTreeSet<String>>,
}

fn ids_when_present<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<BTreeSet<String>>, D::Error> {
    BTreeSet::deserialize(input).map(Some)
}

static JOBS: Mutex<VecDeque<RecomputeProgress>> = Mutex::new(VecDeque::new());

async fn recompute(
    State(state): State<AppState>,
    body: String,
) -> Result<(StatusCode, Json<RecomputeResponse>), ApiError> {
    let request = if body.trim().is_empty() {
        RecomputeInput { task_ids: None }
    } else {
        serde_json::from_str::<RecomputeInput>(&body).map_err(|_| invalid("请求体不合法"))?
    };
    let id = Uuid::new_v4().to_string();
    {
        let mut jobs = JOBS.lock().unwrap_or_else(PoisonError::into_inner);
        if jobs.len() >= super::MAX_TRACKED_JOBS
            && let Some(index) = jobs.iter().position(|job| job.finished)
        {
            jobs.remove(index);
        }
        jobs.push_back(RecomputeProgress {
            job_id: id.clone(),
            done: 0,
            total: 0,
            finished: false,
        });
    }
    let job_id = id.clone();
    tokio::task::spawn_blocking(move || {
        let count = state
            .db
            .transaction(|tx| recompute_in(tx, request.task_ids));
        let count = match count {
            Ok(count) => count,
            Err(_) => {
                tracing::warn!(job_id, "task rule recompute failed");
                0
            }
        };
        let mut jobs = JOBS.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(job) = jobs.iter_mut().find(|job| job.job_id == job_id) {
            job.done = count;
            job.total = count;
            job.finished = true;
        }
    });
    Ok((StatusCode::ACCEPTED, Json(RecomputeResponse { job_id: id })))
}

async fn progress(Path(id): Path<String>) -> Result<Json<RecomputeProgress>, ApiError> {
    JOBS.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .find(|job| job.job_id == id)
        .cloned()
        .map(Json)
        .ok_or_else(|| ApiError::new(mc_shared::error::ApiErrorCode::NotFound, "重算作业不存在"))
}
