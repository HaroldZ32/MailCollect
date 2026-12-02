use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::{
    Json, Router,
    extract::{RawQuery, State},
    http::{HeaderMap, StatusCode, Uri},
    routing::get,
};
use mc_mail::{
    account::MailAccount,
    graph::{GraphAuth, GraphOptions, GraphSource},
    types::{DeviceCodeCallback, MailFuture, MailProvider as AdapterProvider},
};
use tokio::net::TcpListener;

use super::*;

struct Token;
impl GraphAuth for Token {
    fn get_access_token<'a>(&'a self, _: &'a [&'a str]) -> MailFuture<'a, String> {
        Box::pin(async { Ok("synthetic-token".to_owned()) })
    }
    fn login(&self, _: Option<DeviceCodeCallback>) -> MailFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

#[derive(Default)]
struct Observations {
    mode: AtomicU8,
    requests: AtomicUsize,
}

struct Fixture {
    base: String,
    observations: Arc<Observations>,
}

async fn graph_reply(
    State(fixture): State<Arc<Fixture>>,
    headers: HeaderMap,
    uri: Uri,
    RawQuery(query): RawQuery,
) -> (StatusCode, Json<Value>) {
    assert!(
        headers
            .get("authorization")
            .is_some_and(|value| value == "Bearer synthetic-token")
    );
    fixture.observations.requests.fetch_add(1, Ordering::SeqCst);
    let query = query.expect("Graph query string");
    let mode = fixture.observations.mode.load(Ordering::SeqCst);
    let hits = match query.as_str() {
        "page=2" => match mode {
            1 => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({"error":{"message":"synthetic-token"}})),
                );
            }
            2 => {
                tokio::time::sleep(Duration::from_secs(4)).await;
                json!([{"id":"two","parentFolderId":"Other"}])
            }
            3 => json!([{"id":"missing","parentFolderId":"Other"}]),
            4 => json!(
                (0..1000)
                    .map(|_| json!({"id":"two","parentFolderId":"Other"}))
                    .collect::<Vec<_>>()
            ),
            5 => return (StatusCode::NOT_IMPLEMENTED, Json(json!({}))),
            _ => {
                json!([{"id":"one","parentFolderId":"INBOX"}, {"id":"two","parentFolderId":"Other"}, {"id":"noise","parentFolderId":"Other"}])
            }
        },
        _ => {
            assert!(
                query.contains("$search=%22project%22"),
                "native search was not requested"
            );
            if uri.path().contains("/mailFolders/Other/") {
                return (
                    StatusCode::OK,
                    Json(json!({"value":[{"id":"two","parentFolderId":"Other"}]})),
                );
            }
            assert_eq!(uri.path(), "/v1.0/me/messages");
            return (
                StatusCode::OK,
                Json(json!({"value":[{"id":"one","parentFolderId":"INBOX"}],
                    "@odata.nextLink":format!("{}/me/messages?page=2", fixture.base)})),
            );
        }
    };
    (StatusCode::OK, Json(json!({"value":hits})))
}

#[tokio::test]
async fn server_search_graph_consumes_all_pages_and_falls_back_without_partial_results() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fixture socket");
    let base = format!(
        "http://{}/v1.0",
        listener.local_addr().expect("fixture address")
    );
    let observations = Arc::new(Observations::default());
    let router = Router::new()
        .route("/v1.0/me/messages", get(graph_reply))
        .route("/v1.0/me/mailFolders/Other/messages", get(graph_reply))
        .with_state(Arc::new(Fixture {
            base: base.clone(),
            observations: Arc::clone(&observations),
        }));
    let graph = tokio::spawn(async move {
        axum::serve(listener, router).await.expect("fixture server");
    });
    let state = state();
    seed(&state, MailProvider::Graph);
    let account = MailAccount::new(
        ACCOUNT,
        AdapterProvider::Graph,
        "reader@example.test",
        [
            ("clientId".to_owned(), "synthetic-client".to_owned()),
            ("cachePath".to_owned(), "/dev/null".to_owned()),
            ("baseUrl".to_owned(), base),
        ]
        .into(),
        "",
    );
    let source = GraphSource::with_options(
        account,
        GraphOptions {
            auth: Some(Arc::new(Token)),
            ..GraphOptions::default()
        },
    )
    .expect("native Graph client");
    state
        .services
        .install_mail_source(ACCOUNT, Arc::new(source));
    let server = TestServer::start_with_state(state).await;
    let first = page(&server, &query("&limit=1")).await;
    assert_eq!(first["source"], "server", "{first}");
    assert_eq!(ids(&first), ["two"]);
    assert_eq!(
        first["facets"]["folders"].as_array().expect("facets").len(),
        2
    );
    let cursor = first["nextCursor"].as_str().expect("snapshot cursor");
    assert_eq!(
        ids(&page(&server, &query(&format!("&limit=1&cursor={cursor}"))).await),
        ["one"]
    );
    assert_eq!(observations.requests.load(Ordering::SeqCst), 2);
    let scoped = page(&server, &query(&format!("&folderId={F2}"))).await;
    assert_eq!(scoped["source"], "server");
    assert_eq!(ids(&scoped), ["two"]);
    for (mode, reason) in [
        (1, "unavailable"),
        (2, "timeout"),
        (3, "incomplete"),
        (4, "incomplete"),
        (5, "unsupported"),
    ] {
        observations.mode.store(mode, Ordering::SeqCst);
        let started = Instant::now();
        // Keep the exact same scope. Only the remote fixture behaviour changes.
        let fallback = page(&server, &query("&person=sender@example.test")).await;
        assert_eq!(fallback["source"], "local");
        assert_eq!(fallback["fallback"], reason);
        assert_eq!(ids(&fallback), ["two", "one"]);
        assert_eq!(fallback["facets"]["people"][0]["count"], 2);
        if mode == 2 {
            assert!(started.elapsed() < Duration::from_millis(3700));
        }
    }
    graph.abort();
}
