//! Liveness, the API error envelope and the real loopback listener.

mod common;

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use proxy_pool_server::{WebServer, app};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use tower::ServiceExt;

#[tokio::test]
async fn healthz_is_unauthenticated() {
    let mut config = common::test_config();
    config.web.password_hash = Some("$argon2id$fake-hash".into());
    let (_dir, state) = common::test_state(config);

    let response = app(state)
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .expect("a request"),
        )
        .await
        .expect("the router answers");

    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("a body");
    let value: serde_json::Value = serde_json::from_slice(&body).expect("JSON");
    assert_eq!(value, serde_json::json!({ "status": "ok" }));
}

#[tokio::test]
async fn unknown_api_path_returns_the_error_envelope() {
    let (_dir, state) = common::test_state(common::test_config());

    let response = app(state)
        .oneshot(
            Request::builder()
                .uri("/api/does-not-exist")
                .body(Body::empty())
                .expect("a request"),
        )
        .await
        .expect("the router answers");

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("a body");
    let value: serde_json::Value = serde_json::from_slice(&body).expect("JSON");
    assert_eq!(value["error"], "not_found");
    assert!(
        value["message"]
            .as_str()
            .is_some_and(|message| !message.is_empty()),
        "the envelope carries a human message"
    );
}

#[tokio::test]
async fn web_server_binds_loopback_and_serves_healthz() {
    let (_dir, state) = common::test_state(common::test_config());
    let web = common::test_config().web;
    let server = WebServer::bind(web, state).expect("the server binds");
    let addr = server.local_addr();
    assert!(addr.ip().is_loopback(), "tests bind loopback only");
    assert_ne!(addr.port(), 0, "the ephemeral port is resolved");

    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let serving = tokio::spawn(server.serve(async {
        let _ = shutdown_rx.await;
    }));

    let mut stream = TcpStream::connect(addr).await.expect("a connection");
    stream
        .write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .expect("the request is written");
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .await
        .expect("the response is read");

    assert!(
        response.starts_with("HTTP/1.1 200"),
        "unexpected response: {response}"
    );
    assert!(
        response.contains(r#""status":"ok""#),
        "unexpected response: {response}"
    );

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("the serving task joins")
        .expect("serving succeeds");
}
