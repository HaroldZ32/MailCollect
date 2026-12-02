//! Typed API errors, the frozen JSON envelope and the JSON body extractor.
//!
//! Every failure leaves the server as `{ "error": { "code", "message" } }` with
//! the status the contract assigns to the code (API contract §1.4). The message
//! is Chinese, human readable and never carries SQL, stack traces or secrets;
//! the detailed cause is logged locally instead.

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{FromRequest, Request};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use mc_mail::errors::{MailError, MailErrorCode};
use mc_shared::error::{ApiErrorBody, ApiErrorCode};
use mc_store::db::StoreError;
use serde::de::DeserializeOwned;

/// One failure response: the frozen envelope plus the status it is served with.
#[derive(Debug, Clone)]
pub struct ApiError {
    status: StatusCode,
    body: ApiErrorBody,
}

// Accessors and the 409 override are part of the route-layer API the feature
// lanes consume; until those lanes land only the unit tests exercise them.
#[allow(dead_code)]
impl ApiError {
    /// Builds an error with the status its code maps to by default.
    pub fn new(code: ApiErrorCode, message: impl Into<String>) -> Self {
        Self {
            status: status_for(code),
            body: ApiErrorBody::new(code, message),
        }
    }

    /// Overrides the status where the contract picks a second one (e.g.
    /// `invalid_input` with 409 for a conflict).
    #[must_use]
    pub fn with_status(mut self, status: StatusCode) -> Self {
        self.status = status;
        self
    }

    /// The frozen response body.
    #[must_use]
    pub fn body(&self) -> &ApiErrorBody {
        &self.body
    }

    /// HTTP status this error is served with.
    #[must_use]
    pub fn status(&self) -> StatusCode {
        self.status
    }

    /// Machine-readable code.
    #[must_use]
    pub fn code(&self) -> ApiErrorCode {
        self.body.code()
    }

    /// Human-readable Chinese message.
    #[must_use]
    pub fn message(&self) -> &str {
        self.body.message()
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(self.body)).into_response()
    }
}

impl From<ApiErrorBody> for ApiError {
    fn from(body: ApiErrorBody) -> Self {
        Self {
            status: status_for(body.code()),
            body,
        }
    }
}

impl From<StoreError> for ApiError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::Data(detail) => {
                tracing::warn!(detail = %detail, "rejected store input");
                Self::new(ApiErrorCode::InvalidInput, "请求数据不合法")
            }
            StoreError::NotFound(detail) => {
                tracing::info!(detail = %detail, "store lookup missed");
                Self::new(ApiErrorCode::NotFound, "资源不存在")
            }
            StoreError::Conflict(detail) => {
                tracing::info!(detail = %detail, "store conflict");
                Self::new(ApiErrorCode::InvalidInput, "数据冲突，请刷新后重试")
                    .with_status(StatusCode::CONFLICT)
            }
            other => {
                // Never echo driver text: it may contain SQL statements.
                tracing::error!(error = %other, "store failure");
                Self::new(ApiErrorCode::Internal, "服务端内部错误")
            }
        }
    }
}

impl From<MailError> for ApiError {
    fn from(error: MailError) -> Self {
        match error.code() {
            MailErrorCode::Auth => Self::new(ApiErrorCode::Unauthorized, error.message()),
            MailErrorCode::Network | MailErrorCode::Protocol | MailErrorCode::RateLimited => {
                Self::new(ApiErrorCode::UpstreamError, error.message())
            }
            MailErrorCode::NotSupported
            | MailErrorCode::NotConfigured
            | MailErrorCode::Unsupported => Self::new(ApiErrorCode::InvalidInput, error.message()),
        }
    }
}

impl From<JsonRejection> for ApiError {
    fn from(rejection: JsonRejection) -> Self {
        tracing::debug!(error = %rejection, "rejected JSON body");
        Self::new(ApiErrorCode::InvalidInput, "请求体不合法")
    }
}

fn status_for(code: ApiErrorCode) -> StatusCode {
    match code {
        ApiErrorCode::Unauthorized => StatusCode::UNAUTHORIZED,
        ApiErrorCode::NotFound => StatusCode::NOT_FOUND,
        ApiErrorCode::InvalidInput => StatusCode::BAD_REQUEST,
        ApiErrorCode::UpstreamError => StatusCode::BAD_GATEWAY,
        ApiErrorCode::Internal => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// Fallback for unknown paths and unsupported methods: always a JSON 404
/// envelope, never HTML or an empty 405 (API contract §1.4).
pub async fn not_found() -> ApiError {
    ApiError::new(ApiErrorCode::NotFound, "接口不存在")
}

/// `Json<T>` extractor whose rejection is the frozen error envelope.
pub struct ApiJson<T>(pub T);

impl<S, T> FromRequest<S> for ApiJson<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        let Json(value) = Json::<T>::from_request(request, state)
            .await
            .map_err(ApiError::from)?;
        Ok(Self(value))
    }
}

#[cfg(test)]
mod tests {
    use mc_mail::errors::MailError;
    use mc_shared::error::ApiErrorCode;
    use mc_store::db::StoreError;

    use super::{ApiError, status_for};

    #[test]
    fn every_code_maps_to_its_contract_status() {
        assert_eq!(status_for(ApiErrorCode::Unauthorized).as_u16(), 401);
        assert_eq!(status_for(ApiErrorCode::NotFound).as_u16(), 404);
        assert_eq!(status_for(ApiErrorCode::InvalidInput).as_u16(), 400);
        assert_eq!(status_for(ApiErrorCode::UpstreamError).as_u16(), 502);
        assert_eq!(status_for(ApiErrorCode::Internal).as_u16(), 500);
    }

    #[test]
    fn store_errors_map_without_leaking_driver_text() {
        let invalid = ApiError::from(StoreError::Data("no such column".to_owned()));
        assert_eq!(
            (invalid.status().as_u16(), invalid.code()),
            (400, ApiErrorCode::InvalidInput)
        );
        assert!(!invalid.message().contains("no such column"));

        assert_eq!(
            ApiError::from(StoreError::NotFound("row".to_owned()))
                .status()
                .as_u16(),
            404
        );
        assert_eq!(
            ApiError::from(StoreError::Conflict("dup".to_owned()))
                .status()
                .as_u16(),
            409
        );
        assert_eq!(
            ApiError::from(StoreError::Io(std::io::Error::other("disk")))
                .status()
                .as_u16(),
            500
        );
    }

    #[test]
    fn mail_auth_failures_are_401_and_transport_failures_are_502() {
        let auth = ApiError::from(MailError::auth("密码错误"));
        assert_eq!(
            (auth.status().as_u16(), auth.code()),
            (401, ApiErrorCode::Unauthorized)
        );

        let network = ApiError::from(MailError::network("连接超时"));
        assert_eq!(
            (network.status().as_u16(), network.code()),
            (502, ApiErrorCode::UpstreamError)
        );
    }

    #[test]
    fn the_envelope_is_exactly_the_frozen_shape() {
        let error = ApiError::new(ApiErrorCode::InvalidInput, "姓名必填");
        assert_eq!(
            serde_json::to_value(error.body()).expect("serializes"),
            serde_json::json!({
                "error": { "code": "invalid_input", "message": "姓名必填" }
            })
        );
    }
}
