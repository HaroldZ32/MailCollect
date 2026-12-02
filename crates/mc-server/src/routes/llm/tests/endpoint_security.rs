use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    body::Body,
    extract::{Path, State},
    http::{Response, StatusCode},
    routing::post,
};

use mc_store::change_log;
use serde_json::json;
use tokio::{net::TcpListener, time::timeout};

use super::{CONFIGS_KEY, TestResponse, TestServer, default_port, input, settings};

const LEGACY: &str = "legacy-fixture";
const SYNTHETIC: &str = "fixture-marker";

fn assert_hidden(response: &TestResponse) {
    assert!(!response.body.contains(SYNTHETIC), "userinfo was exposed");
}

fn config(id: &str, base_url: &str, is_default: bool) -> serde_json::Value {
    json!({
        "id": id, "label": "Fixture provider", "protocol": "openai-compatible",
        "baseUrl": base_url, "model": "fixture-model", "apiKeyRef": null,
        "temperature": 0.2, "maxTokens": 128, "timeoutMs": 3000, "isDefault": is_default
    })
}

#[tokio::test]
async fn credential_bearing_endpoints_are_rejected_before_persistence_or_network() {
    let server = TestServer::start().await;
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("loopback gateway");
    let at = listener.local_addr().expect("gateway address");
    for url in [
        format!("http://{SYNTHETIC}:synthetic-only@{at}/v1"),
        format!("http://{SYNTHETIC}@{at}/v1"),
        format!("http://:{SYNTHETIC}@{at}/v1"),
        format!("http://@{at}/v1"),
    ] {
        let mut body = input(Some("synthetic-key-field"));
        body["baseUrl"] = json!(url);
        for path in ["/api/llm/configs", "/api/llm/test"] {
            let payload = body.to_string();
            let result = timeout(
                Duration::from_secs(2),
                server.call("POST", path, Some(&payload)),
            )
            .await
            .expect("reject without waiting for upstream");
            assert_hidden(&result);
            assert_eq!(result.status, 400, "{path}");
            assert_eq!(result.json()["error"]["code"], "invalid_input");
        }
    }
    assert!(
        timeout(Duration::from_millis(30), listener.accept())
            .await
            .is_err()
    );
    assert!(
        server
            .db()
            .read(|conn| settings::get(conn, CONFIGS_KEY))
            .expect("config store")
            .is_none()
    );
    assert_eq!(
        server
            .db()
            .read(change_log::latest_seq)
            .expect("change log"),
        0
    );
    assert!(
        !server.data_dir().exists(),
        "rejection must precede API key sealing"
    );
}

#[tokio::test]
async fn legacy_unsafe_endpoints_stay_hidden_and_removable() {
    let server = TestServer::start().await;
    let safe_url = "https://example.invalid/teams/@fixture/v1/";
    let unsafe_url = format!("http://{SYNTHETIC}:synthetic-only@127.0.0.1:1/v1");
    server
        .db()
        .transaction(|tx| {
            settings::set(tx, CONFIGS_KEY, &json!([{"protocol": unsafe_url}]))?;
            settings::set(
                tx,
                CONFIGS_KEY,
                &json!([
                    config(LEGACY, &unsafe_url, true),
                    config("safe", safe_url, false)
                ]),
            )
        })
        .expect("legacy settings and event history");

    let list = server.call("GET", "/api/llm/configs", None).await;
    assert_hidden(&list);
    assert_eq!(list.status, 200);
    assert_eq!(list.json()["items"][0]["baseUrl"], "");
    assert_eq!(list.json()["items"][1]["baseUrl"], safe_url);
    let selected = server
        .call("POST", &format!("/api/llm/configs/{LEGACY}/default"), None)
        .await;
    assert_hidden(&selected);
    assert_eq!(selected.status, 400);
    assert!(selected.body.contains("重新添加"));
    let error = default_port(&server.state).expect_err("legacy default cannot create a transport");
    assert!(!error.message().contains(SYNTHETIC));
    assert!(error.message().contains("重新添加"));
    assert_eq!(
        server
            .db()
            .read(change_log::latest_seq)
            .expect("no mutation"),
        2
    );

    let changes = server.call("GET", "/api/sync/changes", None).await;
    assert_hidden(&changes);
    assert_eq!(changes.status, 200);
    let changes = changes.json();
    assert_eq!(changes["head"], 2);
    assert_eq!(changes["items"][0]["payload"], "null");
    let payload = changes["items"][1]["payload"]
        .as_str()
        .expect("public payload string");
    let historical: serde_json::Value = serde_json::from_str(payload).expect("public configs");
    assert_eq!(historical[0]["baseUrl"], "");
    assert_eq!(historical[1]["baseUrl"], safe_url);

    let switched = server
        .call("POST", "/api/llm/configs/safe/default", None)
        .await;
    assert_eq!(switched.status, 200);
    assert_eq!(
        default_port(&server.state)
            .expect("valid configuration")
            .expect("default port")
            .config()
            .base_url,
        safe_url
    );
    let saved = server
        .db()
        .read(|conn| settings::get(conn, CONFIGS_KEY))
        .expect("settings")
        .expect("configs");
    assert_eq!(
        saved[0]["baseUrl"], "",
        "subsequent writes do not re-store unsafe endpoints"
    );
    let deleted = server
        .call("DELETE", &format!("/api/llm/configs/{LEGACY}"), None)
        .await;
    assert_eq!(deleted.status, 200);
    assert_hidden(&deleted);
    let changes = server.call("GET", "/api/sync/changes", None).await;
    assert_hidden(&changes);
}

