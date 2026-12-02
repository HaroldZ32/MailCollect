//! Local API authentication (API contract §1.3).
//!
//! The token is generated per launch (or taken from the environment). It is
//! only ever compared in constant time and is never logged, persisted or echoed
//! in a response: the only surface that can leak it is its `Debug` rendering,
//! which is explicitly redacted.

use std::fmt;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::HeaderMap;
use axum::http::header::AUTHORIZATION;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use uuid::Uuid;

use mc_shared::error::ApiErrorCode;

use crate::error::ApiError;
use crate::state::AppState;

/// Primary environment override; the v1.1 name the desktop handshake uses.
pub const TOKEN_ENV: &str = "MAILCOLLECT_TOKEN";

/// Rust-era alias for [`TOKEN_ENV`].
pub const TOKEN_ENV_ALIAS: &str = "MC_API_TOKEN";

/// The bearer token of this server launch.
#[derive(Clone)]
pub struct ApiToken {
    value: Arc<str>,
}

impl ApiToken {
    /// Wraps an explicit secret (tests, CLI handshake).
    pub fn new(secret: impl Into<String>) -> Self {
        let secret: String = secret.into();
        Self {
            value: Arc::from(secret),
        }
    }

    /// Generates a fresh 256-bit token; URL-safe because it is also accepted as
    /// an SSE `?token=` query value.
    pub fn generate() -> Self {
        let first = Uuid::new_v4().simple().to_string();
        let second = Uuid::new_v4().simple().to_string();
        Self::new(format!("{first}{second}"))
    }

    /// Reads [`TOKEN_ENV`] (or [`TOKEN_ENV_ALIAS`]) when set and non-empty.
    pub fn from_env() -> Option<Self> {
        for key in [TOKEN_ENV, TOKEN_ENV_ALIAS] {
            if let Ok(value) = std::env::var(key)
                && !value.is_empty()
            {
                return Some(Self::new(value));
            }
        }
        None
    }

    /// The environment override when present, otherwise a per-launch secret.
    pub fn from_env_or_generate() -> Self {
        Self::from_env().unwrap_or_else(Self::generate)
    }

    /// Constant-time comparison against a presented credential.
    #[must_use]
    pub fn matches(&self, candidate: &str) -> bool {
        constant_time_eq(self.value.as_bytes(), candidate.as_bytes())
    }
}

impl fmt::Debug for ApiToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ApiToken(<redacted>)")
    }
}

/// Axum middleware enforcing the bearer-token contract.
///
/// `GET /api/health` is unauthenticated; `GET /api/events` may fall back to a
/// `?token=` query value only when the request carries no bearer header. Every
/// other request needs `Authorization: Bearer <token>`.
pub async fn require_token(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    if is_health(request.uri().path()) {
        return next.run(request).await;
    }

    let candidate: Option<String> = match bearer_token(request.headers()) {
        Some(token) => Some(token.to_owned()),
        None if is_sse(&request) => query_parameter(request.uri().query(), "token"),
        None => None,
    };
    let authorized = candidate.is_some_and(|token| state.token.matches(&token));
    if !authorized {
        return ApiError::new(ApiErrorCode::Unauthorized, "缺少或错误的访问令牌").into_response();
    }

    next.run(request).await
}

fn is_health(path: &str) -> bool {
    path == "/api/health"
}

fn is_sse(request: &Request) -> bool {
    request.method() == axum::http::Method::GET && request.uri().path() == "/api/events"
}

/// The token of a well-formed `Authorization: Bearer …` header; a header with a
/// different scheme yields `None` (which only SSE may recover via `?token=`).
fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}

pub(crate) fn query_parameter(query: Option<&str>, key: &str) -> Option<String> {
    let query = query?;
    query.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        if name == key {
            Some(percent_decode(value))
        } else {
            None
        }
    })
}

/// Decodes `%XX` escapes and `+` in a query value; invalid escapes stay as-is.
fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                match (hex_value(bytes[index + 1]), hex_value(bytes[index + 2])) {
                    (Some(high), Some(low)) => {
                        decoded.push(high << 4 | low);
                        index += 3;
                    }
                    _ => {
                        decoded.push(bytes[index]);
                        index += 1;
                    }
                }
            }
            b'+' => {
                decoded.push(b' ');
                index += 1;
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Constant-time byte comparison: no early exit and no branch on the first
/// differing byte. The length itself is not secret.
fn constant_time_eq(expected: &[u8], provided: &[u8]) -> bool {
    let mut difference = u8::from(expected.len() != provided.len());
    let length = expected.len().max(provided.len());
    for index in 0..length {
        let expected_byte = expected.get(index).copied().unwrap_or(0);
        let provided_byte = provided.get(index).copied().unwrap_or(0);
        difference |= expected_byte ^ provided_byte;
    }
    difference == 0
}

#[cfg(test)]
mod tests {
    use super::{ApiToken, constant_time_eq, percent_decode, query_parameter};

    #[test]
    fn tokens_match_only_the_exact_secret() {
        let token = ApiToken::new("s3cr3t-token");
        assert!(token.matches("s3cr3t-token"));
        assert!(!token.matches("s3cr3t-toke"));
        assert!(!token.matches("S3CR3T-TOKEN"));
        assert!(!token.matches(""));
    }

    #[test]
    fn token_debug_never_prints_the_secret() {
        let token = ApiToken::new("super-secret-value");
        let rendered = format!("{token:?}");
        assert_eq!(rendered, "ApiToken(<redacted>)");
        assert!(!rendered.contains("super-secret-value"));
    }

    #[test]
    fn query_tokens_are_decoded() {
        assert_eq!(
            query_parameter(Some("a=1&token=s3cr3t"), "token").as_deref(),
            Some("s3cr3t")
        );
        assert_eq!(
            query_parameter(Some("token=a%2Bb+c"), "token").as_deref(),
            Some("a+b c")
        );
        assert_eq!(
            query_parameter(Some("token=a%zz"), "token").as_deref(),
            Some("a%zz")
        );
        assert_eq!(query_parameter(Some("other=1"), "token"), None);
        assert_eq!(query_parameter(None, "token"), None);
    }

    #[test]
    fn constant_time_comparison_is_exact() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn percent_decoding_tolerates_plain_values() {
        assert_eq!(percent_decode("abc123"), "abc123");
    }
}
