//! The HTTP client for the local API: one bearer token, the frozen envelope,
//! and no transport other than HTTP (C1).
//!
//! All calls are typed: a success body is parsed into the frozen DTO from
//! `mc-shared`, and a failure is turned into [`NetError`] from the status plus
//! the `{error:{code,message}}` envelope (contract §1.4). Attachment downloads
//! are the one byte-shaped call. Server-sent events live in
//! [`super::sse`], which reuses the same client and header.
//!
//! The UI never sees a URL: callers pass an `/api/...` path and opaque ids go
//! through [`path_segment`].

use std::hash::{Hash, Hasher};
use std::time::Duration;

use mc_shared::api::HealthResponse;
use mc_shared::error::{ApiErrorBody, ApiErrorCode};
use reqwest::header::{ACCEPT, AUTHORIZATION};
use reqwest::{Method, RequestBuilder, Response, StatusCode};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::net::config::NetConfig;
use crate::net::error::{NetError, redact};

/// Reconnect/DNS budget for a single TCP connection.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Budget for one complete JSON request (not used for the SSE stream).
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// A cloneable handle to the local server.
///
/// Cloning is cheap (the inner `reqwest::Client` pools connections) and every
/// clone talks to the same server with the same token.
#[derive(Clone, Debug)]
pub struct ApiClient {
    config: NetConfig,
    http: reqwest::Client,
}

impl ApiClient {
    /// Builds a client for the resolved configuration.
    ///
    /// # Errors
    /// [`NetError::Config`] when the TLS/HTTP backend cannot be initialized.
    pub fn new(config: NetConfig) -> Result<Self, NetError> {
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(Duration::from_secs(45))
            .build()
            .map_err(|error| NetError::Config {
                message: format!("无法创建 HTTP 客户端：{error}"),
            })?;
        Ok(Self { config, http })
    }

    pub(crate) fn same_config(&self, other: &Self) -> bool {
        self.config == other.config
    }

    /// The server this client points at.
    #[must_use]
    pub fn base_url(&self) -> &str {
        self.config.base_url()
    }

    /// Whether authenticated calls can be made.
    #[must_use]
    pub fn has_token(&self) -> bool {
        self.config.has_token()
    }

    /// `GET /api/health` — the only unauthenticated endpoint (§3.1).
    ///
    /// # Errors
    /// [`NetError`] on transport failure or a non-2xx response.
    pub async fn health(&self) -> Result<HealthResponse, NetError> {
        let request = self
            .http
            .get(self.endpoint("/api/health"))
            .timeout(REQUEST_TIMEOUT);
        decode_json(send(request).await?).await
    }

    /// Performs an authenticated `GET` and parses the JSON body.
    ///
    /// # Errors
    /// [`NetError::MissingToken`] when no token is configured, plus any
    /// transport, envelope or decode failure.
    pub async fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T, NetError> {
        let request = self.authorized(Method::GET, path)?;
        decode_json(send(request).await?).await
    }

    /// Performs an authenticated `POST` with a JSON body.
    ///
    /// # Errors
    /// As [`Self::get_json`], plus a serialization failure surfaces as
    /// [`NetError::Config`] (the caller built an unserializable request).
    pub async fn post_json<B: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, NetError> {
        let request = self.authorized(Method::POST, path)?.json(body);
        decode_json(send(request).await?).await
    }

    pub(crate) async fn post_raw_json<T: DeserializeOwned>(
        &self,
        path: &str,
        bytes: Vec<u8>,
    ) -> Result<T, NetError> {
        let request = self
            .authorized(Method::POST, path)?
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(bytes);
        decode_json(send(request).await?).await
    }

    pub(crate) async fn post_multipart<T: DeserializeOwned>(
        &self,
        path: &str,
        form: reqwest::multipart::Form,
    ) -> Result<T, NetError> {
        let request = self.authorized(Method::POST, path)?.multipart(form);
        decode_json(send(request).await?).await
    }

