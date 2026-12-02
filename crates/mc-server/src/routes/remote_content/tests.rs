use std::sync::Arc;

use mc_mail::types::{
    FetchOptions, FetchResult, MailFuture, MailProvider, MailSource, MessageBody, MessageRef,
    VerifyOutcome,
};
use serde_json::{Value, json};

use crate::app::test_support::{TEST_TOKEN, TestServer, state};

const POLICY: &str = "/api/settings/remote-content";
const PLAN: &str = "/api/messages/sample/remote-content";
const ORIGIN: &str = "https://images.example.test";
const TIME: &str = "2026-11-27T00:00:00Z";

struct Fixture;
impl MailSource for Fixture {
    fn provider(&self) -> MailProvider {
        MailProvider::Imap
    }
    fn verify(&self) -> MailFuture<'_, VerifyOutcome> {
        Box::pin(async { Ok(VerifyOutcome::new("synthetic")) })
    }
    fn fetch(&self, _: FetchOptions) -> MailFuture<'_, FetchResult> {
        Box::pin(async { Ok(FetchResult::default()) })
    }
    fn close(&self) -> MailFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn get_message(&self, reference: MessageRef) -> MailFuture<'_, MessageBody> {
        Box::pin(async move {
            Ok(MessageBody {
                id: reference.id,
                folder_id: reference.folder_id,
                subject: "Synthetic image".to_owned(),
                from_name: None,
                from_email: "sender@example.test".to_owned(),
                to: vec![],
                cc: vec![],
                sent_at: mc_shared::time::parse_instant(TIME).expect("fixed"),
                received_at: None,
                is_read: true,
                attachments: vec![],
                text: "synthetic body".to_owned(),
                html: Some(format!(
                    "<p>synthetic body</p><img src=\"{ORIGIN}/pic.png\" alt=\"sample\">"
                )),
            })
        })
    }
}

async fn serve() -> TestServer {
    let state = state();
    state.db.transaction(|tx| {
        tx.execute("INSERT INTO accounts (id,provider,label,email,config_json,created_at,updated_at) VALUES
            ('work','imap','Work','work@example.test','{}',?1,?1), ('other','imap','Other','other@example.test','{}',?1,?1)", [TIME])?;
        tx.execute("INSERT INTO messages(id,account_id,remote_key,subject,from_email,sent_at,created_at,updated_at)
            VALUES ('sample','work','imap:INBOX:1:11','Synthetic image','sender@example.test',?1,?1,?1)", [TIME])?;
        Ok(())
    }).expect("seed test database");
    assert!(
        state
            .services
            .install_mail_source("work", Arc::new(Fixture))
            .is_none()
    );
    TestServer::start_with_state(state).await
}

async fn call(
    server: &TestServer,
    verb: &str,
    path: &str,
    data: Option<Value>,
    status: u16,
) -> Value {
    let body = data.map(|value| value.to_string());
    let result = server
        .call(verb, path, Some(TEST_TOKEN), body.as_deref())
        .await;
    assert_eq!(result.status, status, "{verb} {path}");
    result.json()
}

async fn set(
    server: &TestServer,
    scope: &str,
    account: &str,
    key: &str,
    action: &str,
    status: u16,
) -> Value {
    call(
        server,
        "PUT",
        POLICY,
        Some(json!({"scope":scope,"accountId":account,"key":key,"action":action})),
        status,
    )
    .await
}

#[tokio::test]
async fn authenticated_policy_precedence_inert_plan_and_revision_invalidation() {
    let server = serve().await;
    assert_eq!(server.call("GET", POLICY, None, None).await.status, 401);
    assert_eq!(server.call("GET", PLAN, None, None).await.status, 401);
    let initial = call(&server, "GET", PLAN, None, 200).await;
    assert_eq!(initial["resources"], json!([]));
    assert_eq!(initial["blockedOrigins"], json!([ORIGIN]));
    assert!(!initial["html"].as_str().expect("HTML").contains(ORIGIN));
    let sender = set(
        &server,
        "sender",
        "work",
        " Sender@EXAMPLE.TEST ",
        "allow",
        200,
    )
    .await;
    assert_eq!(sender["exception"]["key"], "sender@example.test");
    let allowed = call(&server, "GET", PLAN, None, 200).await;
    assert_eq!(allowed["revision"], sender["revision"]);
    assert_eq!(allowed["resources"][0]["url"], format!("{ORIGIN}/pic.png"));
    let html = allowed["html"].as_str().expect("HTML");
    assert!(html.contains("cid:mc-remote-0"), "{html}");
    assert!(!html.contains(ORIGIN));
    let site = set(
        &server,
        "site",
        "work",
        "https://IMAGES.example.test:443/",
        "block",
        200,
    )
    .await;
    assert_eq!(site["exception"]["key"], ORIGIN);
    assert_eq!(
        call(&server, "GET", PLAN, None, 200).await["resources"],
        json!([])
    );
    assert_eq!(
        set(&server, "message", "other", "sample", "allow", 404).await["error"]["code"],
        "not_found"
    );
    let message = set(&server, "message", "work", "sample", "allow", 200).await;
    assert_eq!(
        call(&server, "GET", PLAN, None, 200).await["resources"]
            .as_array()
            .expect("array")
            .len(),
        1
    );
    let identical = set(&server, "message", "work", "sample", "allow", 200).await;
    assert_eq!(identical, message);
    let id = message["exception"]["id"].as_str().expect("id");
    let path = format!("{POLICY}/{id}");
    let removed = call(&server, "DELETE", &path, None, 200).await;
    assert_ne!(removed["revision"], message["revision"]);
    assert_eq!(call(&server, "DELETE", &path, None, 200).await, removed);
    assert_eq!(
        call(&server, "GET", PLAN, None, 200).await["resources"],
        json!([])
    );
    let changes = call(&server, "GET", "/api/sync/changes?since=0", None, 200).await;
    let changes = changes.to_string();
    assert!(changes.contains("remote_content"));
    assert!(!changes.contains(ORIGIN));
}

#[tokio::test]
async fn default_changes_advance_the_revision_and_blocking_is_reversible() {
    let server = serve().await;
    let start = call(&server, "GET", POLICY, None, 200).await;
    assert_eq!(start["default"], "block");
    call(
        &server,
        "PUT",
        "/api/settings",
        Some(json!({"remoteContentDefault":"allow"})),
        200,
    )
    .await;
    let allowed = call(&server, "GET", PLAN, None, 200).await;
    assert_eq!(allowed["resources"].as_array().expect("array").len(), 1);
    assert_ne!(allowed["revision"], start["revision"]);
    call(
        &server,
        "PUT",
        "/api/settings",
        Some(json!({"remoteContentDefault":"block"})),
        200,
    )
    .await;
    let blocked = call(&server, "GET", PLAN, None, 200).await;
    assert_eq!(blocked["resources"], json!([]));
    assert_ne!(blocked["revision"], allowed["revision"]);
}
