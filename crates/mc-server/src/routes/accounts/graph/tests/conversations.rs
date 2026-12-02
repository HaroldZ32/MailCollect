use mc_shared::domain::SyncPhase;
use mc_store::repos::{mail, sync_cursors, threads};
use serde_json::Value;

use super::*;

struct SharedConversation;

impl GraphHttp for SharedConversation {
    fn execute(&self, request: HttpRequest) -> MailFuture<'_, HttpResponse> {
        Box::pin(async move {
            let body = match request.method {
                mc_mail::graph::HttpMethod::Post => auth_reply(&request),
                mc_mail::graph::HttpMethod::Get => mailbox_reply(&request),
                method => panic!("unexpected fixture request method {method:?}"),
            };
            Ok(HttpResponse {
                status: 200,
                body: body.to_string().into_bytes(),
            })
        })
    }
}

fn auth_reply(request: &HttpRequest) -> Value {
    assert!(request.url.starts_with("https://idp.example.test/"));
    let form = std::str::from_utf8(request.body.as_deref().expect("OAuth form"))
        .expect("OAuth form is UTF-8");
    let name = if form.contains("client_id=fixture-a") {
        "a"
    } else {
        assert!(form.contains("client_id=fixture-b"));
        "b"
    };
    if request.url.ends_with("/devicecode") {
        json!({"user_code":"FICT-CODE", "device_code":format!("sentinel-device-{name}"),
            "verification_uri":"https://idp.example.test/device","expires_in":900,"interval":1})
    } else {
        assert!(request.url.ends_with("/token"));
        assert!(form.contains(&format!("device_code=sentinel-device-{name}")));
        json!({"access_token":format!("sentinel-access-{name}"),
            "refresh_token":format!("sentinel-refresh-{name}"),"scope":"Mail.ReadWrite Mail.Send"})
    }
}

fn mailbox_reply(request: &HttpRequest) -> Value {
    assert!(request.url.starts_with(GRAPH));
    let bearer = request
        .headers
        .iter()
        .find(|(key, _)| key == "Authorization")
        .map(|(_, value)| value.as_str());
    let name = match bearer {
        Some("Bearer sentinel-access-a") => "a",
        Some("Bearer sentinel-access-b") => "b",
        _ => panic!("unexpected fixture bearer"),
    };
    if request.url.contains("/messages/delta") {
        let folder = request
            .url
            .split_once("/mailFolders/")
            .and_then(|(_, path)| path.split_once('/'))
            .map(|(folder, _)| folder)
            .expect("delta folder path");
        let cursor = CURSOR.replace("/inbox/", &format!("/{folder}/"));
        let (rows, cursor) = if folder != "inbox" {
            (vec![], cursor)
        } else if request.url.as_str() == CURSOR {
            (
                vec![
                    message(name, "first", Some("c1")),
                    message(name, "second", Some("c1")),
                ],
                format!("{cursor}-next"),
            )
        } else if request.url.contains("$deltatoken=") {
            assert_eq!(request.url, format!("{CURSOR}-next"));
            (vec![], format!("{cursor}-next"))
        } else {
            (
                vec![
                    message(name, "first", Some("c1")),
                    message(name, "standalone", None),
                ],
                cursor,
            )
        };
        json!({"value":rows,"@odata.deltaLink":cursor})
    } else if request.url.contains("/me/mailFolders?") {
        let folders = ["inbox", "sentitems", "drafts", "deleteditems", "archive"]
            .map(|id| json!({"id":id,"displayName":id,"wellKnownName":id}));
        json!({"value":folders})
    } else {
        assert!(request.url.contains("/me/messages?"));
        json!({"value":[]})
    }
}

fn message(name: &str, id: &str, conversation: Option<&str>) -> Value {
    json!({"id": id, "internetMessageId": format!("<{name}-{id}@example.test>"),
        "conversationId": conversation, "subject": format!("{name} {id}"),
        "from":{"emailAddress":{"address":"sender@example.test"}},
        "toRecipients":[{"emailAddress":{"address":format!("{name}@example.test")}}],
        "sentDateTime":"2026-11-12T03:04:05Z", "receivedDateTime":"2026-11-12T03:04:06Z",
        "hasAttachments":false, "ccRecipients":[], "bodyPreview":"fixture",
        "body":{"contentType":"text", "content":"fixture"}, "isRead":false})
}

