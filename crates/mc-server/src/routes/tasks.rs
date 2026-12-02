//! Task and timeline endpoints (API contract §6.1–6.3, AC-M1-17).
//!
//! The timeline page is the same task list under a date window: `from`/`to`
//! filter the closed interval on `COALESCE(dueAt, windowStart, createdAt)` and
//! the list is ordered the same way, so a Gantt/timeline view needs no extra
//! endpoint. Store semantics (validation, idempotent writes, `change_log`) live
//! in `mc_store::repos::todos`; these handlers own the HTTP contract:
//!
//! * `status` is a typed enum, so an unknown value is a 400 (§6.1);
//! * `includeBroadcast` follows the frozen rule — **only** the literal `false`
//!   excludes broadcast-origin tasks, every other value means include;
//! * every successful `PATCH` publishes one `task` SSE event, and a bulk
//!   decision publishes one per actually changed task (§6.2/§6.3);
//! * a non-empty `listId` on a bulk decision is remembered under
//!   [`BROADCAST_DECISION_PREFIX`]`<listId>` (`always_task` / `always_ignore`)
//!   in the same transaction as the status updates, so a later email from that
//!   list reuses the decision.

use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;

use mc_shared::api::{
    BulkDecision, BulkDecisionInput, TaskListQuery, TaskListResponse, UpdateTaskInput,
};
use mc_shared::domain::{Task, TaskStatus};
use mc_shared::error::ApiErrorCode;
use mc_shared::events::ServerEvent;
use mc_store::repos::{settings, todos};

use crate::error::{ApiError, ApiJson};
use crate::state::AppState;

/// Settings-key prefix remembering a mailing list's bulk decision (`§6.3`).
pub const BROADCAST_DECISION_PREFIX: &str = "broadcast.decision.";

/// Task sub-router.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/tasks", get(list_tasks))
        .route("/api/tasks/by-date-rule", get(list_tagged_tasks))
        .route("/api/tasks/bulk", post(bulk_decide))
        .route("/api/tasks/{id}", patch(update_task))
}

/// `GET /api/tasks` query string.
///
/// `include_broadcast` is captured as text on purpose: the contract says only
/// the literal `false` turns broadcast tasks off, so `?includeBroadcast=0` (or
/// any other value) must mean "include", not a 400.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TaskListParams {
    status: Option<TaskStatus>,
    from: Option<String>,
    to: Option<String>,
    include_broadcast: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TaggedTaskParams {
    #[serde(flatten)]
    task: TaskListParams,
    category_ids: Option<String>,
}

impl TaskListParams {
    fn into_query(self) -> TaskListQuery {
        TaskListQuery {
            status: self.status,
            from: self.from,
            to: self.to,
            include_broadcast: self.include_broadcast.map(|value| value != "false"),
        }
    }
}

/// `PATCH /api/tasks/:id` body.
#[derive(Debug, Serialize)]
struct TaskBody {
    task: Task,
}

/// `POST /api/tasks/bulk` body.
#[derive(Debug, Serialize)]
struct TasksBody {
    items: Vec<Task>,
}

fn invalid_query() -> ApiError {
    ApiError::new(ApiErrorCode::InvalidInput, "查询参数不合法")
}

fn task_not_found() -> ApiError {
    ApiError::new(ApiErrorCode::NotFound, "待办不存在")
}

async fn list_tasks(
    State(state): State<AppState>,
    params: Result<Query<TaskListParams>, QueryRejection>,
) -> Result<Json<TaskListResponse>, ApiError> {
    let Query(params) = params.map_err(|rejection| {
        tracing::debug!(error = %rejection, "rejected task query");
        invalid_query()
    })?;
    Ok(Json(
        state
            .db
            .read(|conn| todos::list(conn, &params.into_query()))?,
    ))
}

