use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use mc_shared::api::CreateCategoryInput;
use mc_store::repos::{categories, rules};
use serde_json::{Value, json};

use super::{StoreServer, classified_categories, seed_message, wait_for_job};
use crate::routes::rules::parse_create;

const EMAIL_ID: &str = "msg-1";
const EXPRESSION: &str = "正文在催进度";

struct FakeLlm {
    base_url: String,
    calls: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}

impl FakeLlm {
    async fn start(fail_first: bool) -> Self {
        let calls = Arc::new(AtomicUsize::new(0));
        let router = Router::new()
            .route("/v1/chat/completions", post(complete))
            .with_state((Arc::clone(&calls), fail_first));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake LLM");
        let address = listener.local_addr().expect("fake LLM address");
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.expect("serve fake LLM");
        });
        Self {
            base_url: format!("http://{address}/v1"),
            calls,
            task,
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    async fn configure(&self, server: &StoreServer, model: &str, is_default: bool) {
        let body = json!({
            "label": "Loopback test model",
            "baseUrl": self.base_url,
            "protocol": "openai-compatible",
            "model": model,
            "isDefault": is_default,
        });
        let (status, _) = server
            .call("POST", "/api/llm/configs", Some(&body.to_string()))
            .await;
        assert_eq!(status, 201);
    }
}

impl Drop for FakeLlm {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn complete(
    State((calls, fail_first)): State<(Arc<AtomicUsize>, bool)>,
    Json(request): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let index = calls.fetch_add(1, Ordering::SeqCst);
    if index == 0 && fail_first {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({})));
    }
    let answer = json!({"match": request["model"] != "negative"}).to_string();
    (
        StatusCode::OK,
        Json(json!({"choices": [{"message": {"content": answer}}]})),
    )
}

fn seed_rule(server: &StoreServer, name: &str, tree: Value) -> String {
    server
        .state
        .db
        .transaction(|tx| {
            let category = categories::create(
                tx,
                &CreateCategoryInput {
                    name: name.to_owned(),
                    enter_todo: false,
                    broadcast: false,
                },
            )?;
            let input = parse_create(json!({
                "name": name,
                "categoryId": category.id,
                "tree": tree,
            }))
            .expect("valid fixture rule");
            rules::create(tx, &input)?;
            Ok(category.id)
        })
        .expect("seed rule without scheduling a parallel round")
}

async fn recompute(server: &StoreServer, email_ids: &[&str]) {
    let body = json!({"emailIds": email_ids}).to_string();
    let (status, accepted) = server
        .call("POST", "/api/rules/recompute", Some(&body))
        .await;
    assert_eq!(status, 202);
    let progress = wait_for_job(server, accepted["jobId"].as_str().expect("job id")).await;
    assert_eq!(progress["total"], email_ids.len());
    assert_eq!(progress["done"], email_ids.len());
    assert_eq!(progress["finished"], true);
}

fn assert_categories(server: &StoreServer, email_id: &str, expected: &[&str]) {
    let mut actual = classified_categories(server, email_id);
    actual.sort();
    let mut expected = expected.to_vec();
    expected.sort_unstable();
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn recompute_reuses_answers_and_tracks_the_active_provider_and_model() {
    let server = StoreServer::start().await;
    let primary = FakeLlm::start(false).await;
    let secondary = FakeLlm::start(false).await;
    primary.configure(&server, "positive", true).await;
    secondary.configure(&server, "positive", false).await;
    let first = seed_rule(
        &server,
        "Semantic A",
        json!({"kind": "semantic", "expr": EXPRESSION}),
    );
    let second = seed_rule(
        &server,
        "Semantic B",
        json!({"kind": "semantic", "expr": format!(" {EXPRESSION} ")}),
    );
    seed_message(&server, EMAIL_ID, "项目进度");

    recompute(&server, &[EMAIL_ID]).await;
    assert_categories(&server, EMAIL_ID, &[&first, &second]);
    assert_eq!(primary.calls(), 1, "the normalized expression is shared");
    assert_eq!(secondary.calls(), 0, "the inactive provider was never used");

    recompute(&server, &[EMAIL_ID]).await;
    assert_categories(&server, EMAIL_ID, &[&first, &second]);
    assert_eq!(
        primary.calls(),
        1,
        "a later job reuses the successful answer"
    );

    primary.configure(&server, "negative", true).await;
    recompute(&server, &[EMAIL_ID]).await;
    assert_categories(&server, EMAIL_ID, &[]);
    assert_eq!(
        primary.calls(),
        2,
        "changing the model invalidates the answer"
    );

    secondary.configure(&server, "negative", true).await;
    recompute(&server, &[EMAIL_ID]).await;
    assert_categories(&server, EMAIL_ID, &[]);
    assert_eq!(
        secondary.calls(),
        1,
        "changing the endpoint invalidates the answer"
    );
    recompute(&server, &[EMAIL_ID]).await;
    assert_eq!(secondary.calls(), 1, "a successful false is also cached");
}

#[tokio::test]
async fn recompute_keeps_scanning_after_a_failed_judgement_and_retries_it() {
    let server = StoreServer::start().await;
    let provider = FakeLlm::start(true).await;
    provider.configure(&server, "positive", true).await;
    let first = seed_rule(
        &server,
        "Transient failure",
        json!({"kind": "semantic", "expr": EXPRESSION}),
    );
    let second = seed_rule(
        &server,
        "Stable answer",
        json!({"kind": "semantic", "expr": "正文要求回复"}),
    );
    let next_email = "msg-2";
    seed_message(&server, EMAIL_ID, "项目进度");
    seed_message(&server, next_email, "项目复盘");

    recompute(&server, &[EMAIL_ID, next_email]).await;
    assert_categories(&server, EMAIL_ID, &[&second]);
    assert_categories(&server, next_email, &[&first, &second]);
    assert_eq!(
        provider.calls(),
        4,
        "the other judgements ran after the failure"
    );

    recompute(&server, &[EMAIL_ID, next_email]).await;
    assert_categories(&server, EMAIL_ID, &[&first, &second]);
    assert_categories(&server, next_email, &[&first, &second]);
    assert_eq!(provider.calls(), 5, "only the failed judgement is retried");
}

#[tokio::test]
async fn recompute_with_only_field_and_date_rules_never_calls_the_model() {
    let server = StoreServer::start().await;
    let provider = FakeLlm::start(false).await;
    provider.configure(&server, "positive", true).await;
    let field = seed_rule(
        &server,
        "Subject",
        json!({"kind": "field", "field": "subject", "op": "contains", "value": "进度"}),
    );
    let date = seed_rule(
        &server,
        "Sent date",
        json!({"kind": "field", "field": "date", "op": "on", "value": "2026-11-12T09:00:00Z"}),
    );
    seed_message(&server, EMAIL_ID, "项目进度");

    recompute(&server, &[EMAIL_ID]).await;
    assert_categories(&server, EMAIL_ID, &[&field, &date]);
    assert_eq!(provider.calls(), 0);
}
