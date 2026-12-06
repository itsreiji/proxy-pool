//! The endpoint registry API: listing and filters, CRUD, bulk actions and the
//! manual health test.
//!
//! Every credential here is a dummy value built at runtime; the tests never
//! touch a real provider or deployment, and every listener is loopback.

mod common;

use std::{net::SocketAddr, time::Duration};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    response::Response,
};
use proxy_pool_core::{
    config::{
        BindingConfig, Capability, Config, EndpointAuth, EndpointConfig, EndpointKind,
        MAX_ENDPOINT_CONCURRENT, PoolConfig, PoolMember,
    },
    health::HealthStatus,
};
use proxy_pool_server::{AppState, app};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tower::ServiceExt;

/// A dummy token: no real credential lives in the test source.
fn dummy_token() -> String {
    ["dummy", "endpoint", "token"].join("-")
}

/// A dummy password: no real credential lives in the test source.
fn dummy_pass() -> String {
    ["dummy", "endpoint", "pass"].join("-")
}

/// A valid manual endpoint with a token.
fn endpoint(id: &str, name: &str) -> EndpointConfig {
    EndpointConfig {
        id: id.into(),
        name: name.into(),
        endpoint: "https://relay.example".into(),
        capabilities: vec![Capability::Tunnel],
        auth: EndpointAuth::Token {
            token: dummy_token(),
        },
        ..EndpointConfig::default()
    }
}

/// A valid manual endpoint with basic auth.
fn basic_endpoint(id: &str, name: &str) -> EndpointConfig {
    EndpointConfig {
        auth: EndpointAuth::Basic {
            user: "alice".into(),
            pass: dummy_pass(),
        },
        ..endpoint(id, name)
    }
}

fn config_with(
    endpoints: Vec<EndpointConfig>,
    pools: Vec<PoolConfig>,
    bindings: Vec<BindingConfig>,
) -> Config {
    let mut config = common::test_config();
    config.endpoints = endpoints;
    config.pools = pools;
    config.bindings = bindings;
    config
}

/// A loopback server that accepts and immediately closes every connection.
///
/// The listener stays bound for the whole test, so a probe always reaches a
/// real refusing port instead of racing another process for a freed one.
struct RefusingServer {
    addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for RefusingServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn refusing_server() -> RefusingServer {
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

fn create_payload(
    name: &str,
    endpoint: &str,
    kind: &str,
    capabilities: &[&str],
    token: &str,
) -> Value {
    json!({
        "name": name,
        "endpoint": endpoint,
        "kind": kind,
        "capabilities": capabilities,
        "auth": { "token": token },
        "allowed_origins": [],
        "enabled": true,
        "timeout_ms": 20_000,
        "max_retries": 1,
        "max_concurrent": 32,
        "health_interval_s": 60,
    })
}

fn request(method: &str, uri: &str, body: Option<Value>) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    if body.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    builder
        .body(body.map_or_else(Body::empty, |value| Body::from(value.to_string())))
        .expect("a request")
}

/// One router per test, cloned per request, over a temporary config file.
struct Client {
    router: Router,
    state: AppState,
}

impl Client {
    fn new(config: Config) -> (TempDir, Self) {
        let (dir, state) = common::test_state(config);
        let router = app(state.clone());
        (dir, Self { router, state })
    }

    async fn send(&self, request: Request<Body>) -> Response {
        self.router
            .clone()
            .oneshot(request)
            .await
            .expect("the router answers")
    }

    async fn call(&self, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, String) {
        let response = self.send(request(method, uri, body)).await;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("a body");
        (
            status,
            String::from_utf8(bytes.to_vec()).expect("a UTF-8 body"),
        )
    }