fn seed_distinct(state: &AppState, name: &str) -> String {
    let input = CreateAccountInput {
        provider: MailProvider::Graph,
        label: format!("Fixture {name}"),
        email: format!("{name}@example.test"),
        config: serde_json::from_value(
            json!({"clientId": format!("fixture-{name}"), "baseUrl": GRAPH}),
        )
        .expect("Graph account config"),
        secret: String::new(),
        send: None,
    };
    let key = secret_key(state).expect("fixture key");
    state
        .db
        .transaction(|tx| accounts::create(tx, &key, &input))
        .expect("distinct Graph account")
        .account
        .id
}

async fn login_distinct(state: &AppState, id: &str) {
    let mut events = state.events.subscribe();
    start_login(state, id).await;
    timeout(Duration::from_secs(3), async {
        loop {
            let event = events.recv().await.expect("device event");
            if let ServerEvent::DeviceLogin(data) = event.event()
                && data.account_id == id
            {
                assert!(data.ok, "fixture login should succeed");
                assert!(!data.detail.contains("sentinel-"));
                return;
            }
        }
    })
    .await
    .expect("login terminal");
}

async fn worker_sync(state: &AppState, id: &str) {
    let source = source_for_account(state, id).expect("Graph source");
    let head = state.events.latest_id();
    let completed = crate::workers::sync::run(state, source.as_ref(), id, false).await;
    let progress: Vec<_> = state
        .events
        .replay_since(head)
        .into_iter()
        .filter_map(|event| match event.event() {
            ServerEvent::Sync(progress) if progress.account_id == id => Some(progress.clone()),
            _ => None,
        })
        .collect();
    assert!(completed, "conversation sync: {progress:?}");
    assert_eq!(
        progress.last().expect("terminal sync progress").phase,
        SyncPhase::Done
    );
}

fn stored(
    state: &AppState,
    id: &str,
    name: &str,
    expected_cursor: &str,
    count: usize,
) -> (String, String) {
    state
        .db
        .read(|conn| {
            let rows = mail::list(
                conn,
                &mail::MessageFilter {
                    account_id: Some(id.to_owned()),
                    ..mail::MessageFilter::default()
                },
            )?;
            assert_eq!(rows.items.len(), count + 1);
            let find = |uid| {
                let row = mail::find_by_remote_key(conn, id, &mail::graph_remote_key(uid))?
                    .expect("fixture message");
                assert_eq!(row.subject, format!("{name} {uid}"));
                Ok::<_, mc_store::db::StoreError>(row)
            };
            let first = find("first")?;
            let thread = first.thread_id.as_deref().expect("conversation preserved");
            assert!(find("standalone")?.thread_id.is_none());
            if count == 2 {
                assert_eq!(find("second")?.thread_id.as_deref(), Some(thread));
            }
            let local = threads::get(conn, thread)?.expect("local thread exists");
            assert_eq!(local.account_id, id);
            assert_eq!(
                usize::try_from(local.message_count).expect("count fits"),
                count
            );
            assert_eq!(
                sync_cursors::get(conn, id, "inbox")?.as_deref(),
                Some(expected_cursor)
            );
            Ok((first.id.clone(), thread.to_owned()))
        })
        .expect("stored Graph message, thread and cursor")
}

#[tokio::test]
async fn graph_worker_keeps_provider_conversations_account_scoped() {
    let clock = Arc::new(Clock::default());
    let state = state(Arc::new(Fixture::default()), clock.clone());
    state.services.install(
        GRAPH_OPTIONS_SLOT,
        Arc::new(GraphOptions {
            http: Some(Arc::new(SharedConversation)),
            auth_base_url: "https://idp.example.test".to_owned(),
            clock,
            sleeper: Arc::new(NoSleep),
            ..GraphOptions::default()
        }),
    );
    let a = seed_distinct(&state, "a");
    let b = seed_distinct(&state, "b");
    let mut thread_ids = Vec::new();
    for (id, name) in [(&a, "a"), (&b, "b")] {
        login_distinct(&state, id).await;
        worker_sync(&state, id).await;
        let original = stored(&state, id, name, CURSOR, 1);
        let next = format!("{CURSOR}-next");
        for _ in 0..2 {
            worker_sync(&state, id).await;
            assert_eq!(stored(&state, id, name, &next, 2), original);
        }
        thread_ids.push(original.1);
    }
    assert_ne!(
        thread_ids[0], thread_ids[1],
        "equal provider conversation ids must be account scoped"
    );
}
