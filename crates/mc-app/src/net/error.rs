//! Typed transport errors, their retry classification and their UI text.
//!
//! Every failure the server can produce is already classified by the frozen
//! envelope (`{error:{code,message}}`, contract §1.4); this module turns a
//! status plus that body into one variant so the UI never string-matches a
//! message. Fields that can quote a URL are passed through [`redact`] first:
//! the token must not reach a log line or a toast (§1.6).

use mc_shared::error::ApiErrorCode;

/// Everything that can go wrong between the iced client and the local server.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NetError {
    /// No bearer token was configured (neither environment nor CLI).
    #[error("缺少本地 API 访问令牌")]
    MissingToken,
    /// The server rejected the token; the UI must ask for a restart, not retry.
    #[error("访问令牌被拒绝：{message}")]
    Unauthorized {
        /// Secret-free explanation from the error envelope.
        message: String,
    },
    /// A non-2xx response that is not an authentication failure.
    #[error("服务端返回 HTTP {status}：{message}")]
    Api {
        /// HTTP status code.
        status: u16,
        /// Envelope code when the body was a valid `{error:{code,message}}`.
        code: Option<ApiErrorCode>,
        /// Secret-free explanation from the error envelope.
        message: String,
    },
    /// The request never completed: connect failure, timeout, cancelled stream.
    #[error("无法连接本地服务：{message}")]
    Transport {
        /// Redacted detail.
        message: String,
    },
    /// The response body did not match the frozen wire contract.
    #[error("响应格式不符合契约：{message}")]
    Decode {
        /// Redacted detail.
        message: String,
    },
    /// The client configuration cannot be used (bad URL, missing address file).
    #[error("客户端配置无效：{message}")]
    Config {
        /// Redacted detail.
        message: String,
    },
}

impl NetError {
    /// The HTTP status this error came from, when there was a response.
    #[must_use]
    pub const fn status(&self) -> Option<u16> {
        match self {
            Self::Unauthorized { .. } => Some(401),
            Self::Api { status, .. } => Some(*status),
            Self::MissingToken
            | Self::Transport { .. }
            | Self::Decode { .. }
            | Self::Config { .. } => None,
        }
    }

    /// The envelope code, when the body carried one.
    #[must_use]
    pub const fn code(&self) -> Option<ApiErrorCode> {
        match self {
            Self::Unauthorized { .. } => Some(ApiErrorCode::Unauthorized),
            Self::Api { code, .. } => *code,
            Self::MissingToken
            | Self::Transport { .. }
            | Self::Decode { .. }
            | Self::Config { .. } => None,
        }
    }

    /// Whether the failure means "the token is wrong", which stops reconnects.
    #[must_use]
    pub const fn is_auth(&self) -> bool {
        matches!(self, Self::MissingToken | Self::Unauthorized { .. })
    }

    /// Whether a later attempt could succeed.
    ///
    /// Contract §9.4: reconnect on transport failure; never loop on a rejected
    /// token. Client errors (400/404/409) are bugs in the request, and a retry
    /// would only repeat them; 408 and 429 are the transient exceptions.
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        match self {
            Self::Transport { .. } | Self::Decode { .. } => true,
            Self::Api { status, .. } => *status >= 500 || *status == 408 || *status == 429,
            Self::MissingToken | Self::Unauthorized { .. } | Self::Config { .. } => false,
        }
    }

    /// One-line message safe to show in a toast or status bar.
    #[must_use]
    pub fn user_message(&self) -> &str {
        match self {
            Self::MissingToken => "缺少本地 API 访问令牌",
            Self::Unauthorized { message }
            | Self::Api { message, .. }
            | Self::Transport { message }
            | Self::Decode { message }
            | Self::Config { message } => message,
        }
    }

    /// Wraps a transport failure with a redacted detail line.
    #[must_use]
    pub fn transport(error: &reqwest::Error) -> Self {
        Self::Transport {
            message: redact(&error.to_string()),
        }
    }

    /// Wraps a body-decoding failure with a redacted detail line.
    #[must_use]
    pub fn decode(error: impl std::fmt::Display) -> Self {
        Self::Decode {
            message: redact(&error.to_string()),
        }
    }
}

/// Removes `token=` query values and `Bearer` credentials from a message.
///
/// Defence in depth: this client never puts the token in a URL, but a server
/// error may quote a request line, and §1.6 forbids secrets in any UI surface.
#[must_use]
pub fn redact(message: &str) -> String {
    let after_query = redact_after(message, "token=", "&\"' )\n");
    redact_after(&after_query, "Bearer ", " \n")
}

/// Replaces the run of characters after `prefix` up to the next terminator.
fn redact_after(message: &str, prefix: &str, terminators: &str) -> String {
    let mut result = String::with_capacity(message.len());
    let mut rest = message;
    while let Some(index) = rest.find(prefix) {
        let (head, tail) = rest.split_at(index + prefix.len());
        result.push_str(head);
        result.push_str("***");
        let value_len = tail
            .find(|character: char| terminators.contains(character))
            .unwrap_or(tail.len());
        rest = &tail[value_len..];
    }
    result.push_str(rest);
    result
}

#[cfg(test)]
mod tests {
    use super::{NetError, redact};
    use mc_shared::error::ApiErrorCode;

    #[test]
    fn unauthorized_is_terminal_and_never_retried() {
        let error = NetError::Unauthorized {
            message: "缺少或错误的访问令牌".to_owned(),
        };
        assert!(error.is_auth());
        assert!(!error.is_retryable());
        assert_eq!(error.status(), Some(401));
        assert_eq!(error.code(), Some(ApiErrorCode::Unauthorized));
    }

    #[test]
    fn server_failures_retry_but_client_errors_do_not() {
        let upstream = NetError::Api {
            status: 502,
            code: Some(ApiErrorCode::UpstreamError),
            message: "邮件服务器不可用".to_owned(),
        };
        assert!(upstream.is_retryable());
        assert!(!upstream.is_auth());

        let invalid = NetError::Api {
            status: 400,
            code: Some(ApiErrorCode::InvalidInput),
            message: "字段非法".to_owned(),
        };
        assert!(!invalid.is_retryable());
    }

    #[test]
    fn transport_and_decode_failures_are_retryable() {
        assert!(
            NetError::Transport {
                message: "connection refused".to_owned(),
            }
            .is_retryable()
        );
        assert!(
            NetError::Decode {
                message: "unexpected token".to_owned(),
            }
            .is_retryable()
        );
        assert!(NetError::MissingToken.is_auth());
        assert!(!NetError::MissingToken.is_retryable());
    }

    #[test]
    fn redact_keeps_the_surrounding_request_line() {
        let message = "GET http://127.0.0.1:8787/api/events?token=s3cret&x=1 failed";
        assert_eq!(
            redact(message),
            "GET http://127.0.0.1:8787/api/events?token=***&x=1 failed"
        );
        assert_eq!(
            redact("Authorization: Bearer abc.def"),
            "Authorization: Bearer ***"
        );
    }

    #[test]
    fn redact_leaves_a_clean_message_untouched() {
        assert_eq!(redact("连接被拒绝"), "连接被拒绝");
    }
}
