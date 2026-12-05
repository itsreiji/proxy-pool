//! The API error type and its JSON envelope.
//!
//! Every error response is `{ "error": "<code>", "message": "<human text>" }`.
//! Messages never echo a credential, a request URL with its query, or a raw
//! provider error.

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use proxy_pool_core::api::ApiError as ApiErrorBody;

/// A handler error with a stable code and an HTTP status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    /// 400: the request or the resulting config is invalid.
    BadRequest(String),
    /// 401: no valid session.
    Unauthorized,
    /// 403: a valid session, but the action is refused (or a foreign origin).
    Forbidden(String),
    /// 404: the resource does not exist.
    NotFound(String),
    /// 409: the change conflicts with existing state.
    Conflict(String),
    /// 429: too many attempts; retry after the given seconds.
    RateLimited { retry_after_s: u64 },
    /// 500: a failure on our side.
    Internal(String),
}

impl ApiError {
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::BadRequest(message.into())
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::Forbidden(message.into())
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::NotFound(message.into())
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::Conflict(message.into())
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::Internal(message.into())
    }

    /// The HTTP status this error maps to.
    pub fn status(&self) -> u16 {
        self.status_code().as_u16()
    }

    fn status_code(&self) -> StatusCode {
        match self {
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::Conflict(_) => StatusCode::CONFLICT,
            Self::RateLimited { .. } => StatusCode::TOO_MANY_REQUESTS,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// The stable machine code carried in the envelope.
    fn code(&self) -> &'static str {
        match self {
            Self::BadRequest(_) => "bad_request",
            Self::Unauthorized => "unauthorized",
            Self::Forbidden(_) => "forbidden",
            Self::NotFound(_) => "not_found",
            Self::Conflict(_) => "conflict",
            Self::RateLimited { .. } => "rate_limited",
            Self::Internal(_) => "internal",
        }
    }

    /// The human message; errors with no detail get a generic one.
    fn message(&self) -> &str {
        match self {
            Self::BadRequest(message)
            | Self::Forbidden(message)
            | Self::NotFound(message)
            | Self::Conflict(message)
            | Self::Internal(message) => message,
            Self::Unauthorized => "authentication required",
            Self::RateLimited { .. } => "too many attempts; retry later",
        }
    }
}

impl From<proxy_pool_core::error::Error> for ApiError {
    fn from(error: proxy_pool_core::error::Error) -> Self {
        match error {
            proxy_pool_core::error::Error::Invalid(message) => Self::BadRequest(message),
            proxy_pool_core::error::Error::UnsupportedSchema { found, expected } => {
                Self::BadRequest(format!(
                    "unsupported config schema {found} (expected {expected})"
                ))
            }
            // Never forward a TOML or I/O display: it can quote source lines
            // or paths. The caller logs the details where that is safe.
            _ => Self::Internal("configuration error".into()),
        }
    }
}

impl From<std::io::Error> for ApiError {
    fn from(error: std::io::Error) -> Self {
        Self::Internal(format!("i/o error: {error}"))
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = (
            self.status_code(),
            Json(ApiErrorBody {
                error: self.code().into(),
                message: self.message().into(),
            }),
        )
            .into_response();
        if let Self::RateLimited { retry_after_s } = self
            && let Ok(value) = retry_after_s.to_string().parse()
        {
            response
                .headers_mut()
                .insert(axum::http::header::RETRY_AFTER, value);
        }
        response
    }
}

#[cfg(test)]
mod tests {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, header},
        response::IntoResponse,
    };
    use tower::ServiceExt;

    use super::ApiError;

    async fn envelope(error: ApiError) -> (u16, String, serde_json::Value, Option<String>) {
        let response = error.into_response();
        let status = response.status().as_u16();
        let content_type = response.headers()[header::CONTENT_TYPE]
            .to_str()
            .expect("an ASCII content type")
            .to_string();
        let retry_after = response
            .headers()
            .get(header::RETRY_AFTER)
            .map(|value| value.to_str().expect("ASCII").to_string());
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("a body");
        let value: serde_json::Value = serde_json::from_slice(&body).expect("JSON");
        (status, content_type, value, retry_after)
    }

    #[tokio::test]
    async fn every_variant_maps_to_its_status_and_envelope() {
        let cases = [
            (ApiError::bad_request("bad"), 400, "bad_request"),
            (ApiError::Unauthorized, 401, "unauthorized"),
            (ApiError::forbidden("no"), 403, "forbidden"),
            (ApiError::not_found("missing"), 404, "not_found"),
            (ApiError::conflict("in use"), 409, "conflict"),
            (
                ApiError::RateLimited { retry_after_s: 9 },
                429,
                "rate_limited",
            ),
            (ApiError::internal("boom"), 500, "internal"),
        ];
        for (error, status, code) in cases {
            let expected = error.status();
            let (actual, content_type, value, retry_after) = envelope(error).await;
            assert_eq!(actual, status);
            assert_eq!(expected, status);
            assert_eq!(content_type, "application/json");
            assert_eq!(value["error"], code);
            assert!(
                value["message"].as_str().is_some_and(|m| !m.is_empty()),
                "the envelope carries a human message"
            );
            if status == 429 {
                assert_eq!(retry_after.as_deref(), Some("9"), "Retry-After is set");
            } else {
                assert_eq!(retry_after, None);
            }
        }
    }

    #[tokio::test]
    async fn invalid_config_errors_are_400() {
        let error = ApiError::from(proxy_pool_core::error::Error::Invalid(
            "web username is empty".into(),
        ));
        let (status, _, value, _) = envelope(error).await;
        assert_eq!(status, 400);
        assert_eq!(value["message"], "web username is empty");
    }

    #[tokio::test]
    async fn io_errors_are_500() {
        let error = ApiError::from(std::io::Error::other("disk full"));
        assert_eq!(error.status(), 500);
    }

    #[tokio::test]
    async fn an_api_error_is_a_valid_response_in_a_router() {
        let router = axum::Router::new().route(
            "/boom",
            axum::routing::get(|| async { ApiError::conflict("already there") }),
        );
        let response = router
            .oneshot(
                Request::builder()
                    .uri("/boom")
                    .body(Body::empty())
                    .expect("a request"),
            )
            .await
            .expect("the router answers");
        assert_eq!(response.status(), 409);
    }
}
