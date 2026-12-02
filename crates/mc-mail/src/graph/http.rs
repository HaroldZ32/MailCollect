//! The network seam for the Graph adapter.
//!
//! Production wires [`ReqwestHttp`](super::reqwest_http::ReqwestHttp); tests use
//! a scripted fake, so no test ever touches a socket. Requests and responses
//! have redacted `Debug` implementations: a base64 MIME body or a Graph page is
//! never printed by accident.

use std::fmt;
use std::time::Duration;

use crate::types::MailFuture;

/// HTTP verbs Graph operations need.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpMethod {
    Get,
    Post,
    Patch,
    Delete,
}

impl HttpMethod {
    /// Stable spelling (used by tests and by the transport).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
        }
    }
}

/// One outbound request.
#[derive(Clone)]
pub struct HttpRequest {
    pub method: HttpMethod,
    pub url: String,
    /// Header pairs, including `Authorization` once the caller has a token.
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    pub timeout: Duration,
}

impl fmt::Debug for HttpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.headers.iter().map(|(name, _)| name.as_str()).collect();
        f.debug_struct("HttpRequest")
            .field("method", &self.method)
            .field("url", &self.url)
            .field("header_names", &names)
            .field("body_len", &self.body.as_ref().map_or(0, Vec::len))
            .field("timeout", &self.timeout)
            .finish()
    }
}

/// One response, status plus raw bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

impl HttpResponse {
    /// Whether the status is 2xx.
    #[must_use]
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// Lossy UTF-8 view of the body, for error classification only.
    #[must_use]
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

impl fmt::Debug for HttpResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpResponse")
            .field("status", &self.status)
            .field("body_len", &self.body.len())
            .finish()
    }
}

/// The injected transport. Tests provide a scripted implementation; production
/// provides the `reqwest` one.
pub trait GraphHttp: Send + Sync {
    /// Execute one request. Transport failures are typed [`MailError`]s.
    ///
    /// [`MailError`]: crate::errors::MailError
    /// Whether this transport can capture optional MIME reads alongside a delta page.
    fn capture_original_on_sync(&self) -> bool {
        false
    }

    fn execute<'a>(&'a self, request: HttpRequest) -> MailFuture<'a, HttpResponse>;

    /// Read a search page without following redirects. `None` is an oversized page.
    fn execute_search(&self, request: HttpRequest) -> MailFuture<'_, Option<HttpResponse>> {
        Box::pin(async move { self.execute(request).await.map(Some) })
    }
}

/// RFC 3986 percent-encoding for one URL path/query component.
///
/// Only unreserved characters survive; a space becomes `%20`. Used for message
/// ids, folder ids and query values, so an id can never escape its segment.
#[must_use]
pub(crate) fn encode_component(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                encoded.push(char::from(byte));
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

/// `application/x-www-form-urlencoded` body from ordered pairs.
#[must_use]
pub(crate) fn form_encode(pairs: &[(&str, &str)]) -> Vec<u8> {
    let mut body = String::new();
    for (index, (key, value)) in pairs.iter().enumerate() {
        if index > 0 {
            body.push('&');
        }
        body.push_str(&encode_component(key));
        body.push('=');
        body.push_str(&encode_component(value));
    }
    body.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_reserved_characters() {
        assert_eq!(encode_component("a b/c?d=e"), "a%20b%2Fc%3Fd%3De");
        assert_eq!(encode_component("张三"), "%E5%BC%A0%E4%B8%89");
    }

    #[test]
    fn form_encoding_keeps_pairs_ordered() {
        let body = String::from_utf8(form_encode(&[("grant_type", "a b"), ("client_id", "x/y")]))
            .expect("utf8");
        assert_eq!(body, "grant_type=a%20b&client_id=x%2Fy");
    }
}