async fn upstream(
    Path(case): Path<String>,
    State(calls): State<Arc<AtomicUsize>>,
) -> Response<Body> {
    calls.fetch_add(1, Ordering::Relaxed);
    let (status, body) = match case.as_str() {
        "malformed" => (
            StatusCode::OK,
            Body::from(json!({"choices": SYNTHETIC}).to_string()),
        ),
        "ok" => (
            StatusCode::OK,
            Body::from(json!({"choices": [{"message": {"content": SYNTHETIC}}]}).to_string()),
        ),
        "stalled" => (
            StatusCode::BAD_GATEWAY,
            Body::from_stream(futures::stream::pending::<Result<String, std::io::Error>>()),
        ),
        _ => (
            StatusCode::from_bytes(case.as_bytes()).expect("fixture status"),
            Body::from(
                json!({"error": {"message": SYNTHETIC, "link": "https://example.invalid/private"}})
                    .to_string(),
            ),
        ),
    };
    Response::builder()
        .status(status)
        .header("x-provider-note", SYNTHETIC)
        .body(body)
        .expect("fixture response")
}

#[tokio::test]
async fn provider_probe_exposes_only_locally_generated_diagnostics() {
    let server = TestServer::start().await;
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("local fixture listener");
    let address = listener.local_addr().expect("local fixture address");
    let calls = Arc::new(AtomicUsize::new(0));
    let router = Router::new()
        .route("/provider/{case}/chat/completions", post(upstream))
        .with_state(Arc::clone(&calls));
    let task = tokio::spawn(async move {
        axum::serve(listener, router)
            .await
            .expect("serve local fixture");
    });
    for (case, ok, expected) in [
        ("401", false, "[auth] 鉴权失败（HTTP 401）"),
        ("403", false, "[auth] 鉴权失败（HTTP 403）"),
        ("429", false, "[rate_limited] 触发限流（HTTP 429）"),
        ("408", false, "[timeout] 网关超时（HTTP 408）"),
        ("504", false, "[timeout] 网关超时（HTTP 504）"),
        ("503", false, "[network] 上游错误（HTTP 503）"),
        ("422", false, "[bad_response] 请求被拒绝（HTTP 422）"),
        ("stalled", false, "[network] 上游错误（HTTP 502）"),
        (
            "malformed",
            false,
            "[bad_response] 网关响应不是合法的 chat completions JSON",
        ),
        ("ok", true, "模型连通性测试成功"),
    ] {
        let mut body = input(Some("separate-fixture-key"));
        body["baseUrl"] = json!(format!("http://{address}/provider/{case}"));
        let payload = body.to_string();
        let response = timeout(
            Duration::from_secs(2),
            server.call("POST", "/api/llm/test", Some(&payload)),
        )
        .await
        .expect("local probe must complete promptly");
        assert!(
            !response.body.contains(SYNTHETIC),
            "provider value escaped for {case}"
        );
        assert!(
            !response.body.contains("example.invalid"),
            "provider URL escaped for {case}"
        );
        assert_eq!(response.status, 200);
        let probe = response.json();
        assert_eq!(probe["ok"], ok);
        assert_eq!(probe["detail"], expected);
        assert!(probe["latencyMs"].is_u64());
    }
    assert_eq!(calls.load(Ordering::Relaxed), 10);
    assert_eq!(
        server
            .db()
            .read(change_log::latest_seq)
            .expect("probe never writes"),
        0
    );
    task.abort();
}
