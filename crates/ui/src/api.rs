//! The HTTP client used by the console.
//!
//! Every call goes through one place so the base URL, cookies and error
//! handling stay consistent. Request bodies are never logged: a failed call
//! reports the method, path and status only.

use std::fmt;

use gloo_net::http::{Request, RequestBuilder};
use proxy_pool_core::api::{ApiError as ApiErrorBody, LoginRequest, SessionInfo};
use serde::{Serialize, de::DeserializeOwned};
use web_sys::RequestCredentials;

/// The path prefix every API call shares.
const API_PREFIX: &str = "/api";

/// The HTTP verbs the console uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpMethod {
    Get,
    Post,
    Patch,
    Put,
    Delete,
}

impl HttpMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Patch => "PATCH",
            Self::Put => "PUT",
            Self::Delete => "DELETE",
        }
    }

    fn builder(self, url: &str) -> RequestBuilder {
        match self {
            Self::Get => Request::get(url),
            Self::Post => Request::post(url),
            Self::Patch => Request::patch(url),
            Self::Put => Request::put(url),
            Self::Delete => Request::delete(url),
        }
    }
}

/// What a failed call reports about the request it made.
///
/// The body is deliberately absent: it can carry a password or a token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestContext {
    pub method: HttpMethod,
    /// The full path, including the `/api` prefix.
    pub path: String,
}

impl RequestContext {
    pub fn new(method: HttpMethod, path: impl Into<String>) -> Self {
        Self {
            method,
            path: path.into(),
        }
    }

    /// A context for an API path such as `/login`.
    pub fn api(method: HttpMethod, path: &str) -> Self {
        Self::new(method, format!("{API_PREFIX}{path}"))
    }
}

impl fmt::Display for RequestContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.method.as_str(), self.path)
    }
}

/// A request body on its way to the server.
///
/// Its [`fmt::Debug`] output reports the size only, so a stray log line can
/// never print a password or a token. The API never logs the body itself.
pub struct RequestBody(String);

impl RequestBody {
    /// Serializes a value for a JSON request.
    pub fn json<T: Serialize + ?Sized>(value: &T) -> Result<Self, serde_json::Error> {
        serde_json::to_string(value).map(Self)
    }

    /// The serialized body, for the request only.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for RequestBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<{} byte body>", self.0.len())
    }
}

/// A failed API call, with the parsed `{error, message}` envelope when the
/// server sent one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiError {
    pub context: RequestContext,
    /// The HTTP status, absent when the request never reached the server.
    pub status: Option<u16>,
    /// The stable machine code, or `unexpected_response` / `network` /
    /// `invalid_response` when the server gave none.
    pub code: String,
    /// Human text with what failed and what to do next. Never a credential.
    pub message: String,
}

impl ApiError {
    /// Parses the error envelope out of a failed response body.
    ///
    /// The raw body is never echoed: it may carry a credential. A body that
    /// is not the envelope gets a generic message with the status.
    pub fn from_response(context: RequestContext, status: u16, body: &str) -> Self {
        match serde_json::from_str::<ApiErrorBody>(body) {
            Ok(envelope) => Self {
                context,
                status: Some(status),
                code: envelope.error,
                message: envelope.message,
            },
            Err(_) => Self {
                context,
                status: Some(status),
                code: "unexpected_response".into(),
                message: format!("The server answered HTTP {status} without an error message."),
            },
        }
    }

    /// A request that could not be sent or read.
    pub fn network(context: RequestContext, detail: &str) -> Self {
        Self {
            context,
            status: None,
            code: "network".into(),
            message: format!("Could not reach the server: {detail}"),
        }
    }

    /// A successful status with a body the console cannot read.
    pub fn invalid_response(context: RequestContext, status: u16) -> Self {
        Self {
            context,
            status: Some(status),
            code: "invalid_response".into(),
            message: "The server answered with a response the console could not read.".into(),
        }
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.context)?;
        if let Some(status) = self.status {
            write!(f, " (HTTP {status})")?;
        }
        write!(f, ": {}", self.message)
    }
}

/// The JSON API client.
///
/// `base` is the origin the console is served from; the default is the
/// current origin, which is where the axum server mounts `/api`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApiClient {
    pub base: String,
}

