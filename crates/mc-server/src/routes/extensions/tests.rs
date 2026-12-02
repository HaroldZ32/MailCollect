use serde_json::{Value, json};

use crate::app::test_support::{TEST_TOKEN, TestServer, state};
use mc_shared::events::ServerEvent;

#[tokio::test]
async fn grant_changes_publish_after_commit_and_denied_writes_do_not_publish() {
    let state = state();
    let manifest = mc_ext::manifest(br#"{
        "apiVersion":1,"id":"fixture","name":"Fixture","version":"1.0.0",
        "permissions":["ui.command"],"commands":[{"id":"inspect","label":"Inspect","placement":"command"}],
        "columns":[],"transforms":[]
    }"#).expect("manifest");
    // This fixture exercises only management and never loads module bytes.
    state
        .db
        .transaction(|tx| super::store::install(tx, manifest, b"fixture"))
        .expect("fixture transaction")
        .expect("fixture row");
    let server = TestServer::start_with_state(state.clone()).await;
    let path = "/api/extensions/fixture";
    let before = state.events.latest_id();
    let patch = |body: &'static str| server.call("PATCH", path, Some(TEST_TOKEN), Some(body));
    assert_eq!(patch(r#"{"enabled":true}"#).await.status, 409);
    assert_eq!(patch(r#"{"grants":["mail.column"]}"#).await.status, 400);
    assert_eq!(state.events.latest_id(), before);
    let body = r#"{"enabled":true,"grants":["ui.command"]}"#;
    assert_eq!(patch(body).await.status, 200);
    let events = state.events.replay_since(before);
    assert_eq!(events.len(), 1);
    let event = events[0].event();
    assert!(
        matches!(event, ServerEvent::ExtensionsChanged { extension_id } if extension_id == "fixture")
    );
    assert_eq!(
        serde_json::to_value(event).expect("serde"),
        json!({
            "type":"extensions-changed", "data":{"extensionId":"fixture"}
        })
    );
    let list = server
        .call("GET", "/api/extensions/hooks", Some(TEST_TOKEN), None)
        .await;
    assert_eq!(list.json()["commands"][0]["id"], "inspect");
    assert_eq!(patch(body).await.status, 200);
    assert_eq!(state.events.latest_id(), before + 1);
    assert_eq!(
        patch(r#"{"grants":[]}"#).await.json()["extension"]["enabled"],
        false
    );
    assert_eq!(state.events.latest_id(), before + 2);
    let list = server
        .call("GET", "/api/extensions/hooks", Some(TEST_TOKEN), None)
        .await;
    assert_eq!(list.json()["commands"], Value::Array(Vec::new()));
}
