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
//! ## Recompute (§7.3, AC-M1-12)
//!
//! `POST /api/rules/recompute` accepts a [`RecomputeRequest`] body (empty body
//! or `{}` = every stored message) and answers **202** `{ "jobId" }`;
//! `GET /api/rules/recompute/{jobId}` returns the contract's
//! [`RecomputeProgress`] body (`jobId`/`done`/`total`/`finished`, `done`
//! monotonic, `finished:true` exactly once) and 404 for an unknown job. A
//! successful rule/category create/update/delete/reorder schedules one
//! background round; rounds are serialised, coalesced by a short debounce and
//! re-armed by a write that lands during a run (the frozen "queue another
//! round" rule), so the UI never has to call the endpoint just to stay
//! consistent.
//!
//! The pass snapshots the enabled rules, categories, profile context and
//! message ids once, then classifies each message with
//! [`mc_rules::classify::classify_email`] — one semantic round per message with
//! unique-expression dedupe, zero model calls for pure field/date rules — and
//! persists the projection through the store's idempotent
//! [`mc_store::repos::tags::replace_mail_categories`] seam (remove-then-add, so
//! a re-run writes only the difference).
//!
//! SSE frames emitted: `recompute` (`RecomputeProgress`; start, every
//! PROGRESS_EVERY messages and the final `finished:true`) and `classification`
//! (`{emailId, accountId, categoryIds}`) after a message's projection commits.
//!
//! Semantic leaves degrade to `false` with a `semantic_unavailable` issue on
//! each classification because no [`mc_rules::classify::SemanticEvaluator`] is
//! wired in this build (the LLM port has no server-side installer yet); this is
//! the same degradation path the frozen engine defines for a failed judgement,
//! and it never aborts the pass.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use serde::Serialize;
use serde_json::{Map, Value, json};

use mc_rules::classify::{self, ClassificationOptions};
use mc_rules::date;
use mc_rules::fields::FieldContext;
use mc_rules::operators::OperatorContext;
use mc_rules::parse;
use mc_rules::projection::{EmailMetadataSnapshot, EmailStateSnapshot, project_rule_email};
use mc_rules::seeds::{self, SeedIdentity};
use mc_shared::api::{
    CreateCategoryInput, CreateRuleInput, RecomputeProgress, RecomputeRequest, RecomputeResponse,
    ReorderRulesInput, RuleListResponse, UpdateRuleInput,
};
use mc_shared::domain::{Rule, UNCATEGORIZED_ID, UNCATEGORIZED_NAME};
use mc_shared::error::ApiErrorCode;
use mc_shared::events::{ClassificationEventData, ServerEvent};
use mc_shared::rules::RuleNode;
use mc_store::change_log::{self, Op};
use mc_store::db::StoreError;
use mc_store::repos::{categories, mail, profile, rules, tags};
use uuid::Uuid;

use crate::error::{ApiError, ApiJson};
use crate::state::AppState;

/// Rule sub-router.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/rules", get(list_rules).post(create_rule))
        .route("/api/rules/reorder", post(reorder_rules))
        .route("/api/rules/recompute", post(start_recompute))
        .route("/api/rules/recompute/{job_id}", get(recompute_status))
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
    schedule_full_recompute(&state);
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
    schedule_full_recompute(&state);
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
    schedule_full_recompute(&state);
    Ok(Json(OkBody { ok: true }))
}

/// `POST /api/rules/reorder` — 200 with the list in its new order.
async fn reorder_rules(
    State(state): State<AppState>,
    ApiJson(body): ApiJson<ReorderRulesInput>,
) -> Result<Json<RulesBody>, ApiError> {
    let items = state.db.transaction(|tx| rules::reorder(tx, &body.ids))?;
    schedule_full_recompute(&state);
    Ok(Json(RulesBody { items }))
}

/* -------------------------------- recompute --------------------------------- */

/// Service slot holding the per-`AppState` recompute driver.
const RECOMPUTE_DRIVER_SLOT: &str = "rules.recompute.driver";

/// How many finished job records are kept for `GET .../recompute/{jobId}`.
const MAX_TRACKED_JOBS: usize = 256;

/// Progress SSE frames between the start and the final frame.
const PROGRESS_EVERY: u32 = 25;

/// Coalescing window: writes inside this window share one round.
const RECOMPUTE_DEBOUNCE: Duration = Duration::from_millis(50);