    pub(crate) async fn post_bounded_pdf<B: Serialize + ?Sized>(
        &self,
        path: &str,
        body: &B,
        max: usize,
    ) -> Result<Vec<u8>, NetError> {
        let mut response = send(self.authorized(Method::POST, path)?.json(body)).await?;
        if !response.status().is_success() {
            return Err(error_from_response(response.status(), response).await);
        }
        let invalid = || NetError::Decode {
            message: "打印响应不是限额内的 PDF".into(),
        };
        if response
            .content_length()
            .is_some_and(|length| length > max as u64)
            || response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                != Some("application/pdf")
        {
            return Err(invalid());
        }
        let mut pdf = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| NetError::transport(&error))?
        {
            if chunk.len() > max.saturating_sub(pdf.len()) {
                return Err(invalid());
            }
            pdf.extend_from_slice(&chunk);
        }
        if !pdf.starts_with(b"%PDF-") {
            return Err(invalid());
        }
        Ok(pdf)
    }

    pub(crate) async fn archive_upload<T: DeserializeOwned>(
        &self,
        path: &str,
        form: reqwest::multipart::Form,
    ) -> Result<T, NetError> {
        let request = self.authorized(Method::POST, path)?.multipart(form);
        let response = request
            .send()
            .await
            .map_err(|error| NetError::transport(&error))?;
        decode_json(response).await
    }

    pub(crate) async fn archive_response(
        &self,
        path: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<Response, NetError> {
        let mut request = self.authorized(
            if body.is_some() {
                Method::POST
            } else {
                Method::GET
            },
            path,
        )?;
        if let Some(body) = body {
            request = request.json(body);
        }
        request
            .send()
            .await
            .map_err(|error| NetError::transport(&error))
    }

    pub(crate) async fn post_json_bytes<B: Serialize + ?Sized>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<Vec<u8>, NetError> {
        let request = self.authorized(Method::POST, path)?.json(body);
        read_body_bytes(send(request).await?).await
    }

    /// Performs an authenticated `PUT` with a JSON body.
    ///
    /// # Errors
    /// As [`Self::post_json`].
    pub async fn put_json<B: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, NetError> {
        let request = self.authorized(Method::PUT, path)?.json(body);
        decode_json(send(request).await?).await
    }

    /// Performs an authenticated `PATCH` with a JSON body.
    ///
    /// # Errors
    /// As [`Self::post_json`].
    pub async fn patch_json<B: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, NetError> {
        let request = self.authorized(Method::PATCH, path)?.json(body);
        decode_json(send(request).await?).await
    }

    /// Performs an authenticated `DELETE` and parses the JSON body.
    ///
    /// # Errors
    /// As [`Self::get_json`].
    pub async fn delete_json<T: DeserializeOwned>(&self, path: &str) -> Result<T, NetError> {
        let request = self.authorized(Method::DELETE, path)?;
        decode_json(send(request).await?).await
    }

    /// Downloads an attachment body (§5.6); the server sends bytes, not JSON.
    ///
    /// # Errors
    /// [`NetError::MissingToken`] when no token is configured, plus any
    /// transport or envelope failure.
    pub async fn get_bytes(&self, path: &str) -> Result<Vec<u8>, NetError> {
        let response = send(self.authorized(Method::GET, path)?).await?;
        read_body_bytes(response).await
    }

    /// Opens the SSE stream (§9.1). No total timeout: the body stays open.
    ///
    /// `last_event_id` is the `<epoch>:<seq>` of the last business event, sent
    /// as `Last-Event-ID` so the server can replay the gap (§9.4).
    ///
    /// # Errors
    /// [`NetError::MissingToken`] without a token; a 401 is surfaced as
    /// [`NetError::Unauthorized`] so the caller can stop retrying.
    pub async fn open_events(&self, last_event_id: Option<&str>) -> Result<Response, NetError> {
        let request = self
            .authorized(Method::GET, "/api/events")?
            .header(ACCEPT, "text/event-stream");
        let request = match last_event_id {
            Some(id) => request.header("last-event-id", id),
            None => request,
        };
        let response = request
            .send()
            .await
            .map_err(|error| NetError::transport(&error))?;
        let status = response.status();
        if status == StatusCode::UNAUTHORIZED {
            return Err(NetError::Unauthorized {
                message: "本地 API 拒绝了访问令牌".to_owned(),
            });
        }
        if !status.is_success() {
            return Err(error_from_response(status, response).await);
        }
        Ok(response)
    }

    /// Builds an authenticated request for `path`.
    fn authorized(&self, method: Method, path: &str) -> Result<RequestBuilder, NetError> {
        let token = self.config.token().ok_or(NetError::MissingToken)?;
        Ok(self
            .http
            .request(method, self.endpoint(path))
            .header(AUTHORIZATION, format!("Bearer {}", token.expose())))
    }

    /// Joins the base URL and an `/api/...` path.
    fn endpoint(&self, path: &str) -> String {
        let base = self.config.base_url();
        if path.starts_with('/') {
            format!("{base}{path}")
        } else {
            format!("{base}/{path}")
        }
    }
}