impl ApiClient {
    pub fn new(base: impl Into<String>) -> Self {
        Self { base: base.into() }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{API_PREFIX}{path}", self.base.trim_end_matches('/'))
    }

    /// `POST /api/login`: the server sets the session cookie.
    pub async fn login(&self, request: &LoginRequest) -> Result<SessionInfo, ApiError> {
        self.post("/login", request).await
    }

    /// `POST /api/logout`: the server clears the session cookie.
    pub async fn logout(&self) -> Result<(), ApiError> {
        let _: serde_json::Value = self.post("/logout", &serde_json::json!({})).await?;
        Ok(())
    }

    /// `GET /api/session`: the current user and expiry.
    pub async fn session(&self) -> Result<SessionInfo, ApiError> {
        self.get("/session").await
    }

    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, ApiError> {
        self.send(HttpMethod::Get, path, None).await
    }

    pub async fn post<T: DeserializeOwned, B: Serialize + ?Sized>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, ApiError> {
        let context = RequestContext::api(HttpMethod::Post, path);
        let body = RequestBody::json(body).map_err(|_| ApiError::invalid_body(context))?;
        self.send(HttpMethod::Post, path, Some(&body)).await
    }

    pub async fn patch<T: DeserializeOwned, B: Serialize + ?Sized>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, ApiError> {
        let context = RequestContext::api(HttpMethod::Patch, path);
        let body = RequestBody::json(body).map_err(|_| ApiError::invalid_body(context))?;
        self.send(HttpMethod::Patch, path, Some(&body)).await
    }

    pub async fn put<T: DeserializeOwned, B: Serialize + ?Sized>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, ApiError> {
        let context = RequestContext::api(HttpMethod::Put, path);
        let body = RequestBody::json(body).map_err(|_| ApiError::invalid_body(context))?;
        self.send(HttpMethod::Put, path, Some(&body)).await
    }

    pub async fn delete<T: DeserializeOwned>(&self, path: &str) -> Result<T, ApiError> {
        self.send(HttpMethod::Delete, path, None).await
    }

    /// `GET /api/export`: the config as TOML text.
    ///
    /// Secrets are requested only when `include_secrets` is true, and the
    /// server also requires the `X-Export-Secrets: confirm` header. Both are
    /// built by [`export_request`] so the query and the header can never
    /// diverge. Callers warn the operator before asking: see the settings
    /// page's export flow.
    pub async fn export(&self, include_secrets: bool) -> Result<String, ApiError> {
        let (path, headers) = export_request(include_secrets);
        self.get_text(path, headers).await
    }

    /// `GET` a path whose response is plain text (the config export is TOML),
    /// with optional request headers.
    pub async fn get_text(&self, path: &str, headers: &[(&str, &str)]) -> Result<String, ApiError> {
        self.send_raw(HttpMethod::Get, path, None, headers)
            .await
            .map(|(_, text)| text)
    }

    /// `POST` a raw text body and parse the JSON response.
    ///
    /// Used by the config import, whose body is TOML, not JSON.
    pub async fn post_text<T: DeserializeOwned>(
        &self,
        path: &str,
        body: &str,
        content_type: &str,
    ) -> Result<T, ApiError> {
        let (status, text) = self
            .send_raw(HttpMethod::Post, path, Some((content_type, body)), &[])
            .await?;
        serde_json::from_str(&text).map_err(|_| {
            ApiError::invalid_response(RequestContext::api(HttpMethod::Post, path), status)
        })
    }

    async fn send<T: DeserializeOwned>(
        &self,
        method: HttpMethod,
        path: &str,
        body: Option<&RequestBody>,
    ) -> Result<T, ApiError> {
        let (status, text) = self
            .send_raw(
                method,
                path,
                body.map(|body| ("application/json", body.as_str())),
                &[],
            )
            .await?;
        serde_json::from_str(&text)
            .map_err(|_| ApiError::invalid_response(RequestContext::api(method, path), status))
    }