    async fn call_json(&self, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let (status, text) = self.call(method, uri, body).await;
        let value = serde_json::from_str(&text).expect("a JSON body");
        (status, value)
    }
}

#[tokio::test]
async fn list_filters_and_never_returns_secrets() {
    let alpha = endpoint("ep_a", "alpha");
    let mut beta = endpoint("ep_b", "beta");
    beta.kind = EndpointKind::Vercel;
    beta.capabilities = vec![Capability::Fetch];
    beta.enabled = false;
    beta.auth = EndpointAuth::Basic {
        user: "alice".into(),
        pass: dummy_pass(),
    };
    let gamma = endpoint("ep_c", "Gamma");
    let (_dir, client) = Client::new(config_with(vec![alpha, beta, gamma], vec![], vec![]));

    // Live health and stats are merged into each row.
    client
        .state
        .shared
        .health
        .record_success("ep_a", Duration::from_millis(7));
    let stats = client
        .state
        .shared
        .stats
        .get("ep_a")
        .expect("stats exist for ep_a");
    stats.begin();
    stats.record_success(5);
    stats.end();

    let (status, rows) = client.call_json("GET", "/api/endpoints", None).await;
    assert_eq!(status, StatusCode::OK);
    let rows = rows.as_array().expect("a list of rows");
    assert_eq!(rows.len(), 3);
    let names: Vec<&str> = rows
        .iter()
        .map(|row| row["name"].as_str().expect("a name"))
        .collect();
    assert_eq!(
        names,
        ["alpha", "beta", "Gamma"],
        "the default sort is name, case-insensitive"
    );
    let first = &rows[0];
    assert_eq!(first["health"], "healthy");
    assert_eq!(first["attempts"], 1);
    assert_eq!(first["successes"], 1);
    assert_eq!(first["latency_ms"], 5);
    assert_eq!(first["in_flight"], 0);
    assert_eq!(first["hasToken"], true);
    assert_eq!(rows[1]["hasPass"], true);
    assert_eq!(rows[1]["hasToken"], false);

    for (query, expected) in [
        ("?q=alp", vec!["alpha"]),
        ("?q=ep_c", vec!["Gamma"]),
        ("?kind=vercel", vec!["beta"]),
        ("?enabled=false", vec!["beta"]),
        ("?health=healthy", vec!["alpha"]),
        ("?health=dead", vec![]),
        ("?sort=name&order=desc", vec!["Gamma", "beta", "alpha"]),
        ("?sort=id", vec!["alpha", "beta", "Gamma"]),
    ] {
        let (status, rows) = client
            .call_json("GET", &format!("/api/endpoints{query}"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{query}");
        let names: Vec<&str> = rows
            .as_array()
            .expect("rows")
            .iter()
            .map(|row| row["name"].as_str().expect("a name"))
            .collect();
        assert_eq!(names, expected, "{query}");
    }

    for query in [
        "?kind=socks5",
        "?health=up",
        "?sort=color",
        "?order=up",
        "?enabled=yes",
    ] {
        let (status, body) = client
            .call_json("GET", &format!("/api/endpoints{query}"), None)
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
        assert_eq!(body["error"], "bad_request", "{query}");
    }

    let (_, text) = client.call("GET", "/api/endpoints", None).await;
    assert!(
        !text.contains(&dummy_token()),
        "no token is ever serialized"
    );
    assert!(
        !text.contains(&dummy_pass()),
        "no password is ever serialized"
    );
}

#[tokio::test]
async fn duplicate_query_parameters_are_a_generic_400() {
    let (_dir, client) = Client::new(common::test_config());
    let (status, text) = client
        .call("GET", "/api/endpoints?q=first-value&q=second-value", None)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let body: Value = serde_json::from_str(&text).expect("the envelope is JSON");
    assert_eq!(body["error"], "bad_request");
    assert_eq!(body["message"], "invalid query parameters");
    assert!(
        !text.contains("first-value") && !text.contains("second-value"),
        "the values are never echoed: {text}"
    );
}

#[tokio::test]
async fn create_validates_like_the_cli() {
    let (_dir, client) = Client::new(common::test_config());
    let token = dummy_token();

    let (status, created) = client
        .call_json(
            "POST",
            "/api/endpoints",
            Some(create_payload(
                "primary",
                "https://relay.example",
                "cloudflare",
                &["tunnel"],
                &token,
            )),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let id = created["id"].as_str().expect("an id");
    assert!(id.starts_with("ep_"), "a registry id: {id}");
    assert_eq!(id.len(), "ep_".len() + 16, "16 hex chars after the prefix");
    assert_eq!(created["hasToken"], true);
    assert!(!created.to_string().contains(&token));

    let cases = [
        ("not a url", "not a url", "cloudflare", vec!["tunnel"]),
        (
            "plain http",
            "http://relay.example",
            "cloudflare",
            vec!["tunnel"],
        ),
        (
            "no capability",
            "https://relay.example",
            "cloudflare",
            vec![],
        ),
        (
            "vercel tunnel",
            "https://relay.example",
            "vercel",
            vec!["tunnel"],
        ),
    ];
    for (name, url, kind, capabilities) in cases {
        let (status, body) = client
            .call_json(
                "POST",
                "/api/endpoints",
                Some(create_payload(name, url, kind, &capabilities, &token)),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}");
        assert_eq!(body["error"], "bad_request", "{name}");
        assert!(
            !body.to_string().contains(&token),
            "{name}: the token is never echoed"
        );
    }

    let (_, rows) = client.call_json("GET", "/api/endpoints", None).await;
    assert_eq!(
        rows.as_array().expect("rows").len(),
        1,
        "the rejected creates changed nothing"
    );
}

#[tokio::test]
async fn create_persists_atomically() {
    let (_dir, client) = Client::new(common::test_config());
    let token = dummy_token();

    let (status, created) = client
        .call_json(
            "POST",
            "/api/endpoints",
            Some(create_payload(
                "primary",
                "https://relay.example",
                "cloudflare",
                &["tunnel"],
                &token,
            )),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let id = created["id"].as_str().expect("an id").to_string();

    let on_disk = Config::load(&client.state.config_path).expect("the saved config is valid");
    assert_eq!(on_disk.endpoints.len(), 1);
    assert_eq!(on_disk.endpoints[0].id, id);
    assert_eq!(
        on_disk.endpoints[0].auth,
        EndpointAuth::Token {
            token: token.clone()
        }
    );

    // A failed save is a 500 and leaves memory and disk unchanged.
    let mut tmp = client.state.config_path.as_os_str().to_owned();
    tmp.push(".tmp");
    std::fs::create_dir(std::path::PathBuf::from(tmp)).expect("the temp path is a directory");
    let (status, body) = client
        .call_json(
            "POST",
            "/api/endpoints",
            Some(create_payload(
                "secondary",
                "https://relay.example",
                "cloudflare",
                &["tunnel"],
                &token,
            )),
        )
        .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["error"], "internal");
    assert!(!body.to_string().contains(&token));

    let (_, rows) = client.call_json("GET", "/api/endpoints", None).await;
    assert_eq!(
        rows.as_array().expect("rows").len(),
        1,
        "memory is unchanged"
    );
    assert_eq!(
        Config::load(&client.state.config_path)
            .expect("the config is valid")
            .endpoints
            .len(),
        1,
        "disk is unchanged"
    );
}

#[tokio::test]
async fn concurrency_above_the_cap_is_rejected_without_writing() {
    let config = config_with(vec![endpoint("ep_a", "primary")], vec![], vec![]);
    let (_dir, client) = Client::new(config);
    let before = Config::load(&client.state.config_path).expect("the config is valid");
    let over = MAX_ENDPOINT_CONCURRENT + 1;

    let mut payload = create_payload(
        "secondary",
        "https://relay.example",
        "cloudflare",
        &["tunnel"],
        &dummy_token(),
    );
    payload["max_concurrent"] = json!(over);
    let (status, body) = client
        .call_json("POST", "/api/endpoints", Some(payload))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "bad_request");

    let (status, body) = client
        .call_json(
            "PATCH",
            "/api/endpoints/ep_a",
            Some(json!({ "max_concurrent": over })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "bad_request");
    assert!(
        body.to_string().contains("max_concurrent"),
        "the field is named: {body}"
    );

    let memory = client.state.store().snapshot();
    assert_eq!(
        memory.endpoints[0].max_concurrent, before.endpoints[0].max_concurrent,
        "memory is unchanged"
    );
    assert_eq!(
        Config::load(&client.state.config_path).expect("the config is valid"),
        before,
        "disk is unchanged"
    );
}

#[tokio::test]
async fn patch_with_blank_auth_keeps_the_secret() {
    let config = config_with(vec![endpoint("ep_a", "primary")], vec![], vec![]);
    let (_dir, client) = Client::new(config);
    let token = dummy_token();

    let (status, patched) = client
        .call_json(
            "PATCH",
            "/api/endpoints/ep_a",
            Some(json!({ "name": "renamed", "auth": { "token": "" } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(patched["name"], "renamed");
    assert_eq!(patched["hasToken"], true);
    let saved = Config::load(&client.state.config_path).expect("the config is valid");
    assert_eq!(
        saved.endpoints[0].auth,
        EndpointAuth::Token {
            token: token.clone()
        },
        "a blank token keeps the stored secret"
    );

    let pass = dummy_pass();
    let (status, patched) = client
        .call_json(
            "PATCH",
            "/api/endpoints/ep_a",
            Some(json!({ "auth": { "user": "alice", "pass": pass } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(patched["hasPass"], true);
    assert_eq!(patched["hasToken"], false);

    let (status, patched) = client
        .call_json(
            "PATCH",
            "/api/endpoints/ep_a",
            Some(json!({ "auth": { "user": "bob" } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(patched["hasPass"], true, "a blank pass keeps the secret");
    let saved = Config::load(&client.state.config_path).expect("the config is valid");
    assert_eq!(
        saved.endpoints[0].auth,
        EndpointAuth::Basic {
            user: "bob".into(),
            pass
        },
        "the user changes and the stored pass survives"
    );

    let (status, body) = client
        .call_json(
            "PATCH",
            "/api/endpoints/ep_missing",
            Some(json!({ "name": "x" })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "not_found");
}

#[tokio::test]
async fn delete_is_409_while_a_pool_or_binding_uses_it() {
    let pool_a = PoolConfig {
        id: "pool_a".into(),
        name: "default".into(),
        members: vec![PoolMember {
            endpoint: "ep_a".into(),
            ..PoolMember::default()
        }],
        ..PoolConfig::default()
    };
    let pool_b = PoolConfig {
        id: "pool_b".into(),
        name: "other".into(),
        members: vec![PoolMember {
            endpoint: "ep_b".into(),
            ..PoolMember::default()
        }],
        ..PoolConfig::default()
    };
    let config = config_with(
        vec![endpoint("ep_a", "primary"), endpoint("ep_b", "other")],
        vec![pool_a, pool_b],
        vec![],
    );
    let (_dir, client) = Client::new(config);
    let before = Config::load(&client.state.config_path).expect("the config is valid");

    // A pool member alone: the reason names the pool, not a client.
    let (status, body) = client
        .call_json("DELETE", "/api/endpoints/ep_a", None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "conflict");
    let message = body["message"].as_str().expect("a message").to_string();
    assert!(
        message.contains("pool_a"),
        "the reason names the pool: {message}"
    );
    assert!(
        !message.contains("bound to client"),
        "no binding uses that pool: {message}"
    );
    assert_eq!(
        client.state.store().snapshot().endpoints.len(),
        2,
        "nothing is deleted"
    );
    assert_eq!(
        Config::load(&client.state.config_path).expect("the config is valid"),
        before,
        "a 409 leaves the config file unchanged"
    );

    // A binding to that pool: the reason names the client too.
    client
        .state
        .store()
        .mutate(|config| {
            config.bindings.push(BindingConfig {
                client: "*".into(),
                pool_ids: vec!["pool_a".into()],
                allow_legacy_fallback: false,
            });
            Ok(())
        })
        .expect("the binding is added");
    let before = Config::load(&client.state.config_path).expect("the config is valid");
    let (status, body) = client
        .call_json("DELETE", "/api/endpoints/ep_a", None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let message = body["message"].as_str().expect("a message").to_string();
    assert!(
        message.contains("pool_a") && message.contains("bound to client '*'"),
        "the reason names the binding: {message}"
    );
    assert_eq!(
        Config::load(&client.state.config_path).expect("the config is valid"),
        before,
        "a 409 leaves the config file unchanged"
    );

    // A binding elsewhere is not a reason: only pool_a uses the endpoint.
    client
        .state
        .store()
        .mutate(|config| {
            config.bindings[0].pool_ids = vec!["pool_b".into()];
            Ok(())
        })
        .expect("the binding moves");
    let (status, body) = client
        .call_json("DELETE", "/api/endpoints/ep_a", None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let message = body["message"].as_str().expect("a message").to_string();
    assert!(message.contains("pool_a"), "{message}");
    assert!(
        !message.contains("bound to client"),
        "pool_a is not bound: {message}"
    );

    // Once no pool or binding reaches the endpoint, it deletes.
    client
        .state
        .store()
        .mutate(|config| {
            config.bindings.clear();
            config.pools.clear();
            Ok(())
        })
        .expect("the pools and bindings are removed");
    let (status, _) = client
        .call_json("DELETE", "/api/endpoints/ep_a", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        Config::load(&client.state.config_path)
            .expect("the config is valid")
            .endpoints
            .len(),
        1
    );

    let (status, _) = client
        .call_json("DELETE", "/api/endpoints/ep_a", None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn endpoint_test_reports_without_touching_health() {
    let refusing = refusing_server().await;
    let mut probe = endpoint("ep_a", "primary");
    probe.endpoint = format!("https://{}", refusing.addr);
    probe.timeout_ms = 1000;
    let (_dir, client) = Client::new(config_with(vec![probe], vec![], vec![]));

    client
        .state
        .shared
        .health
        .record_success("ep_a", Duration::from_millis(42));
    let before = client
        .state
        .shared
        .health
        .snapshot("ep_a")
        .expect("seeded health");

    let (status, report) = client
        .call_json("POST", "/api/endpoints/ep_a/test", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(report["status"], "dead", "nothing listens on the port");
    assert!(
        report["latency_ms"].as_u64().is_some(),
        "the latency is measured"
    );
    let error = report["error"].as_str().expect("an error text");
    assert!(!error.is_empty());
    assert!(
        !error.contains(&dummy_token()),
        "the error never carries a credential"
    );
    assert!(
        !error.contains(&refusing.addr.ip().to_string()),
        "the error never carries the endpoint url"
    );

    let after = client
        .state
        .shared
        .health
        .snapshot("ep_a")
        .expect("health is still there");
    assert_eq!(after, before, "a manual test never writes routing health");
    assert_eq!(after.status, HealthStatus::Healthy);

    let (status, _) = client
        .call_json("POST", "/api/endpoints/ep_missing/test", None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn bulk_enable_disable() {
    let config = config_with(
        vec![
            endpoint("ep_a", "alpha"),
            endpoint("ep_b", "beta"),
            endpoint("ep_c", "gamma"),
        ],
        vec![],
        vec![],
    );
    let (_dir, client) = Client::new(config);

    let (status, body) = client
        .call_json(
            "POST",
            "/api/endpoints/bulk",
            Some(json!({ "ids": ["ep_a", "ep_b"], "action": "disable" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let results = body["results"].as_array().expect("results");
    assert_eq!(results.len(), 2);
    assert!(results.iter().all(|result| result["status"] == "disabled"));
    let saved = Config::load(&client.state.config_path).expect("the config is valid");
    assert!(!saved.endpoints[0].enabled && !saved.endpoints[1].enabled);
    assert!(
        saved.endpoints[2].enabled,
        "an unlisted endpoint is untouched"
    );

    // An unknown id refuses the whole batch and changes nothing.
    let (status, body) = client
        .call_json(
            "POST",
            "/api/endpoints/bulk",
            Some(json!({ "ids": ["ep_a", "ep_missing"], "action": "enable" })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "not_found");
    assert!(
        !client.state.store().snapshot().endpoints[0].enabled,
        "nothing is enabled"
    );

    let (status, body) = client
        .call_json(
            "POST",
            "/api/endpoints/bulk",
            Some(json!({ "ids": ["ep_a"], "action": "enable" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["results"][0]["status"], "enabled");

    let (status, _) = client
        .call_json(
            "POST",
            "/api/endpoints/bulk",
            Some(json!({ "ids": [], "action": "enable" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_malformed_json_body_is_a_generic_400() {
    let (_dir, client) = Client::new(common::test_config());
    let token = dummy_token();

    // A string where an object is expected: serde's own message would quote
    // the string back, which is exactly the reflection this maps away.
    let mut payload = create_payload(
        "primary",
        "https://relay.example",
        "cloudflare",
        &["tunnel"],
        &token,
    );
    payload["auth"] = json!(token.clone());

    for (method, uri, body) in [
        ("POST", "/api/endpoints", Some(payload)),
        (
            "PATCH",
            "/api/endpoints/ep_missing",
            Some(json!({ "auth": token.clone() })),
        ),
        (
            "POST",
            "/api/endpoints/bulk",
            Some(json!({ "ids": token.clone(), "action": "enable" })),
        ),
    ] {
        let (status, text) = client.call(method, uri, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{method} {uri}: {text}");
        assert!(
            !text.contains(&token),
            "{method} {uri} echoes the value: {text}"
        );
        let body: Value = serde_json::from_str(&text).expect("the envelope is JSON");
        assert_eq!(body["error"], "bad_request", "{method} {uri}");
        assert_eq!(body["message"], "invalid JSON body", "{method} {uri}");
    }
}

#[tokio::test]
async fn patch_clears_allowed_origins_only_when_sent() {
    let mut fetch = endpoint("ep_a", "primary");
    fetch.capabilities = vec![Capability::Fetch];
    fetch.allowed_origins = vec!["https://api.example".into()];
    let (_dir, client) = Client::new(config_with(vec![fetch], vec![], vec![]));

    let (status, _) = client
        .call_json(
            "PATCH",
            "/api/endpoints/ep_a",
            Some(json!({ "name": "renamed" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        client.state.store().snapshot().endpoints[0].allowed_origins,
        vec!["https://api.example".to_string()],
        "an absent list keeps the stored origins"
    );

    let (status, _) = client
        .call_json(
            "PATCH",
            "/api/endpoints/ep_a",
            Some(json!({ "allowed_origins": [] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        client.state.store().snapshot().endpoints[0]
            .allowed_origins
            .is_empty(),
        "an explicit empty list clears the origins"
    );
    assert!(
        Config::load(&client.state.config_path)
            .expect("the config is valid")
            .endpoints[0]
            .allowed_origins
            .is_empty(),
        "the clear is persisted"
    );
}

#[tokio::test]
async fn bulk_test_reports_missing_and_still_probes_the_rest() {
    let refusing = refusing_server().await;
    let mut probe = endpoint("ep_a", "alpha");
    probe.endpoint = format!("https://{}", refusing.addr);
    probe.timeout_ms = 1000;
    let (_dir, client) = Client::new(config_with(vec![probe], vec![], vec![]));

    let (status, body) = client
        .call_json(
            "POST",
            "/api/endpoints/bulk",
            Some(json!({ "ids": ["ep_missing", "ep_a"], "action": "test" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let results = body["results"].as_array().expect("results");
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["id"], "ep_missing");
    assert_eq!(results[0]["status"], "missing");
    assert_eq!(results[0]["latency_ms"], Value::Null);
    assert_eq!(results[1]["id"], "ep_a");
    assert_eq!(
        results[1]["status"], "dead",
        "the existing endpoint is still probed"
    );
    assert!(
        results[1]["latency_ms"].as_u64().is_some(),
        "the probe ran for the id after the missing one"
    );
}

#[tokio::test]
async fn response_has_no_token_or_pass() {
    let refusing = refusing_server().await;
    let token = dummy_token();
    let pass = dummy_pass();
    let mut probe = endpoint("ep_a", "alpha");
    probe.endpoint = format!("https://{}", refusing.addr);
    probe.timeout_ms = 1000;
    let config = config_with(vec![probe, basic_endpoint("ep_b", "beta")], vec![], vec![]);
    let (_dir, client) = Client::new(config);
    let mut bodies = Vec::new();

    for (method, uri, body) in [
        ("GET", "/api/endpoints", None),
        (
            "POST",
            "/api/endpoints",
            Some(create_payload(
                "created",
                "https://relay.example",
                "cloudflare",
                &["tunnel"],
                &token,
            )),
        ),
        (
            "PATCH",
            "/api/endpoints/ep_a",
            Some(json!({ "name": "renamed" })),
        ),
        (
            "PATCH",
            "/api/endpoints/ep_b",
            Some(json!({ "auth": { "user": "alice", "pass": pass } })),
        ),
        ("POST", "/api/endpoints/ep_a/test", None),
        (
            "POST",
            "/api/endpoints/bulk",
            Some(json!({ "ids": ["ep_a"], "action": "disable" })),
        ),
        (
            "POST",
            "/api/endpoints/bulk",
            Some(json!({ "ids": ["ep_a"], "action": "test" })),
        ),
    ] {
        let (status, text) = client.call(method, uri, body).await;
        assert!(status.is_success(), "{method} {uri}: {status} {text}");
        assert!(!text.contains(&token), "{method} {uri} leaks the token");
        assert!(!text.contains(&pass), "{method} {uri} leaks the password");
        bodies.push(text);
    }

    assert!(
        bodies.iter().any(|body| body.contains("\"hasToken\":true")),
        "the presence flags are reported"
    );
    assert!(
        bodies.iter().any(|body| body.contains("\"hasPass\":true")),
        "the password presence flag is reported"
    );
}
