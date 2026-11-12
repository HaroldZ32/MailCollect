//! HTTP/SSE client for the local API — the only transport between the iced UI
//! and `mc-server` (C1, AC-M1-09).
//!
//! The module is deliberately a transport, not a repository: it parses the
//! frozen DTOs from `mc-shared`, surfaces the frozen error envelope as
//! [`NetError`], and publishes connection state plus typed server events. It
//! holds no database handle and no `mc-store`/pipeline dependency, so the UI
//! cannot reach the core except over HTTP (contract §1.1).
//!
//! Three seams the shell and page lanes consume:
//!
//! * [`resolve`] / [`ApiClient::new`] — where the server is and which bearer
//!   token to send. The token comes from the launch environment, the CLI, or
//!   (for the address) the file the server writes; it is never persisted
//!   (§1.3).
//! * [`ApiClient`] — typed `GET`/`POST`/`PUT`/`PATCH`/`DELETE` helpers, the
//!   unauthenticated health probe, and byte downloads for attachments.
//! * [`event_subscription`] — the `/api/events` stream wired into iced. It
//!   resumes with `Last-Event-ID`, backs off on transport failure, and stops
//!   (rather than loops) on a rejected token (§9.4). Every emission is a
//!   [`NetEvent`], so a failed connection is UI state, not a panic.
//!
//! ## Module map
//!
//! | file | owns |
//! |---|---|
//! | [`config`] | token/base-URL resolution and normalization |
//! | [`client`] | reqwest calls, envelope classification, path encoding |
//! | [`sse`] | frame parser, event decoding, reconnect policy |
//! | [`state`] | [`ConnectionState`] and [`NetEvent`] for the UI |
//! | [`error`] | [`NetError`] and secret redaction |
//!
//! This module is the seam the shell integration lane wires into `app.rs`.
//! **M1 cleanup item (T73):** until that consumer lands, `dead_code` and
//! `unused_imports` would fire on every staged item, so the module carries the
//! allow below — the same staged-DI precedent as `mc-server::state`. Remove
//! `#![allow(dead_code, unused_imports)]` as soon as `app.rs` (or any page in
//! this crate) consumes this seam; the workspace clippy gate will then prove
//! nothing here is dead.

#![allow(dead_code, unused_imports)]

mod client;
mod config;
mod error;
mod sse;
mod state;

pub use client::{ApiClient, CONNECT_TIMEOUT, REQUEST_TIMEOUT, path_segment};
pub use config::{
    ADDR_FILE_ENV, ApiToken, BASE_URL_ENV, DEFAULT_BASE_URL, NetConfig, TOKEN_ENV, TOKEN_ENV_ALIAS,
    resolve, resolve_with,
};
pub use error::{NetError, redact};
pub use sse::{
    DEFAULT_RETRY, EVENT_NAMES, MAX_RETRY, SseFrame, SseParser, backoff_delay, decode_event,
    event_stream, jitter,
};
pub use state::{ConnectionState, NetEvent};

/// Resolves the handshake and builds a client in one step.
///
/// # Errors
/// [`NetError::Config`] when the address is unusable or the HTTP backend cannot
/// be initialized.
pub fn connect() -> Result<ApiClient, NetError> {
    ApiClient::new(resolve()?)
}

/// The iced subscription for `/api/events`.
///
/// The client is the subscription's identity (base URL + a token fingerprint),
/// so rebuilding the shell with a different token starts a fresh stream instead
/// of silently keeping the old one.
pub fn event_subscription(client: ApiClient) -> iced::Subscription<NetEvent> {
    iced::Subscription::run_with(client, |client| event_stream(client.clone()))
}

#[cfg(test)]
mod tests {
    use super::{ApiClient, NetConfig, event_subscription};

    #[test]
    fn the_subscription_is_built_from_a_client_without_touching_the_network() {
        let config = NetConfig::new("http://127.0.0.1:8787", None).expect("valid");
        let client = ApiClient::new(config).expect("client builds");
        // Building the subscription must not dial: it only identifies the stream.
        let _subscription = event_subscription(client);
    }
}