/// Subscription identity: the base URL plus a token fingerprint.
///
/// `Subscription::run_with` hashes its data to decide whether a stream must be
/// rebuilt. The token itself never enters a hasher — a fingerprint is enough to
/// notice a rotation, and hashing the secret would let a hash collision probe it.
impl Hash for ApiClient {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.config.base_url().hash(state);
        match self.config.token() {
            Some(token) => {
                1u8.hash(state);
                let bytes = token.expose().as_bytes();
                bytes.len().hash(state);
                let mut fingerprint: u64 = 0xcbf2_9ce4_8422_2325;
                for byte in bytes {
                    fingerprint ^= u64::from(*byte);
                    fingerprint = fingerprint.wrapping_mul(0x0000_0100_0000_01b3);
                }
                fingerprint.hash(state);
            }
            None => 0u8.hash(state),
        }
    }
}

/// Sends a request under the shared per-request timeout.
async fn send(request: RequestBuilder) -> Result<Response, NetError> {
    request
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(|error| NetError::transport(&error))
}

/// Turns a non-2xx response into the typed error.
async fn error_from_response(status: StatusCode, response: Response) -> NetError {
    let body = match response.text().await {
        Ok(body) => body,
        Err(error) => return NetError::transport(&error),
    };
    classify_error(status.as_u16(), &body)
}

/// Classifies a status + body pair against the frozen error envelope (§1.4).
fn classify_error(status: u16, body: &str) -> NetError {
    let error = match serde_json::from_str::<ApiErrorBody>(body) {
        Ok(envelope) => {
            let error = envelope.error;
            if error.code == ApiErrorCode::Unauthorized {
                NetError::Unauthorized {
                    message: error.message,
                }
            } else {
                NetError::Api {
                    status,
                    code: Some(error.code),
                    message: error.message,
                }
            }
        }
        Err(_) => NetError::Api {
            status,
            code: None,
            message: "服务端错误响应不符合契约".to_owned(),
        },
    };
    error.sanitized()
}

/// Parses a success body, or classifies the failure envelope.
async fn decode_json<T: DeserializeOwned>(response: Response) -> Result<T, NetError> {
    let status = response.status();
    if !status.is_success() {
        return Err(error_from_response(status, response).await);
    }
    response
        .json::<T>()
        .await
        .map_err(|error| NetError::decode(&error))
}

/// Percent-encodes one opaque id for use as a single path segment (§1.2).
///
/// Ids are opaque and may contain `/`, `?` or `#`; encoding keeps them one
/// segment instead of letting them rewrite the path.
#[must_use]
pub fn path_segment(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(char::from(byte));
            }
            _ => {
                encoded.push('%');
                encoded.push(char::from(HEX[usize::from(byte >> 4)]));
                encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
            }
        }
    }
    encoded
}

impl NetError {
    /// Replaces an envelope message that quotes a request line.
    fn sanitized(self) -> Self {
        match self {
            Self::Unauthorized { message } => Self::Unauthorized {
                message: redact(&message),
            },
            Self::Api {
                status,
                code,
                message,
            } => Self::Api {
                status,
                code,
                message: redact(&message),
            },
            other => other,
        }
    }
}

async fn read_body_bytes(response: Response) -> Result<Vec<u8>, NetError> {
    let status = response.status();
    if !status.is_success() {
        return Err(error_from_response(status, response).await);
    }
    response
        .bytes()
        .await
        .map(|bytes| bytes.to_vec())
        .map_err(|error| NetError::transport(&error))
}

