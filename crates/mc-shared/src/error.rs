//! Shared error type and Result alias.
//!
//! The wire shape is frozen by `packages/shared/src/api.ts`:
//!
//! ```json
//! { "error": { "code": "invalid_input", "message": "..." } }
//! ```
//!
//! The HTTP status is deliberately **not** part of this type: the frozen
//! server maps the same code to more than one status (`invalid_input` is 400
//! normally and 409 for a uniqueness clash), so choosing the status stays the
//! route layer's job.

use serde::{Deserialize, Serialize};

/// Machine-readable error code — the closed set the client branches on.
///
/// Serialized exactly as `unauthorized`, `not_found`, `invalid_input`,
/// `upstream_error`, `internal`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiErrorCode {
    /// Missing or wrong `Authorization: Bearer <token>`; the only code the
    /// auth middleware produces.
    Unauthorized,
    /// The addressed entity (account, message, task, rule, …) does not exist.
    NotFound,
    /// The request body / query / rule tree is not acceptable.
    InvalidInput,
    /// A mail protocol or LLM upstream failed.
    UpstreamError,
    /// Unexpected server-side failure.
    Internal,
}

impl ApiErrorCode {
    /// The exact spelling used on the wire.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unauthorized => "unauthorized",
            Self::NotFound => "not_found",
            Self::InvalidInput => "invalid_input",
            Self::UpstreamError => "upstream_error",
            Self::Internal => "internal",
        }
    }
}

impl std::fmt::Display for ApiErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The inner object of [`ApiErrorBody`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
#[error("{code}: {message}")]
pub struct ApiError {
    /// Machine-readable code.
    pub code: ApiErrorCode,
    /// Human-readable message. Never contains credentials or secret material.
    pub message: String,
}

impl ApiError {
    /// Build one typed error.
    pub fn new(code: ApiErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// The exact JSON body returned by every failed request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiErrorBody {
    /// The nested error object (`{ "code", "message" }`).
    pub error: ApiError,
}

impl ApiErrorBody {
    /// Build the frozen error envelope.
    pub fn new(code: ApiErrorCode, message: impl Into<String>) -> Self {
        Self {
            error: ApiError::new(code, message),
        }
    }

    /// The machine-readable code of this error.
    pub fn code(&self) -> ApiErrorCode {
        self.error.code
    }

    /// The human-readable message of this error.
    pub fn message(&self) -> &str {
        &self.error.message
    }
}

impl std::fmt::Display for ApiErrorBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

impl std::error::Error for ApiErrorBody {}

/// `Result` alias for handlers that build the shared wire error.
pub type ApiResult<T> = std::result::Result<T, ApiErrorBody>;

#[cfg(test)]
mod tests {
    use super::{ApiErrorBody, ApiErrorCode};
    use serde_json::json;

    #[test]
    fn error_body_matches_the_frozen_wire_shape() {
        let body = ApiErrorBody::new(ApiErrorCode::InvalidInput, "标题必填");
        assert_eq!(
            serde_json::to_value(&body).expect("serializes"),
            json!({ "error": { "code": "invalid_input", "message": "标题必填" } })
        );
    }

    #[test]
    fn every_code_round_trips_through_its_wire_spelling() {
        let cases = [
            (ApiErrorCode::Unauthorized, "unauthorized"),
            (ApiErrorCode::NotFound, "not_found"),
            (ApiErrorCode::InvalidInput, "invalid_input"),
            (ApiErrorCode::UpstreamError, "upstream_error"),
            (ApiErrorCode::Internal, "internal"),
        ];
        for (code, wire) in cases {
            assert_eq!(serde_json::to_value(code).expect("serializes"), json!(wire));
            assert_eq!(
                serde_json::from_value::<ApiErrorCode>(json!(wire)).expect("deserializes"),
                code
            );
        }
    }

    #[test]
    fn an_unknown_code_is_rejected() {
        let parsed = serde_json::from_value::<ApiErrorCode>(json!("teapot"));
        assert!(parsed.is_err(), "unknown code must not deserialize");
    }
}