async fn list_tagged_tasks(
    State(state): State<AppState>,
    params: Result<Query<TaggedTaskParams>, QueryRejection>,
) -> Result<Json<mc_shared::task_rules::TaggedTaskList>, ApiError> {
    use mc_shared::task_rules::{TaggedTask, TaggedTaskList};
    let Query(params) = params.map_err(|_| invalid_query())?;
    let categories = params
        .category_ids
        .as_deref()
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .collect::<Vec<_>>();
    Ok(Json(state.db.read(|conn| {
        let tasks = todos::list(conn, &params.task.into_query())?;
        let mut labels = mc_store::repos::task_labels::load(conn)?;
        let items = tasks
            .items
            .into_iter()
            .filter_map(|task| {
                let rule_category_ids = labels.remove(&task.id).unwrap_or_default();
                (categories.is_empty()
                    || categories.iter().any(|id| rule_category_ids.contains(*id)))
                .then(|| TaggedTask {
                    task,
                    rule_category_ids: rule_category_ids.into_iter().collect(),
                })
            })
            .collect();
        Ok(TaggedTaskList {
            items,
            counts: tasks.counts,
        })
    })?))
}

async fn update_task(
    State(state): State<AppState>,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<UpdateTaskInput>,
) -> Result<Json<TaskBody>, ApiError> {
    let task = state.db.transaction(|tx| {
        let task = todos::update(tx, &id, &input)?;
        super::rules::task_dates::retag(tx, task.as_slice())?;
        Ok(task)
    })?;
    let Some(task) = task else {
        return Err(task_not_found());
    };
    // §6.2: a successful update is announced with the complete task. The store
    // treats an empty patch as "return current, write nothing"; the event still
    // mirrors the success the client just received.
    state
        .events
        .publish(ServerEvent::Task(Box::new(task.clone())));
    Ok(Json(TaskBody { task }))
}

async fn bulk_decide(
    State(state): State<AppState>,
    ApiJson(input): ApiJson<BulkDecisionInput>,
) -> Result<Json<TasksBody>, ApiError> {
    let list_id = input
        .list_id
        .as_deref()
        .map(str::trim)
        .filter(|list_id| !list_id.is_empty())
        .map(str::to_owned);
    let decision = input.decision;
    let updated = state.db.transaction(|tx| {
        let updated = todos::decide_bulk(tx, &input.ids, decision)?;
        if let Some(list_id) = &list_id {
            // §6.3: remember the list-level decision next to the task updates.
            let remembered = match decision {
                BulkDecision::Confirm => "always_task",
                BulkDecision::Dismiss => "always_ignore",
            };
            settings::set(
                tx,
                &format!("{BROADCAST_DECISION_PREFIX}{list_id}"),
                &json!(remembered),
            )?;
        }
        Ok(updated)
    })?;
    for task in &updated {
        state
            .events
            .publish(ServerEvent::Task(Box::new(task.clone())));
    }
    Ok(Json(TasksBody { items: updated }))
}

#[cfg(test)]
mod tests {
    mod date_rules;
    use std::path::PathBuf;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::task::JoinHandle;

    use super::*;
    use crate::app::test_support::TEST_TOKEN;
    use crate::auth::ApiToken;
    use crate::state::EventBus;
    use mc_shared::domain::BroadcastKind;
    use mc_store::db::Db;
    use uuid::Uuid;

    struct TestResponse {
        status: u16,
        body: String,
    }

    impl TestResponse {
        fn json(&self) -> serde_json::Value {
            serde_json::from_str(&self.body).expect("JSON response")
        }
    }

    /// A real listener serving the real router for one hand-built state, so the
    /// test can seed tasks before the first request arrives.
    struct TestServer {
        address: String,
        state: AppState,
        handle: JoinHandle<()>,
        data_dir: PathBuf,
    }

    impl TestServer {
        async fn start() -> Self {
            Self::with_db(Db::open_in_memory().expect("in-memory store")).await
        }

        async fn with_db(db: Db) -> Self {
            let data_dir = std::env::temp_dir().join(format!("mc-tasks-route-{}", Uuid::new_v4()));
            let state = AppState::new(data_dir.clone(), db, ApiToken::new(TEST_TOKEN));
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
                data_dir,
            }
        }