/// One queued job: its id (already returned to the API client when explicit)
/// and the filter it runs with.
struct RunRequest {
    job_id: String,
    filter: RecomputeFilter,
}

/// The message scope of one recompute run.
#[derive(Debug, Clone, Default)]
struct RecomputeFilter {
    /// Restrict to one account.
    account_id: Option<String>,
    /// Restrict to these ids (`None` = every stored message).
    email_ids: Option<Vec<String>>,
}

impl From<RecomputeRequest> for RecomputeFilter {
    fn from(request: RecomputeRequest) -> Self {
        Self {
            account_id: request.account_id,
            email_ids: request.email_ids,
        }
    }
}

/// Mutable scheduler state; one instance per [`AppState`].
#[derive(Default)]
struct DriverState {
    queued: VecDeque<RunRequest>,
    full_pending: bool,
    worker_running: bool,
}

/// Serialises recompute runs and coalesces write bursts.
#[derive(Default)]
struct RecomputeDriver {
    inner: Mutex<DriverState>,
}

/// The driver installed in `AppState.services` (created on first use).
fn driver(state: &AppState) -> Arc<RecomputeDriver> {
    if let Some(existing) = state
        .services
        .service::<RecomputeDriver>(RECOMPUTE_DRIVER_SLOT)
    {
        return existing;
    }
    let fresh = Arc::new(RecomputeDriver::default());
    match state
        .services
        .install(RECOMPUTE_DRIVER_SLOT, Arc::clone(&fresh))
    {
        Some(previous) => previous.downcast::<RecomputeDriver>().unwrap_or(fresh),
        None => fresh,
    }
}

/// Schedules one full recompute after a successful rule or category write.
///
/// Repeated calls coalesce: a write that lands while a run is in flight arms
/// one more round after it (the frozen "queue another round" rule), and a burst
/// inside the debounce window becomes one round.
pub(crate) fn schedule_full_recompute(state: &AppState) {
    enqueue_recompute(state, None);
}

fn enqueue_recompute(state: &AppState, request: Option<RunRequest>) {
    let driver = driver(state);
    {
        let mut inner = driver.inner.lock().unwrap_or_else(PoisonError::into_inner);
        match request {
            Some(request) => inner.queued.push_back(request),
            None => inner.full_pending = true,
        }
        if inner.worker_running {
            return;
        }
        inner.worker_running = true;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        let mut inner = driver.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.worker_running = false;
        return;
    };
    let worker_state = state.clone();
    handle.spawn(async move { worker_loop(worker_state, driver).await });
}

/// Drains the queue one job at a time; the flag is cleared only when nothing is
/// pending, so a write during a run always gets another round.
async fn worker_loop(state: AppState, driver: Arc<RecomputeDriver>) {
    loop {
        tokio::time::sleep(RECOMPUTE_DEBOUNCE).await;
        let next = {
            let mut inner = driver.inner.lock().unwrap_or_else(PoisonError::into_inner);
            let next = inner.queued.pop_front().or_else(|| {
                if inner.full_pending {
                    inner.full_pending = false;
                    Some(RunRequest {
                        job_id: Uuid::new_v4().to_string(),
                        filter: RecomputeFilter::default(),
                    })
                } else {
                    None
                }
            });
            if next.is_none() {
                inner.worker_running = false;
            }
            next
        };
        let Some(request) = next else {
            return;
        };
        register_job(&request.job_id);
        run_recompute(&state, &request.job_id, &request.filter).await;
    }
}

/// `POST /api/rules/recompute` — 202 with the job id; the run starts in the
/// background and is serialised with every other recompute.
async fn start_recompute(
    State(state): State<AppState>,
    body: String,
) -> Result<(StatusCode, Json<RecomputeResponse>), ApiError> {
    let request = parse_recompute_request(&body)?;
    if let Some(account_id) = &request.account_id
        && account_id.trim().is_empty()
    {
        return Err(invalid("accountId 不能为空"));
    }
    let filter = RecomputeFilter::from(request);
    let job_id = Uuid::new_v4().to_string();
    register_job(&job_id);
    enqueue_recompute(
        &state,
        Some(RunRequest {
            job_id: job_id.clone(),
            filter,
        }),
    );
    Ok((StatusCode::ACCEPTED, Json(RecomputeResponse { job_id })))
}

