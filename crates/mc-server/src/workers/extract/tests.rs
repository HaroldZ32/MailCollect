mod task_tags;

use axum::{Json, Router, http::StatusCode, routing::post};
use mc_llm::port::LlmPort;
use mc_shared::{
    api::{CreateCategoryInput, CreateRuleInput, TaskListQuery, UpsertProfileInput},
    domain::{LlmConfig, LlmProtocol},
    events::ServerEvent,
};
use mc_store::repos::{categories, mail, profile, rules, todos};
use serde_json::{Value, json};

use crate::{
    app::test_support::state,
    state::{AppState, LLM_SLOT},
    workers::sync::{
        self,
        tests::{FakeImap, seed},
    },
};

async fn completion(Json(input): Json<Value>) -> (StatusCode, Json<Value>) {
    if input["messages"].to_string().contains("deliver fixture 1") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "fixture-secret"})),
        );
    }
    let answer = json!({"items": [{
        "title": "Deliver fixture 2", "owner": "me", "kind": "action",
        "evidenceQuote": "User please deliver fixture 2.", "confidence": 0.9
    }], "noTasks": false});
    (
        StatusCode::OK,
        Json(json!({"choices": [{"message": {"content": answer.to_string()}}]})),
    )
}

fn classify_fixture(state: &AppState, broadcast: bool) {
    state
        .db
        .transaction(|tx| {
            profile::upsert(
                tx,
                &UpsertProfileInput {
                    display_name: "User".into(),
                    aliases: Vec::new(),
                    emails: vec!["user@example.test".into()],
                    timezone: "UTC".into(),
                },
            )?;
            let category = categories::create(
                tx,
                &CreateCategoryInput {
                    name: "Fixture category".into(),
                    enter_todo: !broadcast,
                    broadcast,
                },
            )?;
            let input: CreateRuleInput = serde_json::from_value(json!({
                "name": "Fixture rule", "categoryId": category.id,
                "tree": {"kind": "field", "field": "subject", "op": "contains", "value": "Fixture"}
            }))
            .expect("rule");
            rules::create(tx, &input)?;
            Ok(())
        })
        .expect("profile and rule");
}

#[tokio::test]
async fn provider_failure_keeps_one_message_pending_and_does_not_lose_the_next_task() {
    let state = state();
    let account = seed(&state);
    classify_fixture(&state, false);
    assert!(sync::run(&state, &FakeImap::default(), &account, false).await);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("LLM listener");
    let address = listener.local_addr().expect("LLM address");
    let router = Router::new().route("/v1/chat/completions", post(completion));
    let fake = tokio::spawn(async move {
        axum::serve(listener, router).await.expect("LLM fixture");
    });
    let port = LlmPort::new(
        LlmConfig {
            id: "fixture-model".into(),
            label: "Test".into(),
            protocol: LlmProtocol::OpenaiCompatible,
            base_url: format!("http://{address}/v1"),
            model: "fixture".into(),
            api_key_ref: None,
            temperature: 0.0,
            max_tokens: 512,
            timeout_ms: 1_000,
            is_default: true,
        },
        None,
    )
    .expect("provider");
    state.services.install(LLM_SLOT, std::sync::Arc::new(port));
    let head = state.events.latest_id();
    super::run_batch(&state, true).await;
    fake.abort();

    let pending = state
        .db
        .read(|conn| mail::pending_extraction(conn, 50))
        .expect("pending");
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].subject, "Fixture 1");
    let tasks = state
        .db
        .read(|conn| todos::list(conn, &TaskListQuery::default()))
        .expect("tasks");
    assert_eq!(tasks.items.len(), 1);
    assert_eq!(
        tasks.items[0].evidence_quote,
        "User please deliver fixture 2."
    );
    let events = state.events.replay_since(head);
    let index = events
        .iter()
        .position(|event| matches!(event.event(), ServerEvent::Task(_)))
        .expect("task event");
    assert!(events[..index].iter().any(|event| matches!(event.event(), ServerEvent::Classification(data) if data.email_id == tasks.items[0].source_email_id)));
    assert!(events.iter().any(|event| matches!(event.event(), ServerEvent::Error(data) if !data.message.contains("fixture-secret"))));
    assert!(
        matches!(events.last().expect("terminal progress").event(), ServerEvent::Extract(data) if data.done == 2 && data.total == 2)
    );
}

#[tokio::test]
async fn broadcast_classification_persists_without_creating_tasks_or_calling_the_model() {
    let state = state();
    let account = seed(&state);
    classify_fixture(&state, true);
    assert!(sync::run(&state, &FakeImap::default(), &account, false).await);
    let head = state.events.latest_id();
    super::run_batch(&state, true).await;
    assert!(
        state
            .db
            .read(|conn| mail::pending_extraction(conn, 50))
            .expect("pending")
            .is_empty()
    );
    assert!(
        state
            .db
            .read(|conn| todos::list(conn, &TaskListQuery::default()))
            .expect("tasks")
            .items
            .is_empty()
    );
    let events = state.events.replay_since(head);
    assert_eq!(events.iter().filter(|event| matches!(event.event(), ServerEvent::Classification(data) if data.category_ids.len() == 1)).count(), 2);
    assert!(
        events
            .iter()
            .all(|event| !matches!(event.event(), ServerEvent::Task(_) | ServerEvent::Error(_)))
    );
}