    /// Sends one request and returns the status and body text of a success.
    ///
    /// A failure is turned into [`ApiError`] here, so no caller sees a raw
    /// response body that could carry a credential.
    async fn send_raw(
        &self,
        method: HttpMethod,
        path: &str,
        body: Option<(&str, &str)>,
        headers: &[(&str, &str)],
    ) -> Result<(u16, String), ApiError> {
        let context = RequestContext::api(method, path);
        let mut builder = method
            .builder(&self.url(path))
            .credentials(RequestCredentials::Include);
        for (name, value) in headers {
            builder = builder.header(name, value);
        }
        let request = match body {
            Some((content_type, body)) => builder
                .header("Content-Type", content_type)
                .body(body)
                .map_err(|_| ApiError::invalid_body(context.clone()))?,
            None => builder
                .build()
                .map_err(|_| ApiError::invalid_body(context.clone()))?,
        };
        let response = request
            .send()
            .await
            .map_err(|error| ApiError::network(context.clone(), &error.to_string()))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|error| ApiError::network(context.clone(), &error.to_string()))?;
        if (200..300).contains(&status) {
            Ok((status, text))
        } else {
            Err(ApiError::from_response(context, status, &text))
        }
    }
}

impl ApiError {
    /// A request body that could not be serialized or built.
    fn invalid_body(context: RequestContext) -> Self {
        Self {
            context,
            status: None,
            code: "invalid_request".into(),
            message: "The console could not build the request.".into(),
        }
    }
}

/// The path and headers of one export request.
///
/// Asking for secrets always carries the confirmation header the server
/// requires, and a redacted export never carries either.
fn export_request(
    include_secrets: bool,
) -> (&'static str, &'static [(&'static str, &'static str)]) {
    if include_secrets {
        ("/export?secrets=true", &[("X-Export-Secrets", "confirm")])
    } else {
        ("/export", &[])
    }
}

#[cfg(test)]
mod tests {
    use proxy_pool_core::api::LoginRequest;

    use super::*;

    #[test]
    fn api_client_parses_the_error_envelope() {
        let context = RequestContext::api(HttpMethod::Post, "/login");
        let error = ApiError::from_response(
            context.clone(),
            401,
            r#"{"error":"unauthorized","message":"authentication required"}"#,
        );
        assert_eq!(error.status, Some(401));
        assert_eq!(error.code, "unauthorized");
        assert_eq!(error.message, "authentication required");
        assert_eq!(error.context, context);
        assert_eq!(
            error.to_string(),
            "POST /api/login (HTTP 401): authentication required"
        );

        // A body that is not the envelope still says what happened and never
        // echoes the raw body: it can carry a credential.
        let raw = "token=super-secret-value";
        let error = ApiError::from_response(context.clone(), 500, raw);
        assert_eq!(error.status, Some(500));
        assert_eq!(error.code, "unexpected_response");
        assert!(
            !error.to_string().contains("super-secret-value"),
            "the raw body is never echoed"
        );
        assert!(
            !format!("{error:?}").contains("super-secret-value"),
            "the raw body is never in the debug output either"
        );

        let incomplete = ApiError::from_response(context, 409, r#"{"error":"conflict"}"#);
        assert_eq!(incomplete.code, "unexpected_response");
    }

    #[test]
    fn api_client_never_logs_a_request_body() {
        let login = LoginRequest {
            username: "admin".into(),
            password: "dummy-login-password".into(),
        };
        let body = RequestBody::json(&login).expect("the login body serializes");
        assert!(
            body.as_str().contains("dummy-login-password"),
            "the fixture really carries the secret"
        );
        let debug = format!("{body:?}");
        assert!(
            !debug.contains("dummy-login-password"),
            "a request body is never printed"
        );
        assert!(
            debug.contains("byte body"),
            "only its size is reported: {debug}"
        );
    }

    #[test]
    fn a_secrets_export_carries_both_the_query_and_the_header() {
        assert_eq!(export_request(false), ("/export", &[][..]));
        let (path, headers) = export_request(true);
        assert_eq!(
            path, "/export?secrets=true",
            "the query is what asks for secrets"
        );
        assert_eq!(
            headers,
            &[("X-Export-Secrets", "confirm")],
            "the server refuses the query without the confirmation header"
        );
    }
}
