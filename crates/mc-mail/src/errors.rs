//! Mail protocol and transport error types.
//!
//! Three hard rules, ported from the v1.1 behaviour reference
//! (`packages/core/src/mail/errors.ts`):
//!
//! 1. An adapter never lets a vendor exception escape: callers only ever see
//!    [`MailError`] with a [`MailErrorCode`] and an explicit `retryable` flag.
//! 2. A secret never appears in an error message: every message assembled here
//!    runs through [`redact`] first.
//! 3. The message stays readable: a Chinese conclusion first, then the
//!    vendor text (already redacted), so troubleshooting does not require
//!    guessing vendor internals.

use std::fmt;
use std::io;

/// Placeholder every non-empty secret is replaced with.
pub const REDACTED_PLACEHOLDER: &str = "***";

/// Hint shown when an operation timed out.
const TIMEOUT_HINT: &str = "连接邮件服务器超时：网络不通、被防火墙拦截或服务器无响应";

/// Why a mailbox operation failed. Adapters map vendor errors onto these.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MailErrorCode {
    /// Credentials were rejected, or the token lacks a required scope.
    /// Not retryable: the user must fix the password or re-authorise.
    Auth,
    /// Connection, DNS, timeout or reset. Usually retryable.
    Network,
    /// The server answered, but the content/state violates the protocol, or
    /// the account configuration is incomplete in a protocol sense.
    Protocol,
    /// This build has no adapter for the protocol (legacy compatibility code).
    NotSupported,
    /// The account or adapter is missing required configuration (no EWS URL,
    /// no client id, ...).
    NotConfigured,
    /// The protocol supports it, but this server/account does not.
    Unsupported,
    /// The provider is throttling; retry later.
    RateLimited,
}

impl MailErrorCode {
    /// Stable machine-readable spelling (also the wire spelling used by the
    /// v1.1 API error shape).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auth => "auth",
            Self::Network => "network",
            Self::Protocol => "protocol",
            Self::NotSupported => "not_supported",
            Self::NotConfigured => "not_configured",
            Self::Unsupported => "unsupported",
            Self::RateLimited => "rate_limited",
        }
    }

    /// Whether a retry may plausibly succeed when nothing else changes.
    #[must_use]
    pub const fn default_retryable(self) -> bool {
        matches!(self, Self::Network | Self::RateLimited)
    }

    /// Readable conclusion for this code; `MailError` prefixes the message with it.
    #[must_use]
    pub const fn hint(self) -> &'static str {
        match self {
            Self::Auth => "认证失败：请检查账号、密码/应用专用密码，或重新授权",
            Self::Network => "连接邮件服务器失败",
            Self::Protocol => "邮件服务器返回了无法识别的响应",
            Self::NotSupported => "当前版本不支持这个邮箱协议",
            Self::NotConfigured => "缺少必要配置",
            Self::Unsupported => "当前服务器不支持这个操作",
            Self::RateLimited => "邮件服务器限流，请稍后重试",
        }
    }
}

impl fmt::Display for MailErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The only error type a mailbox adapter may raise.
///
/// Cheap to clone (adapters re-raise the same failure to several callers) and
/// free of any vendor `source`: a vendor error often carries the connection
/// configuration, password included, and a printed `source` would leak it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailError {
    code: MailErrorCode,
    message: String,
    retryable: bool,
}

