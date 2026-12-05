//! Static UI serving and the client-side-routing fallback.

mod common;

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use proxy_pool_server::app;
use tower::ServiceExt;

async fn get(uri: &str) -> (StatusCode, String, String) {
    let (_dir, state) = common::test_state(common::test_config());
    let response = app(state)
        .oneshot(
            Request::builder()
                .uri(uri)
                .body(Body::empty())
                .expect("a request"),
        )
        .await
        .expect("the router answers");
    let status = response.status();
    let content_type = response.headers()[header::CONTENT_TYPE]
        .to_str()
        .expect("an ASCII content type")
        .to_string();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("a body");
    (
        status,
        content_type,
        String::from_utf8(body.to_vec()).expect("the UI is UTF-8"),
    )
}

#[tokio::test]
async fn root_serves_the_ui_entry_point() {
    let (status, content_type, body) = get("/").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type, "text/html; charset=utf-8");
    assert_entry_point(&body);
}

#[tokio::test]
async fn unknown_non_api_path_serves_the_ui_entry_point() {
    let (status, content_type, body) = get("/pools/ep_0123456789abcdef").await;
    assert_eq!(status, StatusCode::OK, "client-side routing falls back");
    assert_eq!(content_type, "text/html; charset=utf-8");
    assert_entry_point(&body);
}

fn assert_entry_point(body: &str) {
    #[cfg(not(feature = "embedded-ui"))]
    assert!(
        body.contains("UI not built"),
        "without the feature the built-in notice is served: {body}"
    );
    #[cfg(feature = "embedded-ui")]
    {
        // The notice also contains `<html`, so assert a marker unique to the
        // real Dioxus bundle.
        assert!(
            body.contains(r#"<div id="main">"#),
            "the embedded bundle's index is served: {body}"
        );
        assert!(
            !body.contains("UI not built"),
            "the notice must not be served with the feature on: {body}"
        );
    }
}
