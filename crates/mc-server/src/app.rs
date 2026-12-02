//! Router assembly for the local HTTP API.

use axum::Router;
use axum::middleware;

use crate::auth;
use crate::error;
use crate::routes;
use crate::state::AppState;

/// Builds the application router with `state` attached.
///
/// Every `/api/*` route except `GET /api/health` sits behind the bearer-token
/// middleware; unknown paths and unsupported methods answer with the JSON 404
/// envelope, and no static UI is served (API contract §1.4).
pub fn router(state: AppState) -> Router {
    let api = routes::router().route_layer(middleware::from_fn_with_state(
        state.clone(),
        auth::require_token,
    ));

    Router::new()
        .merge(api)
        .fallback(error::not_found)
        .method_not_allowed_fallback(error::not_found)
        .with_state(state)
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::path::PathBuf;

    use mc_store::db::Db;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::task::JoinHandle;

    use crate::auth::ApiToken;
    use crate::state::AppState;

    /// The token every test server starts with.
    pub(crate) const TEST_TOKEN: &str = "test-token";

    pub(crate) fn state() -> AppState {
        let db = Db::open_in_memory().expect("in-memory store");
        AppState::new(
            PathBuf::from("/tmp/mc-server-test"),
            db,
            ApiToken::new(TEST_TOKEN),
        )
    }

    /// A real listener on an ephemeral loopback port, serving the real router.
    pub(crate) struct TestServer {
        address: String,
        handle: JoinHandle<()>,
    }

    impl TestServer {
        pub(crate) async fn start() -> Self {
            Self::start_with_state(state()).await
        }

        pub(crate) async fn start_with_state(state: AppState) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind ephemeral port");
            let address = listener.local_addr().expect("listener address").to_string();
            let router = super::router(state);
            let handle = tokio::spawn(async move {
                let _ = axum::serve(listener, router).await;
            });
            Self { address, handle }
        }

        pub(crate) async fn call(
            &self,
            method: &str,
            path: &str,
            token: Option<&str>,
            body: Option<&str>,
        ) -> TestResponse {
            let authorization = token.map(|token| format!("Authorization: Bearer {token}"));
            self.call_with_authorization(method, path, authorization.as_deref(), body)
                .await
        }

        pub(crate) async fn call_with_authorization(
            &self,
            method: &str,
            path: &str,
            authorization: Option<&str>,
            body: Option<&str>,
        ) -> TestResponse {
            let mut stream = TcpStream::connect(&self.address).await.expect("connect");
            let body = body.unwrap_or("");
            let body_length = body.len();
            let authorization = authorization
                .map(|header| format!("{header}\r\n"))
                .unwrap_or_default();
            let content_type = if body.is_empty() {
                ""
            } else {
                "Content-Type: application/json\r\n"
            };
            let request = format!(
                "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n{authorization}{content_type}Content-Length: {body_length}\r\n\r\n{body}"
            );

            stream
                .write_all(request.as_bytes())
                .await
                .expect("write request");
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw).await.expect("read response");
            TestResponse::parse(&raw)
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    pub(crate) struct TestResponse {
        pub(crate) status: u16,
        pub(crate) body: String,
    }

    impl TestResponse {
        fn parse(raw: &[u8]) -> Self {
            let text = String::from_utf8_lossy(raw).into_owned();
            let (head, body) = match text.split_once("\r\n\r\n") {
                Some((head, body)) => (head, body),
                None => (text.as_str(), ""),
            };
            let status: u16 = head
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .and_then(|code| code.parse().ok())
                .expect("HTTP status line");
            Self {
                status,
                body: body.to_owned(),
            }
        }

        pub(crate) fn json(&self) -> serde_json::Value {
            serde_json::from_str(&self.body).unwrap_or_else(|error| {
                panic!("response body is not JSON ({error}): {}", self.body)
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::test_support::{TEST_TOKEN, TestServer};

    #[tokio::test]
    async fn health_is_the_only_unauthenticated_endpoint() {
        let server = TestServer::start().await;

        let health = server.call("GET", "/api/health", None, None).await;
        assert_eq!(health.status, 200);
        assert_eq!(
            health.json(),
            json!({
                "ok": true,
                "status": "ok",
                "version": env!("CARGO_PKG_VERSION"),
                "dbPath": "sqlite",
                "hasProfile": false,
                "accountCount": 0
            })
        );
    }

    #[tokio::test]
    async fn a_missing_or_wrong_token_is_401_with_the_contract_envelope() {
        let server = TestServer::start().await;

        for token in [None, Some("wrong-token"), Some("")] {
            let response = server.call("GET", "/api/profile", token, None).await;
            assert_eq!(response.status, 401, "token={token:?}");
            assert_eq!(
                response.json(),
                json!({"error": {"code": "unauthorized", "message": "缺少或错误的访问令牌"}}),
                "token={token:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_valid_token_reaches_the_api() {
        let server = TestServer::start().await;
        let response = server
            .call("GET", "/api/profile", Some(TEST_TOKEN), None)
            .await;

        assert_eq!(response.status, 200);
        assert_eq!(response.json(), json!({"profile": null}));
    }

    #[tokio::test]
    async fn unknown_paths_and_methods_answer_with_a_json_404() {
        let server = TestServer::start().await;

        for (method, path) in [
            ("GET", "/api/does-not-exist"),
            ("GET", "/"),
            ("GET", "/index.html"),
            ("DELETE", "/api/health"),
        ] {
            let response = server.call(method, path, Some(TEST_TOKEN), None).await;
            assert_eq!(response.status, 404, "{method} {path}");
            assert_eq!(
                response.json()["error"]["code"],
                "not_found",
                "{method} {path}"
            );
        }
    }

    #[tokio::test]
    async fn query_tokens_are_only_accepted_on_the_sse_path() {
        let server = TestServer::start().await;
        let response = server
            .call("GET", "/api/profile?token=test-token", None, None)
            .await;

        assert_eq!(response.status, 401);
    }

    #[tokio::test]
    async fn the_bearer_scheme_is_case_sensitive() {
        let server = TestServer::start().await;

        for (header, expected) in [
            ("Authorization: Bearer test-token", 200),
            ("Authorization: bearer test-token", 401),
            ("Authorization: BASIC test-token", 401),
            ("Authorization: Bearer", 401),
        ] {
            let response = server
                .call_with_authorization("GET", "/api/profile", Some(header), None)
                .await;
            assert_eq!(response.status, expected, "{header}");
        }
    }

    #[tokio::test]
    async fn malformed_json_is_400_invalid_input() {
        let server = TestServer::start().await;
        let response = server
            .call("PUT", "/api/profile", Some(TEST_TOKEN), Some("{oops"))
            .await;

        assert_eq!(response.status, 400);
        assert_eq!(response.json()["error"]["code"], "invalid_input");
    }
}