impl MailError {
    /// Build from a code and an already-readable message; `retryable` starts at
    /// the code's default (network/rate-limited are retryable).
    #[must_use]
    pub fn new(code: MailErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retryable: code.default_retryable(),
        }
    }

    /// Override the default retryability (e.g. a network error that is
    /// definitively permanent).
    #[must_use]
    pub fn with_retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    /// The classified failure kind.
    #[must_use]
    pub fn code(&self) -> MailErrorCode {
        self.code
    }

    /// The readable, already-redacted message.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Whether a retry may plausibly succeed.
    #[must_use]
    pub fn retryable(&self) -> bool {
        self.retryable
    }

    /// Credentials rejected or missing a scope.
    #[must_use]
    pub fn auth(message: impl Into<String>) -> Self {
        Self::new(MailErrorCode::Auth, message)
    }

    /// Transport-layer failure (DNS, connect, reset, timeout).
    #[must_use]
    pub fn network(message: impl Into<String>) -> Self {
        Self::new(MailErrorCode::Network, message)
    }

    /// The server answered, but the content violates the protocol.
    #[must_use]
    pub fn protocol(message: impl Into<String>) -> Self {
        Self::new(MailErrorCode::Protocol, message)
    }

    /// This build has no adapter for the protocol.
    #[must_use]
    pub fn not_supported(provider: impl fmt::Display) -> Self {
        Self::new(
            MailErrorCode::NotSupported,
            format!("当前版本没有「{provider}」适配器"),
        )
    }

    /// Required configuration is missing; only names the missing field, never
    /// echoes its value.
    #[must_use]
    pub fn not_configured(channel: impl fmt::Display, detail: impl fmt::Display) -> Self {
        Self::new(
            MailErrorCode::NotConfigured,
            format!("「{channel}」缺少必要配置：{detail}"),
        )
    }

    /// The protocol exists, but this server/account does not offer the operation.
    #[must_use]
    pub fn unsupported(operation: impl fmt::Display, detail: impl fmt::Display) -> Self {
        Self::new(
            MailErrorCode::Unsupported,
            format!("{operation} 不被当前服务器支持：{detail}"),
        )
    }

    /// Provider throttling.
    #[must_use]
    pub fn rate_limited(message: impl Into<String>) -> Self {
        Self::new(MailErrorCode::RateLimited, message)
    }

    /// A timed-out operation; always retryable.
    #[must_use]
    pub fn timeout(operation: &str, host: Option<&str>) -> Self {
        Self::new(
            MailErrorCode::Network,
            readable(TIMEOUT_HINT, Some(operation), host, ""),
        )
    }

    /// Caller-driven cancellation: not a vendor error, never retryable.
    #[must_use]
    pub fn cancelled(operation: &str) -> Self {
        Self::new(MailErrorCode::Network, format!("{operation} 已取消")).with_retryable(false)
    }

    /// Map an [`io::Error`] onto a typed failure.
    ///
    /// Timeouts and connection failures become retryable `network`; everything
    /// else is treated as a `protocol` failure the caller must report.
    #[must_use]
    pub fn io(operation: &str, host: Option<&str>, error: &io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => Self::timeout(operation, host),
            io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::NotConnected
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkUnreachable => Self::new(
                MailErrorCode::Network,
                readable(
                    "连接邮件服务器失败",
                    Some(operation),
                    host,
                    &error.to_string(),
                ),
            )
            .with_retryable(true),
            _ => Self::new(MailErrorCode::Protocol, error.to_string()),
        }
    }

    /// Map an HTTP status plus vendor body onto a typed failure.
    ///
    /// 401/403 → `auth`; 429 → `rate_limited`; 408/5xx → retryable `network`;
    /// anything else → `protocol`. `vendor_text` is redacted before it is
    /// appended, so a token echoed by the provider cannot reach a log.
    #[must_use]
    pub fn http_status(
        status: u16,
        operation: &str,
        host: Option<&str>,
        vendor_text: &str,
        secrets: &[&str],
    ) -> Self {
        let code = match status {
            401 | 403 => MailErrorCode::Auth,
            429 => MailErrorCode::RateLimited,
            408 | 500..=599 => MailErrorCode::Network,
            _ => MailErrorCode::Protocol,
        };
        let detail = redact(vendor_text.trim(), secrets);
        let detail = truncate(&detail, 512);
        let message = readable(
            code.hint(),
            Some(operation),
            host,
            &format!("HTTP {status}：{detail}"),
        );
        Self::new(code, message)
    }
}

impl fmt::Display for MailError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for MailError {}

/// Replace every non-empty secret with [`REDACTED_PLACEHOLDER`].
///
/// Even a one-character secret is replaced: a short password is still a
/// credential, and ugly text is cheaper than a leaked password. An empty
/// secret is skipped because it would shatter the whole message.
#[must_use]
pub fn redact(text: &str, secrets: &[&str]) -> String {
    let mut safe = text.to_owned();
    for secret in secrets {
        if secret.is_empty() {
            continue;
        }
        safe = safe.replace(secret, REDACTED_PLACEHOLDER);
    }
    safe
}

/// Compose `【operation】hint（host）：detail`, omitting the empty parts.
fn readable(hint: &str, operation: Option<&str>, host: Option<&str>, detail: &str) -> String {
    let mut message = String::new();
    if let Some(operation) = operation.filter(|value| !value.is_empty()) {
        message.push('【');
        message.push_str(operation);
        message.push('】');
    }
    message.push_str(hint);
    if let Some(host) = host.filter(|value| !value.is_empty()) {
        message.push('（');
        message.push_str(host);
        message.push('）');
    }
    let detail = detail.trim();
    if !detail.is_empty() {
        message.push('：');
        message.push_str(detail);
    }
    message
}