#[cfg(test)]
mod tests {
    use super::{ApiClient, classify_error, path_segment};
    use crate::net::config::{ApiToken, NetConfig};
    use crate::net::error::NetError;
    use mc_shared::error::ApiErrorCode;

    fn client() -> ApiClient {
        let config = NetConfig::new("http://127.0.0.1:8787", None).expect("valid config");
        ApiClient::new(config).expect("client builds")
    }

    #[test]
    fn a_401_becomes_the_terminal_unauthorized_error() {
        let error = classify_error(
            401,
            r#"{"error":{"code":"unauthorized","message":"缺少或错误的访问令牌"}}"#,
        );
        assert_eq!(
            error,
            NetError::Unauthorized {
                message: "缺少或错误的访问令牌".to_owned(),
            }
        );
        assert!(error.is_auth());
    }

    #[test]
    fn a_contract_error_keeps_its_status_and_code() {
        let error = classify_error(
            502,
            r#"{"error":{"code":"upstream_error","message":"邮件服务器不可用"}}"#,
        );
        assert_eq!(
            error,
            NetError::Api {
                status: 502,
                code: Some(ApiErrorCode::UpstreamError),
                message: "邮件服务器不可用".to_owned(),
            }
        );
        assert!(error.is_retryable());
    }

    #[test]
    fn a_non_contract_body_does_not_break_the_classification() {
        let error = classify_error(500, "<html>boom</html>");
        assert_eq!(error.status(), Some(500));
        assert_eq!(error.code(), None);
        assert!(error.user_message().contains("契约"));
    }

    #[test]
    fn endpoints_join_without_doubling_the_slash() {
        let client = client();
        assert_eq!(
            client.endpoint("/api/health"),
            "http://127.0.0.1:8787/api/health"
        );
        assert_eq!(
            client.endpoint("api/health"),
            "http://127.0.0.1:8787/api/health"
        );
    }

    #[test]
    fn an_authenticated_call_without_a_token_fails_before_the_network() {
        let client = client();
        let error = match client.authorized(reqwest::Method::GET, "/api/profile") {
            Ok(_) => panic!("a tokenless client must refuse before the network"),
            Err(error) => error,
        };
        assert_eq!(error, NetError::MissingToken);
    }

    #[test]
    fn a_token_is_attached_as_a_bearer_header() {
        let token = ApiToken::parse("abc").expect("token");
        let config = NetConfig::new("http://127.0.0.1:8787", Some(token)).expect("valid");
        let client = ApiClient::new(config).expect("client builds");
        let request = client
            .authorized(reqwest::Method::GET, "/api/profile")
            .expect("authorized")
            .build()
            .expect("request builds");
        assert_eq!(
            request
                .headers()
                .get(reqwest::header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok()),
            Some("Bearer abc")
        );
    }

    #[test]
    fn opaque_ids_stay_one_path_segment() {
        assert_eq!(path_segment("abc-123_ZY.~"), "abc-123_ZY.~");
        assert_eq!(path_segment("a/b?c#d"), "a%2Fb%3Fc%23d");
        assert_eq!(path_segment("邮件"), "%E9%82%AE%E4%BB%B6");
    }

    #[test]
    fn the_subscription_identity_ignores_but_notices_token_rotation() {
        use std::hash::{Hash, Hasher};
        fn digest(client: &ApiClient) -> u64 {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            client.hash(&mut hasher);
            hasher.finish()
        }
        let first = ApiClient::new(
            NetConfig::new("http://127.0.0.1:8787", ApiToken::parse("a")).expect("valid"),
        )
        .expect("client");
        let second = ApiClient::new(
            NetConfig::new("http://127.0.0.1:8787", ApiToken::parse("b")).expect("valid"),
        )
        .expect("client");
        let same = ApiClient::new(
            NetConfig::new("http://127.0.0.1:8787", ApiToken::parse("a")).expect("valid"),
        )
        .expect("client");
        assert_eq!(digest(&first), digest(&same));
        assert_ne!(digest(&first), digest(&second));
    }
}
