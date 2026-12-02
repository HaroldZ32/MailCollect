//! Microsoft Graph backend.
//!
//! The adapter is split into four seams:
//!
//! - [`config`] validates the account (client id, cache path, tenant, base URL)
//!   before any I/O;
//! - [`auth`] owns the RFC 8628 device-code flow and the 0600 token cache;
//! - [`http`] is the transport seam (`reqwest` in production, a scripted fake
//!   in tests), so the adapter tests never open a socket;
//! - [`source`] implements [`MailSource`](crate::types::MailSource): delta sync,
//!   folders, message/attachment reads, flags, move/delete, search, and
//!   `/me/sendMail`.
//!
//! Security invariants: the bearer token only lives in the `Authorization`
//! header, the refresh token only in the cache file (mode 0600), and no error
//! message or log line contains either. A missing `clientId`/`cachePath` is a
//! typed `not_configured` returned before a socket is opened.

mod auth;
mod config;
mod http;
mod json;
mod reqwest_http;
mod source;

#[cfg(test)]
mod tests;

use jiff::Timestamp;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;

pub use auth::{AuthOptions, DeviceCodeAuth, GraphAuth, GraphCacheCipher, remove_token_cache};
pub use config::{
    DEFAULT_AUTH_BASE_URL, DEFAULT_GRAPH_BASE_URL, DEFAULT_INITIAL_LIMIT, DEFAULT_TENANT,
    DEFAULT_TIMEOUT_MS, GraphConfig, MAIL_READ_SCOPE, MAIL_READ_WRITE_SCOPE, MAIL_SEND_SCOPE,
    MAX_INITIAL_LIMIT, MAX_TIMEOUT_MS, MIN_TIMEOUT_MS, OFFLINE_ACCESS_SCOPE,
};
pub use http::{GraphHttp, HttpMethod, HttpRequest, HttpResponse};
pub use reqwest_http::ReqwestHttp;
pub use source::GraphSource;

use crate::types::DeviceCodeCallback;

/// Clock abstraction for token expiry and the device-code deadline.
pub trait GraphClock: Send + Sync {
    /// Current Unix time in milliseconds.
    fn now_ms(&self) -> i64;
}

/// Production clock.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl GraphClock for SystemClock {
    fn now_ms(&self) -> i64 {
        Timestamp::now().as_millisecond()
    }
}

/// Async sleep abstraction; tests inject a no-op/recording sleeper.
pub trait GraphSleeper: Send + Sync {
    /// Sleep for `duration`.
    fn sleep<'a>(&'a self, duration: Duration) -> BoxFuture<'a, ()>;
}

/// Production sleeper on the Tokio runtime.
#[derive(Clone, Copy, Debug, Default)]
pub struct TokioSleeper;

impl GraphSleeper for TokioSleeper {
    fn sleep<'a>(&'a self, duration: Duration) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            tokio::time::sleep(duration).await;
        })
    }
}

/// Construction options for [`GraphSource`].
///
/// Defaults are production behaviour. Tests inject `http`/`auth` (fake IdP and
/// Graph pages), a fixed clock and a recording sleeper.
#[derive(Clone)]
pub struct GraphOptions {
    /// HTTP transport; `None` builds [`ReqwestHttp`].
    pub http: Option<Arc<dyn GraphHttp>>,
    /// Authentication; `None` builds [`DeviceCodeAuth`] from the account config.
    pub auth: Option<Arc<dyn GraphAuth>>,
    /// Optional protection for the on-disk token cache.
    pub cache_cipher: Option<Arc<dyn GraphCacheCipher>>,
    /// Authority base URL used when `auth` is not injected.
    pub auth_base_url: String,
    /// Clock used by the default auth object.
    pub clock: Arc<dyn GraphClock>,
    /// Sleeper used by the default auth object.
    pub sleeper: Arc<dyn GraphSleeper>,
    /// Optional device-code callback stored on the default auth object.
    pub on_device_code: Option<DeviceCodeCallback>,
}

impl Default for GraphOptions {
    fn default() -> Self {
        Self {
            http: None,
            auth: None,
            cache_cipher: None,
            auth_base_url: DEFAULT_AUTH_BASE_URL.to_owned(),
            clock: Arc::new(SystemClock),
            sleeper: Arc::new(TokioSleeper),
            on_device_code: None,
        }
    }
}

impl fmt::Debug for GraphOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GraphOptions")
            .field("http", &self.http.as_ref().map(|_| "injected"))
            .field("auth", &self.auth.as_ref().map(|_| "injected"))
            .field("auth_base_url", &self.auth_base_url)
            .finish_non_exhaustive()
    }
}