/// `GET /api/rules/recompute/:jobId` — the job's progress body, or 404.
async fn recompute_status(
    State(_state): State<AppState>,
    Path(job_id): Path<String>,
) -> Result<Json<RecomputeProgress>, ApiError> {
    job_status(&job_id)
        .map(Json)
        .ok_or_else(|| ApiError::new(ApiErrorCode::NotFound, "重算作业不存在"))
}

/// Accepts `{}`, an empty body, or a `RecomputeRequest`; anything else is a 400.
fn parse_recompute_request(body: &str) -> Result<RecomputeRequest, ApiError> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Ok(RecomputeRequest::default());
    }
    serde_json::from_str(trimmed).map_err(|_| invalid("请求体不合法"))
}

/// Job registry: contract progress per id, oldest records pruned.
#[derive(Default)]
struct JobRegistry {
    order: VecDeque<String>,
    progress: HashMap<String, RecomputeProgress>,
}

static RECOMPUTE_JOBS: LazyLock<Mutex<JobRegistry>> =
    LazyLock::new(|| Mutex::new(JobRegistry::default()));

fn lock_jobs() -> MutexGuard<'static, JobRegistry> {
    RECOMPUTE_JOBS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

fn register_job(job_id: &str) -> RecomputeProgress {
    let mut registry = lock_jobs();
    let progress = RecomputeProgress {
        job_id: job_id.to_owned(),
        done: 0,
        total: 0,
        finished: false,
    };
    if registry.order.len() >= MAX_TRACKED_JOBS
        && let Some(oldest) = registry.order.pop_front()
    {
        registry.progress.remove(&oldest);
    }
    registry.order.push_back(job_id.to_owned());
    registry
        .progress
        .insert(job_id.to_owned(), progress.clone());
    progress
}

fn update_job(
    job_id: &str,
    update: impl FnOnce(&mut RecomputeProgress),
) -> Option<RecomputeProgress> {
    let mut registry = lock_jobs();
    let progress = registry.progress.get_mut(job_id)?;
    update(progress);
    Some(progress.clone())
}

fn set_total(job_id: &str, total: u32) -> Option<RecomputeProgress> {
    update_job(job_id, |progress| progress.total = total)
}

fn advance_job(job_id: &str, done: u32) -> Option<RecomputeProgress> {
    update_job(job_id, |progress| progress.done = done)
}

fn finish_job(job_id: &str) -> Option<RecomputeProgress> {
    update_job(job_id, |progress| {
        progress.finished = true;
        progress.total = progress.total.max(progress.done);
    })
}

fn job_status(job_id: &str) -> Option<RecomputeProgress> {
    lock_jobs().progress.get(job_id).cloned()
}

fn publish_recompute(state: &AppState, progress: &RecomputeProgress) {
    state
        .events
        .publish(ServerEvent::Recompute(progress.clone()));
}

