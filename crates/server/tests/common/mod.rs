//! Shared fixtures for the server integration tests.
//!
//! Every test works against a temporary config file and never touches a real
//! provider or deployment.

#![allow(dead_code)]

use std::{net::SocketAddr, path::PathBuf};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderValue, Request, StatusCode, header},
    response::Response,
};
use proxy_pool_core::{auth::hash_password, config::Config};
use proxy_pool_server::AppState;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tower::ServiceExt;

/// A valid config whose web listener binds an ephemeral loopback port.
pub fn test_config() -> Config {
    let mut config = Config::default();
    config.web.bind = "127.0.0.1:0".parse().expect("a loopback address");
    config
}

/// Saves `config` into `dir` and returns the file path.
pub fn write_config(dir: &TempDir, config: &Config) -> PathBuf {
    let path = dir.path().join("config.toml");
    config.save(&path).expect("the test config saves");
    path
}

/// Builds a loaded [`AppState`] over a temporary config file.
///
/// The [`TempDir`] must stay alive for the duration of the test: dropping it
/// removes the config file.
pub fn test_state(config: Config) -> (TempDir, AppState) {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = write_config(&dir, &config);
    let state = AppState::load(path).expect("the test state loads");
    (dir, state)
}

/// One router per test, cloned per request, over a temporary config file.
pub struct Client {
    pub router: Router,
    pub state: AppState,
    cookie: Option<String>,
}

impl Client {
    pub fn with_route_tester<T: proxy_pool_server::api::route_test::RouteTester>(
        config: Config,
        tester: T,
    ) -> (TempDir, Self) {
        let (dir, state) = test_state(config);
        let router = proxy_pool_server::app_with_route_tester(state.clone(), tester);
        (
            dir,
            Self {
                router,
                state,
                cookie: None,
            },
        )
    }

    pub fn new(config: Config) -> (TempDir, Self) {
        let (dir, state) = test_state(config);
        let router = proxy_pool_server::app(state.clone());
        (
            dir,
            Self {
                router,
                state,
                cookie: None,
            },
        )
    }

    /// A client whose web password is `password`, already logged in.
    pub async fn with_login(config: Config, password: &str) -> (TempDir, Self) {
        let mut config = config;
        let username = config.web.username.clone();
        config.web.password_hash = Some(hash_password(password).expect("the test password hashes"));
        let (dir, state) = test_state(config);
        let router = proxy_pool_server::app(state.clone());
        let mut client = Self {
            router,
            state,
            cookie: None,
        };
        let request = Request::builder()
            .method("POST")
            .uri("/api/login")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "username": username, "password": password }).to_string(),
            ))
            .expect("a request");
        let response = client.send(request).await;
        assert_eq!(response.status(), StatusCode::OK, "the test login succeeds");
        let cookie = response
            .headers()
            .get(header::SET_COOKIE)
            .expect("the login sets a cookie")
            .to_str()
            .expect("an ASCII cookie")
            .split(';')
            .next()
            .expect("a cookie pair")
            .to_string();
        client.cookie = Some(cookie);
        (dir, client)
    }

    async fn send(&self, request: Request<Body>) -> Response {
        let request = match &self.cookie {
            Some(cookie) => {
                let (mut parts, body) = request.into_parts();
                parts.headers.insert(
                    header::COOKIE,
                    HeaderValue::from_str(cookie).expect("an ASCII cookie"),
                );
                Request::from_parts(parts, body)
            }
            None => request,
        };
        self.router
            .clone()
            .oneshot(request)
            .await
            .expect("the router answers")
    }

    async fn body(response: Response) -> (StatusCode, String) {
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("a body");
        (
            status,
            String::from_utf8(bytes.to_vec()).expect("a UTF-8 body"),
        )
    }

    /// A request with no body.
    pub async fn call(&self, method: &str, uri: &str) -> (StatusCode, String) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .body(Body::empty())
            .expect("a request");
        Self::body(self.send(request).await).await
    }

    /// A request with an optional JSON body; the response is parsed as JSON.
    pub async fn call_json(
        &self,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        if body.is_some() {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
        }
        let request = builder
            .body(body.map_or_else(Body::empty, |value| Body::from(value.to_string())))
            .expect("a request");
        let (status, text) = Self::body(self.send(request).await).await;
        let value = serde_json::from_str(&text).expect("a JSON body");
        (status, value)
    }

    /// A request with a raw text body; the response is returned as text.
    pub async fn call_text(&self, method: &str, uri: &str, body: &str) -> (StatusCode, String) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::CONTENT_TYPE, "text/plain")
            .body(Body::from(body.to_owned()))
            .expect("a request");
        Self::body(self.send(request).await).await
    }

    /// A request with the given extra headers; the response status, headers
    /// and text body are returned.
    pub async fn call_response(
        &self,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        let mut builder = Request::builder().method(method).uri(uri);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let request = builder.body(Body::empty()).expect("a request");
        let response = self.send(request).await;
        let status = response.status();
        let headers = response.headers().clone();
        let (_, text) = Self::body(response).await;
        (status, headers, text)
    }
}

/// A loopback server that accepts and immediately closes every connection.
///
/// The listener stays bound for the whole test, so a probe always reaches a
/// real refusing port instead of racing another process for a freed one.
pub struct RefusingServer {
    pub addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for RefusingServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub async fn refusing_server() -> RefusingServer {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a loopback listener");
    let addr = listener.local_addr().expect("the bound address");
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            drop(stream);
        }
    });
    RefusingServer { addr, task }
}
