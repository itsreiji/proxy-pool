//! Request extractors that answer with the API error envelope.
//!
//! axum's default `Json` rejection is a plain-text 422 whose message quotes
//! the offending value and field path, and its `Query` rejection quotes the
//! offending parameter. A request-supplied credential in a wrongly typed field
//! would be reflected in the response, so every rejection here becomes a
//! generic 400 envelope instead.

use axum::{
    Json,
    extract::{FromRequest, FromRequestParts, Query, Request},
    http::request::Parts,
};
use serde::de::DeserializeOwned;

use crate::ApiError;

/// A JSON request body, rejected with [`ApiError`].
pub struct ApiJson<T>(pub T);

impl<T, S> FromRequest<S> for ApiJson<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(request, state).await {
            Ok(Json(value)) => Ok(Self(value)),
            // The rejection text is dropped, never logged or returned: it can
            // quote the submitted value.
            Err(_) => Err(ApiError::bad_request("invalid JSON body")),
        }
    }
}

/// A query string, rejected with [`ApiError`].
pub struct ApiQuery<T>(pub T);

impl<T, S> FromRequestParts<S> for ApiQuery<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match Query::<T>::from_request_parts(parts, state).await {
            Ok(Query(value)) => Ok(Self(value)),
            // The rejection text is dropped: it quotes the parameter and its
            // value.
            Err(_) => Err(ApiError::bad_request("invalid query parameters")),
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::{
        Router,
        body::Body,
        http::{Request, StatusCode, header},
        routing::{get, post},
    };
    use serde::Deserialize;
    use tower::ServiceExt;

    use super::{ApiJson, ApiQuery};

    #[derive(Deserialize)]
    struct Payload {
        #[allow(dead_code)]
        name: String,
    }

    #[derive(Deserialize)]
    struct Filter {
        #[allow(dead_code)]
        name: Option<String>,
    }

    async fn echo(ApiJson(payload): ApiJson<Payload>) -> String {
        payload.name
    }

    async fn echo_query(ApiQuery(filter): ApiQuery<Filter>) -> String {
        filter.name.unwrap_or_default()
    }

    fn router() -> Router {
        Router::new()
            .route("/echo", post(echo))
            .route("/query", get(echo_query))
    }

    fn post_json(body: &str) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri("/echo")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_owned()))
            .expect("a request")
    }

    async fn text(response: axum::response::Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("a body");
        String::from_utf8(bytes.to_vec()).expect("UTF-8")
    }

    #[tokio::test]
    async fn a_valid_body_reaches_the_handler() {
        let response = router()
            .oneshot(post_json(r#"{"name":"ok"}"#))
            .await
            .expect("the router answers");
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn every_json_rejection_is_a_generic_400_without_the_value() {
        let value = "dummy-rejected-value";
        for body in [
            format!(r#"{{"name":{{"{value}"}}}}"#),
            format!(r#"{{"name":["{value}"]}}"#),
            format!("not json {value}"),
        ] {
            let response = router()
                .oneshot(post_json(&body))
                .await
                .expect("the router answers");
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
            let text = text(response).await;
            assert_eq!(
                text,
                r#"{"error":"bad_request","message":"invalid JSON body"}"#
            );
            assert!(!text.contains(value), "the value is never echoed: {text}");
        }
    }

    #[tokio::test]
    async fn a_query_rejection_is_a_generic_400_without_the_value() {
        let response = router()
            .oneshot(
                Request::builder()
                    .uri("/query?name=first&name=second")
                    .body(Body::empty())
                    .expect("a request"),
            )
            .await
            .expect("the router answers");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let text = text(response).await;
        assert_eq!(
            text,
            r#"{"error":"bad_request","message":"invalid query parameters"}"#
        );
        assert!(
            !text.contains("first") && !text.contains("second"),
            "the values are never echoed: {text}"
        );
    }
}