/// Cap a vendor body so a wall of HTML cannot bloat a log line.
fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut capped: String = text.chars().take(max_chars).collect();
    capped.push('…');
    capped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_retryability_follows_the_code() {
        assert!(!MailError::new(MailErrorCode::Auth, "x").retryable());
        assert!(!MailError::new(MailErrorCode::Protocol, "x").retryable());
        assert!(!MailError::new(MailErrorCode::NotConfigured, "x").retryable());
        assert!(MailError::new(MailErrorCode::Network, "x").retryable());
        assert!(MailError::new(MailErrorCode::RateLimited, "x").retryable());
        assert!(
            !MailError::new(MailErrorCode::Network, "x")
                .with_retryable(false)
                .retryable()
        );
    }

    #[test]
    fn code_spellings_match_the_wire_contract() {
        assert_eq!(MailErrorCode::Auth.as_str(), "auth");
        assert_eq!(MailErrorCode::Network.as_str(), "network");
        assert_eq!(MailErrorCode::Protocol.as_str(), "protocol");
        assert_eq!(MailErrorCode::NotSupported.as_str(), "not_supported");
        assert_eq!(MailErrorCode::NotConfigured.as_str(), "not_configured");
        assert_eq!(MailErrorCode::Unsupported.as_str(), "unsupported");
        assert_eq!(MailErrorCode::RateLimited.as_str(), "rate_limited");
    }

    #[test]
    fn redact_removes_every_occurrence_and_skips_empty_secrets() {
        let text = "login failed for hunter2 with hunter2 again";
        assert_eq!(
            redact(text, &["hunter2", ""]),
            format!("login failed for {REDACTED_PLACEHOLDER} with {REDACTED_PLACEHOLDER} again")
        );
        assert_eq!(redact(text, &["missing"]), text);
        assert_eq!(redact("", &["secret"]), "");
    }

    #[test]
    fn redact_handles_short_secrets() {
        let text = "pin 1 rejected";
        assert_eq!(
            redact(text, &["1"]),
            format!("pin {REDACTED_PLACEHOLDER} rejected")
        );
    }

    #[test]
    fn http_status_classifies_and_redacts() {
        let secret = "tok-123";
        let auth = MailError::http_status(
            401,
            "Graph",
            Some("graph.microsoft.com"),
            "bad token tok-123",
            &[secret],
        );
        assert_eq!(auth.code(), MailErrorCode::Auth);
        assert!(!auth.retryable());
        assert!(!auth.message().contains(secret));
        assert!(auth.message().contains(REDACTED_PLACEHOLDER));
        assert!(auth.message().contains("graph.microsoft.com"));

        let limited = MailError::http_status(429, "SMTP", None, "slow down", &[]);
        assert_eq!(limited.code(), MailErrorCode::RateLimited);
        assert!(limited.retryable());

        let server = MailError::http_status(503, "EWS", Some("mail.corp"), "unavailable", &[]);
        assert_eq!(server.code(), MailErrorCode::Network);
        assert!(server.retryable());

        let timeout = MailError::http_status(408, "IMAP", None, "", &[]);
        assert_eq!(timeout.code(), MailErrorCode::Network);

        let bad = MailError::http_status(400, "IMAP", None, "bad request", &[]);
        assert_eq!(bad.code(), MailErrorCode::Protocol);
        assert!(!bad.retryable());
    }

    #[test]
    fn io_errors_are_classified() {
        let timeout = MailError::io(
            "IMAP 连接",
            Some("imap.example.com"),
            &io::Error::new(io::ErrorKind::TimedOut, "timed out"),
        );
        assert_eq!(timeout.code(), MailErrorCode::Network);
        assert!(timeout.retryable());
        assert!(timeout.message().contains("超时"));
        assert!(timeout.message().contains("IMAP 连接"));

        let refused = MailError::io(
            "SMTP 连接",
            None,
            &io::Error::new(io::ErrorKind::ConnectionRefused, "refused"),
        );
        assert_eq!(refused.code(), MailErrorCode::Network);
        assert!(refused.retryable());

        let other = MailError::io(
            "解析",
            None,
            &io::Error::new(io::ErrorKind::InvalidData, "bad"),
        );
        assert_eq!(other.code(), MailErrorCode::Protocol);
    }

    #[test]
    fn named_constructors_have_stable_prefixes() {
        let missing = MailError::not_configured("ews", "缺少 ewsUrl");
        assert_eq!(missing.code(), MailErrorCode::NotConfigured);
        assert!(missing.message().starts_with("「ews」缺少必要配置："));
        assert!(!missing.retryable());

        let unsupported = MailError::unsupported("搜索", "POP3 没有服务器搜索");
        assert_eq!(unsupported.code(), MailErrorCode::Unsupported);
        assert!(
            unsupported
                .message()
                .starts_with("搜索 不被当前服务器支持：")
        );

        let no_adapter = MailError::not_supported("nntp");
        assert_eq!(no_adapter.code(), MailErrorCode::NotSupported);
        assert!(no_adapter.message().contains("nntp"));

        let cancelled = MailError::cancelled("同步");
        assert_eq!(cancelled.code(), MailErrorCode::Network);
        assert!(!cancelled.retryable());
        assert_eq!(cancelled.message(), "同步 已取消");
    }

    #[test]
    fn display_is_the_message() {
        let error = MailError::protocol("boom");
        assert_eq!(error.to_string(), "boom");
    }
}