        fn db(&self) -> &Db {
            &self.state.db
        }

        fn events(&self) -> &EventBus {
            &self.state.events
        }

        async fn call(&self, method: &str, path: &str, body: Option<&str>) -> TestResponse {
            let mut stream = TcpStream::connect(&self.address).await.expect("connect");
            let body = body.unwrap_or("");
            let content_type = if body.is_empty() {
                ""
            } else {
                "Content-Type: application/json\r\n"
            };
            let request = format!(
                "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\
                 Authorization: Bearer {TEST_TOKEN}\r\n{content_type}\
                 Content-Length: {length}\r\n\r\n{body}",
                length = body.len()
            );
            stream.write_all(request.as_bytes()).await.expect("write");
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw).await.expect("read");
            let text = String::from_utf8(raw).expect("UTF-8 response");
            let (head, body) = text.split_once("\r\n\r\n").expect("response head");
            let status = head
                .split_whitespace()
                .nth(1)
                .and_then(|value| value.parse().ok())
                .expect("status code");
            TestResponse {
                status,
                body: body.to_owned(),
            }
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.handle.abort();
            let _ = std::fs::remove_dir_all(&self.data_dir);
        }
    }

    /// One account, two messages and three todos, written straight through the
    /// store so the tests exercise the real schema.
    fn seed(state: &AppState) -> Vec<String> {
        state
            .db
            .transaction(|tx| {
                tx.execute(
                    "INSERT INTO accounts (id, provider, label, email, config_json, created_at, updated_at)
                     VALUES ('a', 'imap', 'work', 'me@example.com', '{}',
                             '2026-11-12T00:00:00.000Z', '2026-11-12T00:00:00.000Z')",
                    [],
                )?;
                for (id, key) in [("m1", "imap:INBOX:1:1"), ("m2", "imap:INBOX:1:2")] {
                    tx.execute(
                        "INSERT INTO messages (id, account_id, remote_key, subject, from_email,
                                               sent_at, created_at, updated_at)
                         VALUES (?1, 'a', ?2, 's', 'a@example.com',
                                 '2026-11-12T00:00:00.000Z', '2026-11-12T00:00:00.000Z',
                                 '2026-11-12T00:00:00.000Z')",
                        [id, key],
                    )?;
                }

                let mut ids = Vec::new();
                for (title, origin, due_at, kind) in [
                    (
                        "提交周报",
                        BroadcastKind::Personal,
                        Some("2099-01-15T10:00:00.000Z"),
                        mc_shared::domain::TaskKind::Deadline,
                    ),
                    (
                        "全员通知",
                        BroadcastKind::Broadcast,
                        None,
                        mc_shared::domain::TaskKind::Action,
                    ),
                    (
                        "回信",
                        BroadcastKind::Personal,
                        None,
                        mc_shared::domain::TaskKind::Action,
                    ),
                ] {
                    let task = todos::create(
                        tx,
                        &mc_store::repos::todos::NewTodo {
                            title: title.to_owned(),
                            detail: None,
                            owner: mc_shared::domain::TaskOwner::Me,
                            owner_name: None,
                            kind,
                            origin,
                            confidence: 0.9,
                            evidence_quote: "请在周五前提交".to_owned(),
                            source_message_id: "m1".to_owned(),
                            thread_id: None,
                            time_phrase: None,
                            due_at: due_at.map(str::to_owned),
                            start_at: None,
                            window_end: None,
                            timezone: Some("Asia/Shanghai".to_owned()),
                            time_confidence: None,
                        },
                    )?;
                    ids.push(task.id);
                }
                Ok(ids)
            })
            .expect("seed store")
    }

    fn change_log_len(state: &AppState) -> usize {
        state
            .db
            .read(|conn| mc_store::change_log::entries_since(conn, 0, 1000))
            .expect("change log")
            .len()
    }

    #[tokio::test]
    async fn an_empty_store_returns_empty_items_and_zero_counts() {
        let server = TestServer::start().await;
        let response = server.call("GET", "/api/tasks", None).await;

        assert_eq!(response.status, 200);
        assert_eq!(
            response.json(),
            serde_json::json!({
                "items": [],
                "counts": {"candidate": 0, "confirmed": 0, "dismissed": 0, "done": 0}
            })
        );
    }

    #[tokio::test]
    async fn the_list_orders_filters_and_counts_over_the_whole_store() {
        let server = TestServer::start().await;
        seed(&server.state);
        let all = server.call("GET", "/api/tasks", None).await;
        assert_eq!(all.status, 200);
        let body = all.json();
        assert_eq!(body["items"].as_array().expect("items").len(), 3);
        assert_eq!(body["counts"]["candidate"], serde_json::json!(3));

        let candidates = server
            .call("GET", "/api/tasks?status=candidate", None)
            .await;
        assert_eq!(
            candidates.json()["items"].as_array().expect("items").len(),
            3
        );

        let none = server
            .call("GET", "/api/tasks?status=confirmed", None)
            .await;
        assert_eq!(none.json()["items"], serde_json::json!([]));
        assert_eq!(
            none.json()["counts"]["candidate"],
            serde_json::json!(3),
            "counts ignore the filter"
        );

        let personal = server
            .call("GET", "/api/tasks?includeBroadcast=false", None)
            .await;
        let items = personal.json()["items"].as_array().expect("items").clone();
        assert_eq!(items.len(), 2);
        assert!(
            items
                .iter()
                .all(|task| task["origin"] != serde_json::json!("broadcast")),
            "only the literal false excludes broadcast tasks"
        );

        let other = server
            .call("GET", "/api/tasks?includeBroadcast=0", None)
            .await;
        assert_eq!(
            other.json()["items"].as_array().expect("items").len(),
            3,
            "any other value means include"
        );

        let window = server
            .call(
                "GET",
                "/api/tasks?from=2099-01-15T00:00:00.000Z&to=2099-01-16T00:00:00.000Z",
                None,
            )
            .await;
        let items = window.json()["items"].as_array().expect("items").clone();
        assert_eq!(items.len(), 1, "the dated task falls in the window");
        assert_eq!(items[0]["title"], serde_json::json!("提交周报"));
    }

    #[tokio::test]
    async fn an_unknown_status_is_invalid_input() {
        let server = TestServer::start().await;
        let response = server.call("GET", "/api/tasks?status=bogus", None).await;
        assert_eq!(response.status, 400);
        assert_eq!(response.json()["error"]["code"], "invalid_input");
    }

    #[tokio::test]
    async fn patch_updates_the_task_and_publishes_one_event() {
        let server = TestServer::start().await;
        let ids = seed(&server.state);
        let mut events = server.events().subscribe();

        let response = server
            .call(
                "PATCH",
                &format!("/api/tasks/{}", ids[0]),
                Some(r#"{"status":"confirmed","title":"提交季度周报"}"#),
            )
            .await;
        assert_eq!(response.status, 200);
        let task = &response.json()["task"];
        assert_eq!(task["id"], serde_json::json!(ids[0]));
        assert_eq!(task["status"], serde_json::json!("confirmed"));
        assert_eq!(task["title"], serde_json::json!("提交季度周报"));

        let envelope = events.try_recv().expect("one task event");
        assert_eq!(envelope.event().event_name(), "task");
        assert!(
            events.try_recv().is_err(),
            "exactly one event per successful update"
        );
    }

    #[tokio::test]
    async fn an_empty_patch_returns_the_current_task_without_writing() {
        let server = TestServer::start().await;
        let ids = seed(&server.state);
        let before = change_log_len(&server.state);

        let response = server
            .call("PATCH", &format!("/api/tasks/{}", ids[0]), Some("{}"))
            .await;
        assert_eq!(response.status, 200);
        assert_eq!(response.json()["task"]["id"], serde_json::json!(ids[0]));
        assert_eq!(
            change_log_len(&server.state),
            before,
            "an empty patch writes nothing"
        );
    }

    #[tokio::test]
    async fn patch_answers_404_for_an_unknown_task_and_400_for_a_bad_field() {
        let server = TestServer::start().await;
        seed(&server.state);

        let missing = server
            .call(
                "PATCH",
                "/api/tasks/not-a-task",
                Some(r#"{"status":"done"}"#),
            )
            .await;
        assert_eq!(missing.status, 404);
        assert_eq!(missing.json()["error"]["code"], "not_found");

        let ids = server.call("GET", "/api/tasks", None).await.json()["items"][0]["id"]
            .as_str()
            .expect("id")
            .to_owned();
        for body in [
            r#"{"status":"bogus"}"#,
            r#"{"status":"123"}"#,
            r#"{"dueAt":"周五"}"#,
        ] {
            let response = server
                .call("PATCH", &format!("/api/tasks/{ids}"), Some(body))
                .await;
            assert_eq!(response.status, 400, "{body}");
            assert_eq!(response.json()["error"]["code"], "invalid_input", "{body}");
        }
    }

    #[tokio::test]
    async fn bulk_decisions_update_changed_tasks_emit_events_and_remember_the_list() {
        let server = TestServer::start().await;
        let ids = seed(&server.state);
        let mut events = server.events().subscribe();

        let response = server
            .call(
                "POST",
                "/api/tasks/bulk",
                Some(&format!(
                    r#"{{"ids":["{}","{}","gone"],"decision":"confirm","listId":" list.corp.com "}}"#,
                    ids[0], ids[1]
                )),
            )
            .await;
        assert_eq!(response.status, 200);
        let items = response.json()["items"].as_array().expect("items").clone();
        assert_eq!(items.len(), 2, "unknown ids are ignored");
        assert!(
            items
                .iter()
                .all(|task| task["status"] == serde_json::json!("confirmed"))
        );
        assert!(events.try_recv().is_ok());
        assert!(events.try_recv().is_ok(), "one event per changed task");

        let remembered = server
            .db()
            .read(|conn| settings::get(conn, "broadcast.decision.list.corp.com"))
            .expect("decision row");
        assert_eq!(
            remembered,
            Some(serde_json::json!("always_task")),
            "the list decision is persisted"
        );

        let dismissed = server
            .call(
                "POST",
                "/api/tasks/bulk",
                Some(&format!(r#"{{"ids":["{}"],"decision":"dismiss"}}"#, ids[0])),
            )
            .await;
        assert_eq!(dismissed.status, 200);
        assert_eq!(
            dismissed.json()["items"][0]["status"],
            serde_json::json!("dismissed")
        );

        let counts = server.call("GET", "/api/tasks", None).await;
        assert_eq!(counts.json()["counts"]["confirmed"], serde_json::json!(1));
        assert_eq!(counts.json()["counts"]["dismissed"], serde_json::json!(1));
    }

    #[tokio::test]
    async fn bulk_rejects_a_bad_decision_and_an_empty_body() {
        let server = TestServer::start().await;
        for body in [
            r#"{"ids":[],"decision":"maybe"}"#,
            r#"{"decision":"confirm"}"#,
            r#"{"ids":[1,2],"decision":"confirm"}"#,
            "",
        ] {
            let response = server.call("POST", "/api/tasks/bulk", Some(body)).await;
            assert_eq!(response.status, 400, "{body}");
            assert_eq!(response.json()["error"]["code"], "invalid_input", "{body}");
        }
    }

    #[tokio::test]
    async fn task_routes_require_the_bearer_token() {
        let server = TestServer::start().await;
        let mut stream = TcpStream::connect(&server.address).await.expect("connect");
        stream
            .write_all(b"GET /api/tasks HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .await
            .expect("write");
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.expect("read");
        let text = String::from_utf8(raw).expect("UTF-8");
        assert!(
            text.starts_with("HTTP/1.1 401"),
            "missing token must be 401: {text}"
        );
    }
}
