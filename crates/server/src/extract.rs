//! A JSON body extractor that answers with the API error envelope.
//!
//! axum's default `Json` rejection is a plain-text 422 whose message quotes
//! the offending value and field path. A request-supplied credential in a
//! wrongly typed field would be reflected in the response, so every rejection
//! here becomes a generic 400 envelope instead.

use axum::{
    Json,
    extract::{FromRequest, Request},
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

#[cfg(test)]
mod tests {
    use axum::{
        Router,
        body::Body,
        http::{Request, StatusCode, header},
        routing::post,
    };
    use serde::Deserialize;
    use tower::ServiceExt;

    use super::ApiJson;

    #[derive(Deserialize)]
    struct Payload {
        #[allow(dead_code)]
        name: String,
    }

    async fn echo(ApiJson(payload): ApiJson<Payload>) -> String {
        payload.name
    }

    fn router() -> Router {
        Router::new().route("/echo", post(echo))
    }

    fn post_json(body: &str) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri("/echo")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_owned()))
            .expect("a request")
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
    async fn every_rejection_is_a_generic_400_without_the_value() {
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
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("a body");
            let text = String::from_utf8(bytes.to_vec()).expect("UTF-8");
            assert_eq!(
                text,
                r#"{"error":"bad_request","message":"invalid JSON body"}"#
            );
            assert!(!text.contains(value), "the value is never echoed: {text}");
        }
    }
}