/// Runs one recompute pass to completion, reporting progress through the job
/// registry and the `recompute`/`classification` SSE frames.
///
/// A message deleted between the snapshot and its turn is counted as done; a
/// per-message store failure is logged and never aborts the rest of the pass.
async fn run_recompute(state: &AppState, job_id: &str, filter: &RecomputeFilter) {
    let snapshot = state.db.read(|conn| {
        let enabled_rules = rules::list_enabled(conn)?;
        let stored_categories = categories::list(conn)?;
        let stored_profile = profile::get(conn)?;
        let message_ids = if let Some(ids) = &filter.email_ids {
            let mut unique = Vec::new();
            let mut seen = BTreeSet::new();
            for id in ids {
                if !seen.insert(id.clone()) {
                    continue;
                }
                if let Some(stored) = mail::get(conn, id)?
                    && filter
                        .account_id
                        .as_deref()
                        .is_none_or(|account| stored.account_id == account)
                {
                    unique.push(id.clone());
                }
            }
            unique
        } else {
            let mut collected = Vec::new();
            let mut cursor: Option<String> = None;
            loop {
                let page = mail::list(
                    conn,
                    &mail::MessageFilter {
                        account_id: filter.account_id.clone(),
                        limit: Some(mail::MAX_PAGE_LIMIT),
                        cursor: cursor.clone(),
                        ..mail::MessageFilter::default()
                    },
                )?;
                collected.extend(page.items.iter().map(|item| item.id.clone()));
                match page.next_cursor {
                    Some(next) => cursor = Some(next),
                    None => break,
                }
            }
            collected
        };
        Ok((
            enabled_rules,
            stored_categories,
            stored_profile,
            message_ids,
        ))
    });

    let (enabled_rules, stored_categories, stored_profile, message_ids) = match snapshot {
        Ok(snapshot) => snapshot,
        Err(error) => {
            tracing::error!(job_id, error = %error, "recompute snapshot failed");
            if let Some(progress) = finish_job(job_id) {
                publish_recompute(state, &progress);
            }
            return;
        }
    };

    let total = u32::try_from(message_ids.len()).unwrap_or(u32::MAX);
    if let Some(progress) = set_total(job_id, total) {
        publish_recompute(state, &progress);
    }

    let addresses = stored_profile
        .as_ref()
        .map(|profile| profile.emails.clone())
        .unwrap_or_default();
    let timezone = date::resolve_timezone(
        stored_profile
            .as_ref()
            .map(|profile| profile.timezone.as_str()),
    );
    let context = OperatorContext::new(
        FieldContext::new(addresses),
        date::DateContext::from_now(timezone.timezone),
    );
    let options = ClassificationOptions {
        context: &context,
        semantic: None,
    };

    let mut done = 0_u32;
    for email_id in &message_ids {
        let detail = state.db.read(|conn| mail::detail(conn, email_id));
        let Ok(Some(detail)) = detail else {
            done = done.saturating_add(1);
            continue;
        };
        let raw = detail.message.to_raw_email();
        let account_id = detail.message.account_id.clone();
        let state_snapshot = EmailStateSnapshot {
            folder: detail.folder.clone(),
            is_read: Some(detail.message.is_read),
        };
        let metadata = EmailMetadataSnapshot {
            received_at: detail.message.received_at.clone(),
            attachments: Some(detail.attachments),
        };
        let rule_email = project_rule_email(&raw, Some(&state_snapshot), Some(&metadata));
        let result = classify::classify_email(
            email_id,
            &rule_email,
            &enabled_rules,
            &stored_categories,
            &options,
        )
        .await;
        let hits: Vec<tags::CategoryHit> = result
            .tags
            .iter()
            .map(|tag| tags::CategoryHit {
                category_id: tag.category_id.clone(),
                rule_id: Some(tag.rule_id.clone()),
            })
            .collect();
        match state
            .db
            .transaction(|tx| tags::replace_mail_categories(tx, email_id, &hits))
        {
            Ok(_) => {
                state
                    .events
                    .publish(ServerEvent::Classification(ClassificationEventData {
                        email_id: email_id.clone(),
                        account_id,
                        category_ids: result.category_ids.clone(),
                    }));
            }
            Err(error) => {
                tracing::warn!(job_id, email_id, error = %error, "recompute could not persist a classification");
            }
        }
        done = done.saturating_add(1);
        if let Some(progress) = advance_job(job_id, done)
            && (done.is_multiple_of(PROGRESS_EVERY) || done == total)
        {
            publish_recompute(state, &progress);
        }
    }

    if let Some(progress) = finish_job(job_id) {
        publish_recompute(state, &progress);
    }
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
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::time::Duration;

    use serde_json::{Value, json};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use mc_store::db::Db;
    use mc_store::repos::{mail, tags};

    use crate::app::test_support::{TEST_TOKEN, TestServer};
    use crate::auth::ApiToken;
    use crate::state::AppState;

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

    /* ----------------------------- recompute (§7.3) ----------------------------- */

    /// A server whose `AppState` the test can seed directly (the shared harness
    /// keeps its state private, and recompute assertions need store reads).
    struct StoreServer {
        address: String,
        state: AppState,
        handle: tokio::task::JoinHandle<()>,
    }

    impl StoreServer {
        async fn start() -> Self {
            let db = Db::open_in_memory().expect("in-memory store");
            let state = AppState::new(
                PathBuf::from("/tmp/mc-recompute-test"),
                db,
                ApiToken::new(TEST_TOKEN),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind ephemeral port");
            let address = listener.local_addr().expect("listener address").to_string();
            let router = crate::app::router(state.clone());
            let handle = tokio::spawn(async move {
                let _ = axum::serve(listener, router).await;
            });
            Self {
                address,
                state,
                handle,
            }
        }

        async fn call(&self, method: &str, path: &str, body: Option<&str>) -> (u16, Value) {
            let mut stream = tokio::net::TcpStream::connect(&self.address)
                .await
                .expect("connect");
            let body = body.unwrap_or("");
            let request = format!(
                "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\
                 Authorization: Bearer {TEST_TOKEN}\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream
                .write_all(request.as_bytes())
                .await
                .expect("write request");
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw).await.expect("read response");
            let text = String::from_utf8_lossy(&raw).into_owned();
            let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
            let status: u16 = head
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .and_then(|code| code.parse().ok())
                .expect("HTTP status line");
            (status, serde_json::from_str(body).unwrap_or(Value::Null))
        }
    }

    impl Drop for StoreServer {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    async fn onboard_store(server: &StoreServer) {
        let response = server.call("PUT", "/api/profile", Some(PROFILE)).await;
        assert_eq!(response.0, 200, "profile saves");
    }

    async fn store_category(server: &StoreServer, name: &str) -> String {
        let body = json!({"name": name, "enterTodo": true, "broadcast": false}).to_string();
        let (status, value) = server.call("POST", "/api/categories", Some(&body)).await;
        assert_eq!(status, 201, "category created");
        value["category"]["id"]
            .as_str()
            .expect("category id")
            .to_owned()
    }

    async fn store_rule(
        server: &StoreServer,
        name: &str,
        category_id: &str,
        needle: &str,
    ) -> String {
        let body = json!({
            "name": name,
            "categoryId": category_id,
            "tree": {"kind": "field", "field": "subject", "op": "contains", "value": needle},
        })
        .to_string();
        let (status, value) = server.call("POST", "/api/rules", Some(&body)).await;
        assert_eq!(status, 201, "rule created");
        value["rule"]["id"].as_str().expect("rule id").to_owned()
    }

    /// Seeds one account, one INBOX folder and one stored message; the account
    /// and folder seed is idempotent so several messages share them.
    fn seed_message(server: &StoreServer, id: &str, subject: &str) {
        server
            .state
            .db
            .transaction(|tx| {
                tx.execute(
                    "INSERT OR IGNORE INTO accounts
                         (id, provider, label, email, config_json, created_at, updated_at)
                     VALUES ('acc-1', 'imap', 'work', 'me@example.com', '{}',
                             '2026-11-12T00:00:00.000Z', '2026-11-12T00:00:00.000Z')",
                    [],
                )?;
                tx.execute(
                    "INSERT OR IGNORE INTO folders
                         (id, account_id, path, name, role, created_at, updated_at)
                     VALUES ('fld-inbox', 'acc-1', 'INBOX', 'INBOX', 'inbox',
                             '2026-11-12T00:00:00.000Z', '2026-11-12T00:00:00.000Z')",
                    [],
                )?;
                Ok(())
            })
            .expect("seed account and folder");

        let message = mail::NewMessage {
            id: id.to_owned(),
            account_id: "acc-1".to_owned(),
            folder_id: Some("fld-inbox".to_owned()),
            thread_id: None,
            remote_key: mail::imap_remote_key("INBOX", 7, 1),
            uid: Some("1".to_owned()),
            uid_validity: Some(7),
            pop3_uidl: None,
            provider_ref: None,
            message_id: format!("<{id}@example.com>"),
            in_reply_to: None,
            references: Vec::new(),
            from_name: Some("Alice".to_owned()),
            from_email: "alice@example.com".to_owned(),
            to: vec!["me@example.com".to_owned()],
            cc: Vec::new(),
            bcc: Vec::new(),
            reply_to: Vec::new(),
            subject: subject.to_owned(),
            snippet: None,
            body_text: "请查收".to_owned(),
            body_html: None,
            keywords: Vec::new(),
            has_attachments: false,
            is_read: false,
            is_starred: false,
            is_junk: false,
            is_draft: false,
            is_answered: false,
            is_forwarded: false,
            size_bytes: Some(42),
            headers: BTreeMap::new(),
            sent_at: "2026-11-12T09:00:00Z".to_owned(),
            received_at: None,
        };
        server
            .state
            .db
            .transaction(|tx| mail::upsert(tx, &message))
            .expect("seed message");
    }

    fn classified_categories(server: &StoreServer, email_id: &str) -> Vec<String> {
        server
            .state
            .db
            .read(|conn| tags::mail_categories(conn, email_id))
            .expect("read categories")
            .into_iter()
            .map(|row| row.category_id)
            .collect()
    }

    async fn wait_for_job(server: &StoreServer, job_id: &str) -> Value {
        for _ in 0..250 {
            let (status, body) = server
                .call("GET", &format!("/api/rules/recompute/{job_id}"), None)
                .await;
            assert_eq!(status, 200, "a registered job is readable");
            if body["finished"] == true {
                return body;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("recompute job {job_id} did not finish");
    }

    async fn wait_until(mut check: impl FnMut() -> bool) -> bool {
        for _ in 0..250 {
            if check() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    #[tokio::test]
    async fn an_explicit_recompute_classifies_and_reports_progress() {
        let server = StoreServer::start().await;
        onboard_store(&server).await;
        let category = store_category(&server, "工作").await;
        store_rule(&server, "发票", &category, "发票").await;
        seed_message(&server, "msg-1", "发票到了");

        // Empty body = every stored message (frozen §7.3).
        let (status, accepted) = server.call("POST", "/api/rules/recompute", None).await;
        assert_eq!(status, 202, "accepted, running in the background");
        let job_id = accepted["jobId"].as_str().expect("jobId").to_owned();

        let progress = wait_for_job(&server, &job_id).await;
        assert_eq!(progress["jobId"], job_id);
        assert_eq!(progress["total"], 1);
        assert_eq!(progress["done"], 1);
        assert_eq!(progress["finished"], true);
        assert_eq!(
            classified_categories(&server, "msg-1"),
            std::slice::from_ref(&category)
        );

        // Idempotent re-run: the same single projection, no duplicate rows.
        let (status, accepted) = server
            .call("POST", "/api/rules/recompute", Some("{}"))
            .await;
        assert_eq!(status, 202);
        let again = wait_for_job(&server, accepted["jobId"].as_str().expect("jobId")).await;
        assert_eq!(again["finished"], true);
        assert_eq!(classified_categories(&server, "msg-1"), [category]);
    }

    #[tokio::test]
    async fn an_unknown_job_is_404() {
        let server = StoreServer::start().await;
        let (status, body) = server.call("GET", "/api/rules/recompute/nope", None).await;
        assert_eq!(status, 404);
        assert_eq!(body["error"]["code"], "not_found");
    }

    #[tokio::test]
    async fn a_rule_write_schedules_a_background_recompute() {
        let server = StoreServer::start().await;
        onboard_store(&server).await;
        let category = store_category(&server, "工作").await;
        seed_message(&server, "msg-1", "发票到了");
        assert!(classified_categories(&server, "msg-1").is_empty());

        // Creating the rule must schedule the rebuild without any explicit call.
        let rule_id = store_rule(&server, "发票", &category, "发票").await;
        assert!(
            wait_until(|| !classified_categories(&server, "msg-1").is_empty()).await,
            "the write-triggered round tags the stored message"
        );
        assert_eq!(classified_categories(&server, "msg-1"), [category]);

        // Deleting the rule must schedule another round that clears the tag.
        let (status, _) = server
            .call("DELETE", &format!("/api/rules/{rule_id}"), None)
            .await;
        assert_eq!(status, 200);
        assert!(
            wait_until(|| classified_categories(&server, "msg-1").is_empty()).await,
            "the deleting write re-arms the rebuild"
        );
    }

    #[tokio::test]
    async fn the_request_filters_to_the_named_messages() {
        let server = StoreServer::start().await;
        onboard_store(&server).await;
        let category = store_category(&server, "工作").await;
        store_rule(&server, "发票", &category, "发票").await;
        // Let the write-triggered rounds from the setup settle, so this test
        // observes only the explicit filtered job.
        tokio::time::sleep(Duration::from_millis(300)).await;
        seed_message(&server, "msg-1", "发票到了");
        seed_message(&server, "msg-2", "发票到了");

        let body = json!({"emailIds": ["msg-1"]}).to_string();
        let (status, accepted) = server
            .call("POST", "/api/rules/recompute", Some(&body))
            .await;
        assert_eq!(status, 202);
        let progress = wait_for_job(&server, accepted["jobId"].as_str().expect("jobId")).await;
        assert_eq!(progress["total"], 1, "only the named message is in scope");
        assert_eq!(progress["done"], 1);
        assert_eq!(classified_categories(&server, "msg-1"), [category]);
    }

    #[tokio::test]
    async fn a_malformed_recompute_body_is_400() {
        let server = StoreServer::start().await;

        let (status, body) = server
            .call("POST", "/api/rules/recompute", Some("not json"))
            .await;
        assert_eq!(status, 400);
        assert_eq!(body["error"]["code"], "invalid_input");

        let (status, _) = server
            .call(
                "POST",
                "/api/rules/recompute",
                Some(r#"{"emailIds":"nope"}"#),
            )
            .await;
        assert_eq!(status, 400);
    }
}
