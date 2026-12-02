use mc_shared::task_rules::CreateTaskRule;
use mc_store::repos::{task_labels, task_rules};

use super::*;

async fn dated_response() -> Json<Value> {
    let answer = json!({"items": [{
        "title": "File the report", "owner": "me", "kind": "deadline",
        "timePhrase": "tomorrow", "evidenceQuote": "User please deliver tomorrow.", "confidence": 0.9
    }], "noTasks": false});
    Json(json!({"choices": [{"message": {"content": answer.to_string()}}]}))
}

#[tokio::test]
async fn task_labels_commit_after_resolved_extraction_before_the_task_event() {
    let state = state();
    let account = seed(&state);
    classify_fixture(&state, false);
    assert!(sync::run(&state, &FakeImap::default(), &account, false).await);
    let target = state.db.transaction(|tx| {
        let target = categories::create(tx, &CreateCategoryInput {
            name: "After extraction".into(), enter_todo: false, broadcast: true,
        })?;
        let input: CreateTaskRule = serde_json::from_value(json!({
            "name":"Tomorrow based on email Date", "categoryId":target.id,
            "tree":{"kind":"field","field":"task.due_at","op":"on","value":"2026-11-13"}
        })).expect("scoped rule");
        task_rules::create(tx, input)?;
        tx.execute("UPDATE messages SET body_text = 'User please deliver tomorrow. ' || subject WHERE account_id = ?1", [&account])?;
        Ok(target.id)
    }).expect("store fixture");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake LLM");
    let address = listener.local_addr().expect("address");
    let fake = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().route("/v1/chat/completions", post(dated_response)),
        )
        .await
        .expect("serve fake LLM");
    });
    let port = LlmPort::new(
        LlmConfig {
            id: "fixture".into(),
            label: "fixture".into(),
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

    let mut events = state.events.subscribe();
    let worker_state = state.clone();
    let worker = tokio::spawn(async move { super::super::run_batch(&worker_state, true).await });
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        let mut classified = std::collections::HashSet::new();
        loop {
            let next = events.recv().await.expect("event");
            match next.event() {
                ServerEvent::Classification(data) => {
                    classified.insert(data.email_id.clone());
                }
                ServerEvent::Task(task) => {
                    assert!(classified.contains(&task.source_email_id));
                    assert!(
                        task.time
                            .as_ref()
                            .and_then(|time| time.due_at.as_deref())
                            .is_some_and(|due| due.starts_with("2026-11-13"))
                    );
                    state
                        .db
                        .read(|conn| {
                            assert!(todos::get(conn, &task.id)?.is_some());
                            assert_eq!(
                                task_labels::load(conn)?[&task.id]
                                    .iter()
                                    .collect::<Vec<_>>(),
                                [&target]
                            );
                            Ok(())
                        })
                        .expect("task and derived tag are committed");
                    break;
                }
                ServerEvent::Extract(progress) if progress.done == progress.total => {
                    panic!("extraction ended without a task event");
                }
                _ => {}
            }
        }
    })
    .await
    .expect("task event");
    worker.await.expect("worker completion");
    fake.abort();
}
