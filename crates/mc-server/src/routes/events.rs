//! Server-sent event stream endpoints.

use axum::{
    Router,
    extract::State,
    http::{HeaderMap, HeaderValue, Uri},
    response::{IntoResponse, Response},
    routing::get,
};

use crate::{auth::query_parameter, sse, state::AppState};

pub fn router() -> Router<AppState> {
    Router::new().route("/api/events", get(events))
}

async fn events(State(state): State<AppState>, headers: HeaderMap, uri: Uri) -> Response {
    let query_id = query_parameter(uri.query(), "lastEventId");
    let last_id = match headers.get("last-event-id") {
        Some(value) => Some(value.to_str().unwrap_or("invalid")),
        None => query_id.as_deref(),
    };
    let mut response =
        sse::connect(state.events, state.shutdown.subscribe(), last_id).into_response();
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
}

#[cfg(test)]
mod tests {
    use std::{net::SocketAddr, time::Duration};

    use mc_shared::events::{ErrorEventData, ServerEvent};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        task::JoinHandle,
    };

    use crate::{app, app::test_support::state, state::AppState};

    struct Listener {
        address: SocketAddr,
        task: JoinHandle<()>,
    }

    impl Listener {
        async fn start(state: AppState) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let address = listener.local_addr().expect("address");
            let task = tokio::spawn(async move {
                axum::serve(listener, app::router(state))
                    .await
                    .expect("serve");
            });
            Self { address, task }
        }

        async fn request(
            &self,
            method: &str,
            path: &str,
            body: &str,
            status: u16,
        ) -> serde_json::Value {
            let mut stream = TcpStream::connect(self.address).await.expect("connect");
            stream.write_all(format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer test-token\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).await.expect("request");
            let mut response = String::new();
            stream
                .read_to_string(&mut response)
                .await
                .expect("HTTP response");
            let (head, body) = response.split_once("\r\n\r\n").expect("HTTP message");
            assert!(
                head.starts_with(&format!("HTTP/1.1 {status} ")),
                "unexpected HTTP response status"
            );
            serde_json::from_str(body).expect("JSON response")
        }

        async fn connect(&self, query: &str, headers: &str) -> TcpStream {
            let mut stream = TcpStream::connect(self.address).await.expect("connect");
            stream
                .write_all(
                    format!("GET /api/events{query} HTTP/1.1\r\nHost: 127.0.0.1\r\n{headers}\r\n")
                        .as_bytes(),
                )
                .await
                .expect("request");
            stream
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn read_through(stream: &mut TcpStream, marker: &str, timeout: Duration) -> String {
        tokio::time::timeout(timeout, async {
            let mut got = Vec::new();
            let mut chunk = [0; 1024];
            loop {
                let count = stream.read(&mut chunk).await.expect("read stream");
                assert!(count > 0, "stream ended before {marker:?}");
                got.extend_from_slice(&chunk[..count]);
                let text = String::from_utf8_lossy(&got);
                if text.contains(marker) {
                    return text.into_owned();
                }
            }
        })
        .await
        .expect("SSE frame arrived before deadline")
    }

    fn publish(state: &AppState, message: &str) {
        state.events.publish(ServerEvent::Error(ErrorEventData {
            message: message.into(),
        }));
    }

    #[tokio::test]
    async fn authenticates_and_replays_once_before_live_delivery() {
        let state = state();
        let epoch = state.events.epoch();
        publish(&state, "already received");
        publish(&state, "missed event");
        let listener = Listener::start(state.clone()).await;
        let mut unauthorized = listener.connect("", "").await;
        let response =
            read_through(&mut unauthorized, "unauthorized", Duration::from_secs(2)).await;
        assert!(response.contains("401 Unauthorized"));

        let headers = format!("Authorization: Bearer test-token\r\nLast-Event-ID: {epoch}:1\r\n");
        let mut stream = listener.connect("?lastEventId=invalid", &headers).await;
        let initial = read_through(&mut stream, "missed event", Duration::from_secs(2)).await;
        assert!(initial.contains("content-type: text/event-stream"));
        assert!(initial.contains("cache-control: no-cache"));
        assert!(initial.contains("x-accel-buffering: no"));
        assert!(initial.find("retry: 3000").unwrap() < initial.find("event: ready").unwrap());
        assert!(initial.find("event: ready").unwrap() < initial.find("event: error").unwrap());
        assert!(initial.contains(&format!("id: {epoch}:2")));
        assert!(!initial.contains("already received") && !initial.contains("event: resync"));
        assert!(!initial.contains("test-token"));
        publish(&state, "live event");
        let live = read_through(&mut stream, "live event", Duration::from_secs(2)).await;
        assert!(live.contains(&format!("id: {epoch}:3")));
        assert!(!live.contains("missed event"));
        let heartbeat = read_through(&mut stream, ": hb\n\n", Duration::from_secs(18)).await;
        assert!(!heartbeat.contains("id:"));
    }

    #[tokio::test]
    async fn account_invalidation_is_emitted_only_after_a_committed_receive_change() {
        let mut state = state();
        let data = std::env::temp_dir().join(format!("mc-t100-{}", uuid::Uuid::new_v4()));
        state.data_dir = data.clone();
        struct FixtureDir(std::path::PathBuf);
        impl Drop for FixtureDir {
            fn drop(&mut self) {
                if let Err(error) = std::fs::remove_dir_all(&self.0) {
                    eprintln!("could not remove account test data: {error}");
                }
            }
        }
        let _fixture = FixtureDir(data);
        let listener = Listener::start(state.clone()).await;
        let account = listener.request("POST", "/api/accounts", r#"{"provider":"imap","email":"fixture@example.test","label":"fixture","config":{},"secret":"fixture-only"}"#, 201).await;
        let id = account["account"]["id"]
            .as_str()
            .expect("fixture account id");
        let path = format!("/api/accounts/{id}");
        let mut stream = listener
            .connect("", "Authorization: Bearer test-token\r\n")
            .await;
        read_through(&mut stream, "event: ready", Duration::from_secs(2)).await;
        let before = state.events.latest_id();
        listener
            .request("PATCH", &path, r#"{"enabled":"no"}"#, 400)
            .await;
        assert_eq!(state.events.latest_id(), before);
        state.db.transaction(|tx| {
            tx.execute_batch("CREATE TEMP TRIGGER fixture_reject_update BEFORE UPDATE ON accounts BEGIN SELECT RAISE(ABORT,'fixture transaction denied'); END")?;
            Ok(())
        }).expect("fixture failure trigger");
        listener
            .request("PATCH", &path, r#"{"enabled":false}"#, 500)
            .await;
        assert_eq!(state.events.latest_id(), before);
        let list = listener.request("GET", "/api/accounts", "", 200).await;
        assert_eq!(list["items"][0]["enabled"], true);
        state
            .db
            .transaction(|tx| {
                tx.execute_batch("DROP TRIGGER fixture_reject_update")?;
                Ok(())
            })
            .expect("restore account writes");

        for (enabled, expected) in [(false, "stopped"), (true, "idle")] {
            let data = serde_json::json!({"enabled": enabled}).to_string();
            listener.request("PATCH", &path, &data, 200).await;
            let expected_data = serde_json::json!({"accountId": id}).to_string();
            let frame = read_through(&mut stream, &expected_data, Duration::from_secs(2)).await;
            assert!(frame.contains("event: account-sync"));
            assert!(!frame.contains("event: email") && !frame.contains("fixture-only"));
            let accounts = listener.request("GET", "/api/accounts", "", 200).await;
            assert_eq!(accounts["items"][0]["syncState"], expected);
        }
        assert_eq!(state.events.latest_id(), before + 2);
    }

    #[tokio::test]
    async fn replay_keeps_refresh_event_and_id_but_suppresses_native_notification() {
        let state = state();
        let epoch = state.events.epoch();
        publish(&state, "checkpoint");
        let listener = Listener::start(state.clone()).await;
        let auth = "Authorization: Bearer test-token\r\n";
        let mut live = listener.connect("", auth).await;
        read_through(&mut live, "event: ready", Duration::from_secs(2)).await;
        state
            .events
            .publish(ServerEvent::Email(mc_shared::events::EmailEventData {
                id: "fixture-message".into(),
                account_id: "fixture-account".into(),
                subject: "fixture".into(),
                from_name: None,
                from_email: Some("fixture@example.test".into()),
                notify: Some(true),
            }));
        let first = read_through(&mut live, r#""notify":true"#, Duration::from_secs(2)).await;
        assert!(first.contains(&format!("id: {epoch}:2")));
        let mut reconnect = listener
            .connect("", &format!("{auth}Last-Event-ID: {epoch}:1\r\n"))
            .await;
        let replayed =
            read_through(&mut reconnect, r#""notify":false"#, Duration::from_secs(2)).await;
        assert!(replayed.contains(&format!("id: {epoch}:2")));
        assert!(replayed.contains("fixture-message"));
    }

    #[tokio::test]
    async fn requests_resync_for_evicted_invalid_and_foreign_ids() {
        let state = state();
        let epoch = state.events.epoch();
        for _ in 0..1025 {
            publish(&state, "historical");
        }
        let listener = Listener::start(state).await;
        for (id, reason) in [
            (format!("{epoch}:1"), "gap"),
            (format!("{epoch}:9999"), "invalid"),
            (format!("{}:1", uuid::Uuid::new_v4()), "epoch"),
        ] {
            let query = format!("?token=test-token&lastEventId={id}");
            let mut stream = listener.connect(&query, "").await;
            let response = read_through(
                &mut stream,
                &format!(r#"{{"reason":"{reason}"}}"#),
                Duration::from_secs(2),
            )
            .await;
            assert!(
                response.find("event: ready").unwrap() < response.find("event: resync").unwrap()
            );
            assert!(!response.contains("id:") && !response.contains("historical"));
        }
    }
}
