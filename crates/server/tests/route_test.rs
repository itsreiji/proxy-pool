mod common;

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use proxy_pool_core::{
    api::{ConnectionSummary, RouteTestReport},
    auth::hash_password,
    config::{Capability, Config, EndpointAuth, EndpointConfig, PoolConfig, PoolMember},
    health::EndpointHealth,
    stats::TrafficSnapshot,
};
use proxy_pool_server::{AppState, api::route_test::RouteTester};
use proxy_pool_transport::Error;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::{Notify, oneshot},
    time::{sleep, timeout},
};
use tokio_tungstenite::{
    accept_hdr_async,
    tungstenite::{
        Message,
        handshake::server::{Request as WsRequest, Response as WsResponse},
    },
};
use tower::ServiceExt;

use common::Client;

fn config() -> Config {
    Config {
        endpoints: vec![EndpointConfig {
            id: "ep_a".into(),
            name: "route fixture".into(),
            endpoint: "https://relay.example".into(),
            capabilities: vec![Capability::Tunnel],
            auth: EndpointAuth::Token {
                token: ["route", "fixture", "token"].join("-"),
            },
            ..EndpointConfig::default()
        }],
        pools: vec![PoolConfig {
            id: "pool_a".into(),
            name: "route pool".into(),
            members: vec![PoolMember {
                endpoint: "ep_a".into(),
                ..PoolMember::default()
            }],
            ..PoolConfig::default()
        }],
        ..common::test_config()
    }
}

#[derive(Clone, Copy)]
enum Outcome {
    Ok,
    Failure,
    Timeout,
    Rejected,
    Version,
    Json,
    Io,
    InvalidUrl,
    Never,
}

#[derive(Clone)]
struct FakeTester {
    outcome: Outcome,
    calls: Arc<Mutex<Vec<(EndpointConfig, String, u16)>>>,
}

impl FakeTester {
    fn new(outcome: Outcome) -> Self {
        Self {
            outcome,
            calls: Arc::default(),
        }
    }
}

fn untrusted_error() -> String {
    format!(
        "https://user:{}@relay.example/path?token={}",
        ["route", "pass"].join("-"),
        ["route", "token"].join("-")
    )
}

impl RouteTester for FakeTester {
    async fn test(&self, endpoint: &EndpointConfig, host: &str, port: u16) -> Result<u64, Error> {
        assert!(
            !matches!(self.outcome, Outcome::Never),
            "validation must precede dialing"
        );
        self.calls
            .lock()
            .unwrap()
            .push((endpoint.clone(), host.into(), port));
        match self.outcome {
            Outcome::Ok => Ok(12),
            Outcome::Failure => Err(Error::Handshake(untrusted_error())),
            Outcome::Timeout => Err(Error::Timeout),
            Outcome::Rejected => Err(Error::TargetRejected(untrusted_error())),
            Outcome::Version => Err(Error::VersionMismatch {
                client: 1,
                worker: untrusted_error(),
            }),
            Outcome::Json => Err(Error::Json(serde_json::from_str::<Value>("{").unwrap_err())),
            Outcome::Io => Err(Error::Io(std::io::Error::other(untrusted_error()))),
            Outcome::InvalidUrl => Err(Error::InvalidUrl),
            Outcome::Never => unreachable!(),
        }
    }
}

#[derive(Debug, PartialEq)]
struct RuntimeSnapshot {
    endpoints: BTreeMap<String, (TrafficSnapshot, usize, Option<u64>, Option<EndpointHealth>)>,
    pools: BTreeMap<String, TrafficSnapshot>,
    overall: TrafficSnapshot,
    direct: TrafficSnapshot,
    connections: Vec<ConnectionSummary>,
    dropped: u64,
}

fn snapshot(state: &AppState) -> RuntimeSnapshot {
    let shared = &state.shared;
    let mut connections = shared.connections.snapshot();
    for row in &mut connections {
        row.duration_ms = 0;
    }
    RuntimeSnapshot {
        endpoints: shared
            .stats
            .iter()
            .into_iter()
            .map(|(id, stats)| {
                let health = shared.health.snapshot(&id);
                (
                    id,
                    (
                        stats.traffic().snapshot(),
                        stats.in_flight(),
                        stats.latency_ms(),
                        health,
                    ),
                )
            })
            .collect(),
        pools: shared
            .pool_snapshots()
            .into_iter()
            .map(|(id, stats)| (id, stats.snapshot()))
            .collect(),
        overall: shared.overall.snapshot(),
        direct: shared.direct.snapshot(),
        connections,
        dropped: shared.connections.dropped(),
    }
}

fn seed(state: &AppState) -> proxy_pool_proxy::observe::ConnectionHandle {
    let shared = &state.shared;
    shared
        .health
        .record_success("ep_a", Duration::from_millis(43));
    shared.health.record_failure("ep_a");
    shared
        .health
        .record_success("ep_retained", Duration::from_millis(9));
    let attempt = shared.attempt(Some(shared.stats.get_or_create("ep_a")), Some("pool_a"));
    attempt.begin();
    attempt.success(33);
    attempt.failure();
    attempt.add_upload(17);
    attempt.add_download(29);
    attempt.record_known_upload();
    attempt.record_complete_download();
    attempt.record_send_failure();
    attempt.record_cancelled_download();
    attempt.record_download_error();
    shared.stats.get_or_create("ep_retained").record_failure();
    shared.pool_counters("pool_retained").record_failure();
    shared.direct.record_failure();
    let connection = shared
        .connections
        .register("127.0.0.1:1".into(), "http", "existing.example:443".into())
        .unwrap();
    connection.set_route(Some("pool_a".into()), Some("ep_a".into()));
    connection.set_active();
    connection.counters().add_up(7);
    connection.counters().add_down(11);
    connection
}

#[tokio::test]
async fn defaults_and_explicit_targets_use_one_exact_endpoint_without_mutation() {
    let tester = FakeTester::new(Outcome::Ok);
    let (_dir, client) = Client::with_route_tester(config(), tester.clone());
    let _connection = seed(&client.state);
    let before = snapshot(&client.state);
    let before_config = client.state.store().snapshot();
    let before_disk = std::fs::read(&client.state.config_path).unwrap();
    for (body, host, port) in [
        (json!({}), "example.com", 443),
        (json!({"host":null,"port":null}), "example.com", 443),
        (
            json!({"host":"unresolved.invalid"}),
            "unresolved.invalid",
            443,
        ),
        (json!({"port":8443}), "example.com", 8443),
        (json!({"host":"203.0.113.10","port":1}), "203.0.113.10", 1),
        (
            json!({"host":"2001:db8::1","port":65535}),
            "2001:db8::1",
            65535,
        ),
        (json!({"host":"[2001:db8::1]"}), "[2001:db8::1]", 443),
        (json!({"host":"EXAMPLE.COM."}), "EXAMPLE.COM.", 443),
    ] {
        let (status, body) = client
            .call_json("POST", "/api/endpoints/ep_a/route-test", Some(body))
            .await;
        assert_eq!(status, StatusCode::OK);
        let report: RouteTestReport = serde_json::from_value(body).unwrap();
        assert_eq!(
            report,
            RouteTestReport {
                ok: true,
                latency_ms: 12,
                error: None
            }
        );
        let mut calls = tester.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let (endpoint, actual_host, actual_port) = calls.pop().unwrap();
        assert!(
            endpoint == before_config.endpoints[0],
            "the endpoint settings are unchanged"
        );
        assert_eq!((actual_host.as_str(), actual_port), (host, port));
        assert_eq!(snapshot(&client.state), before);
    }
    assert!(client.state.store().snapshot() == before_config);
    assert!(std::fs::read(&client.state.config_path).unwrap() == before_disk);
}

#[tokio::test]
async fn a_private_target_is_refused_before_dialing() {
    let (_dir, client) = Client::with_route_tester(config(), FakeTester::new(Outcome::Never));
    let _connection = seed(&client.state);
    let before = snapshot(&client.state);
    for host in [
        "127.0.0.1",
        "10.1.2.3",
        "192.168.1.1",
        "172.16.0.1",
        "169.254.169.254",
        "100.64.0.1",
        "0.0.0.0",
        "224.0.0.1",
        "240.0.0.1",
        "::",
        "::1",
        "fd00::1",
        "fe80::1",
        "ff02::1",
        "::ffff:127.0.0.1",
        "[::ffff:169.254.169.254]",
        "64:ff9b::10.0.0.1",
        "::ffff:0:10.0.0.1",
        "::10.0.0.1",
        "LOCALHOST.",
        "a.LocalHost.",
        "local",
        "printer.local",
        "HOME.ARPA.",
        "router.home.arpa",
        "Metadata.Google.Internal.",
        "relay.internal",
        "metadata.google",
        "metadata",
        "instance-data",
        "168.63.129.16",
        "192.0.0.192",
        "127.1",
        "0177.0.0.1",
        "0x7f.0.0.1",
        "2130706433",
        "127.0.0.1.",
    ] {
        let (status, body) = client
            .call_json(
                "POST",
                "/api/endpoints/ep_a/route-test",
                Some(json!({"host":host})),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{host}");
        assert_eq!(body["error"], "bad_request");
        assert_eq!(snapshot(&client.state), before);
    }
}

#[tokio::test]
async fn malformed_targets_and_bodies_are_nonreflecting_400s() {
    let (_dir, client) = Client::with_route_tester(config(), FakeTester::new(Outcome::Never));
    let _connection = seed(&client.state);
    let before = snapshot(&client.state);
    let mut bodies = vec![
        json!({"port":0}),
        json!({"port":65536}),
        json!({"port":-1}),
        json!({"port":1.5}),
        json!({"port":"443"}),
        json!({"host":123}),
        json!({"host":[]}),
        json!(null),
        json!([]),
        json!({"url":untrusted_error()}),
        json!({"host":"example.com", "token":untrusted_error()}),
    ];
    for host in [
        "",
        "https://example.com",
        "user:pass@example.com",
        "user@example.com",
        "example.com/path",
        "example.com?token=hidden",
        "example.com#fragment",
        "example.com:443",
        "example.com\\path",
        " example.com",
        "example.com ",
        "exa mple.com",
        "example.com\t",
        "example.com\n",
        "example.com\0",
        "example.com\u{7f}",
        "example.com\u{a0}",
        "ex\u{e4}mple.com",
        "[2001:db8::1]:443",
        "[invalid]",
        "fe80::1%eth0",
        "[::1%25eth0]",
        ".example.com",
        "a..example.com",
        "-a.example",
        "a-.example",
    ] {
        bodies.push(json!({"host":host}));
    }
    bodies.push(json!({"host":"a".repeat(64) + ".example"}));
    bodies.push(json!({"host":"a.".repeat(128)}));
    for body in bodies {
        let (status, response) = client
            .call_json("POST", "/api/endpoints/ep_a/route-test", Some(body))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(response["error"], "bad_request");
        assert!(
            !response.to_string().contains("hidden")
                && !response.to_string().contains("relay.example")
        );
        assert_eq!(snapshot(&client.state), before);
    }
    for (content_type, body) in [
        ("application/json", "{"),
        (
            "application/json",
            "{\"host\":\"first\",\"host\":\"second\"}",
        ),
        ("text/plain", "{}"),
        ("application/json", ""),
    ] {
        let response = client
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/endpoints/ep_a/route-test")
                    .header(header::CONTENT_TYPE, content_type)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["error"], "bad_request");
        assert_eq!(value["message"], "invalid JSON body");
    }
    assert_eq!(snapshot(&client.state), before);
}

#[tokio::test]
async fn unknown_and_fetch_only_endpoints_do_not_dial() {
    let mut config = config();
    let mut fetch = config.endpoints[0].clone();
    fetch.id = "ep_fetch".into();
    fetch.name = "fetch fixture".into();
    fetch.capabilities = vec![Capability::Fetch];
    config.endpoints.push(fetch);
    let (_dir, client) = Client::with_route_tester(config, FakeTester::new(Outcome::Never));
    let _connection = seed(&client.state);
    let before = snapshot(&client.state);
    for (id, expected, error) in [
        ("ep_missing", StatusCode::NOT_FOUND, "not_found"),
        ("ep_fetch", StatusCode::BAD_REQUEST, "bad_request"),
    ] {
        let (status, body) = client
            .call_json(
                "POST",
                &format!("/api/endpoints/{id}/route-test"),
                Some(json!({})),
            )
            .await;
        assert_eq!(status, expected);
        assert_eq!(body["error"], error);
        assert_eq!(snapshot(&client.state), before);
    }
}

#[tokio::test]
async fn disabled_and_dead_endpoints_remain_manually_testable() {
    let mut config = config();
    config.endpoints[0].enabled = false;
    config.pools[0].enabled = false;
    let tester = FakeTester::new(Outcome::Ok);
    let (_dir, client) = Client::with_route_tester(config, tester.clone());
    let _connection = seed(&client.state);
    let before = snapshot(&client.state);
    let (status, body) = client
        .call_json("POST", "/api/endpoints/ep_a/route-test", Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert_eq!(tester.calls.lock().unwrap().len(), 1);
    assert_eq!(snapshot(&client.state), before);
    assert!(!client.state.store().snapshot().endpoints[0].enabled);
}

#[tokio::test]
async fn a_newly_configured_endpoint_does_not_allocate_runtime_rows() {
    let tester = FakeTester::new(Outcome::Ok);
    let (_dir, client) = Client::with_route_tester(config(), tester);
    let _connection = seed(&client.state);
    client
        .state
        .store()
        .mutate(|config| {
            let mut endpoint = config.endpoints[0].clone();
            endpoint.id = "ep_dynamic".into();
            endpoint.name = "dynamic fixture".into();
            config.endpoints.push(endpoint);
            Ok(())
        })
        .unwrap();
    let before = snapshot(&client.state);
    let (status, body) = client
        .call_json(
            "POST",
            "/api/endpoints/ep_dynamic/route-test",
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert_eq!(snapshot(&client.state), before);
    assert!(client.state.shared.stats.get("ep_dynamic").is_none());
    assert!(client.state.shared.health.snapshot("ep_dynamic").is_none());
}

#[tokio::test]
async fn failures_and_timeouts_report_without_reflecting_errors_or_mutating_runtime() {
    for outcome in [
        Outcome::Failure,
        Outcome::Timeout,
        Outcome::Rejected,
        Outcome::Version,
        Outcome::Json,
        Outcome::Io,
        Outcome::InvalidUrl,
    ] {
        let tester = FakeTester::new(outcome);
        let (_dir, client) = Client::with_route_tester(config(), tester.clone());
        let _connection = seed(&client.state);
        let before = snapshot(&client.state);
        let (status, body) = client
            .call_json("POST", "/api/endpoints/ep_a/route-test", Some(json!({})))
            .await;
        assert_eq!(status, StatusCode::OK);
        let report: RouteTestReport = serde_json::from_value(body).unwrap();
        assert!(!report.ok);
        assert!(report.error.as_ref().is_some_and(|error| !error.is_empty()));
        let text = serde_json::to_string(&report).unwrap();
        assert!(
            !text.contains("relay.example")
                && !text.contains("https://")
                && !text.contains("route-pass")
                && !text.contains("route-token"),
            "no raw upstream error is reflected"
        );
        assert_eq!(tester.calls.lock().unwrap().len(), 1);
        assert_eq!(snapshot(&client.state), before);
    }
}

#[tokio::test]
async fn existing_session_origin_and_loopback_guards_protect_route_test() {
    let mut config = config();
    let pass = ["route", "web", "pass"].join("-");
    config.web.password_hash = Some(hash_password(&pass).unwrap());
    let (_dir, mut client) = Client::with_route_tester(config, FakeTester::new(Outcome::Never));
    let (status, _) = client
        .call_json("POST", "/api/endpoints/ep_a/route-test", Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    for headers in [
        vec![("authorization", "Bearer invalid")],
        vec![("cookie", "pp_session=invalid")],
        vec![
            ("origin", "http://elsewhere.example"),
            ("host", "127.0.0.1:8787"),
        ],
        vec![
            ("referer", "http://elsewhere.example/path"),
            ("host", "127.0.0.1:8787"),
        ],
    ] {
        let (status, _, _) = client
            .call_response("POST", "/api/endpoints/ep_a/route-test", &headers)
            .await;
        assert_eq!(
            status,
            if headers[0].0 == "authorization" || headers[0].0 == "cookie" {
                StatusCode::UNAUTHORIZED
            } else {
                StatusCode::FORBIDDEN
            }
        );
    }
    let tester = FakeTester::new(Outcome::Ok);
    let state = client.state.clone();
    client.router = proxy_pool_server::app_with_route_tester(state, tester.clone());
    let (status, headers, _) = {
        let response = client
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/login")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({"username":"admin","password":pass}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        (
            response.status(),
            response.headers().clone(),
            response.into_body(),
        )
    };
    assert_eq!(status, StatusCode::OK);
    let cookie = headers[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    for name in [header::ORIGIN, header::REFERER] {
        let response = client
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/endpoints/ep_a/route-test")
                    .header(header::COOKIE, cookie)
                    .header(header::HOST, "127.0.0.1:8787")
                    .header(name, "http://elsewhere.example/path")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(tester.calls.lock().unwrap().is_empty());
    }
    let response = client
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/endpoints/ep_a/route-test")
                .header(header::COOKIE, cookie)
                .header(header::HOST, "127.0.0.1:8787")
                .header(header::ORIGIN, "http://127.0.0.1:8787")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(tester.calls.lock().unwrap().len(), 1);

    let (_dir, client) =
        Client::with_route_tester(common::test_config(), FakeTester::new(Outcome::Never));
    {
        let mut config = client.state.config.write().unwrap();
        config.web.bind = "0.0.0.0:8787".parse().unwrap();
    }
    let config = client.state.store().snapshot();
    let state = AppState {
        auth: proxy_pool_server::auth::AuthState::from_web(&config.web, [1; 32]),
        ..client.state.clone()
    };
    let router = proxy_pool_server::app_with_route_tester(state, FakeTester::new(Outcome::Never));
    let response = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/endpoints/ep_a/route-test")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

async fn real_ws_scenario(
    auth: EndpointAuth,
    reply: Option<Value>,
    delayed_setup: bool,
) -> RouteTestReport {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (ready_tx, ready_rx) = oneshot::channel();
    let release = Arc::new(Notify::new());
    let fake_release = Arc::clone(&release);
    let expected_auth = auth.clone();
    let worker = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        if delayed_setup {
            sleep(Duration::from_millis(600)).await;
        }
        let mut ws = accept_hdr_async(stream, move |request: &WsRequest, response: WsResponse| {
            assert_eq!(request.uri().path(), "/custom/tunnel");
            match expected_auth {
                EndpointAuth::Token { ref token } => {
                    assert!(
                        request
                            .headers()
                            .get("x-relay-auth")
                            .is_some_and(|value| value.as_bytes() == token.as_bytes())
                    );
                    assert!(!request.headers().contains_key("proxy-authorization"));
                }
                EndpointAuth::Basic { ref user, ref pass } => {
                    let expected = format!("Basic {}", STANDARD.encode(format!("{user}:{pass}")));
                    assert!(
                        request
                            .headers()
                            .get("proxy-authorization")
                            .is_some_and(|value| value.as_bytes() == expected.as_bytes())
                    );
                    assert!(!request.headers().contains_key("x-relay-auth"));
                }
            }
            Ok(response)
        })
        .await
        .unwrap();
        let Message::Binary(payload) = ws.next().await.unwrap().unwrap() else {
            panic!("binary handshake required");
        };
        let handshake: Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(handshake["host"], "no-dns.invalid");
        assert_eq!(handshake["port"], 8443);
        assert_eq!(handshake["version"], 1);
        assert!(
            handshake["nonce"]
                .as_str()
                .is_some_and(|nonce| !nonce.is_empty())
        );
        assert_eq!(handshake.as_object().unwrap().len(), 4);
        ready_tx.send(()).unwrap();
        if let Some(reply) = reply {
            fake_release.notified().await;
            if delayed_setup {
                sleep(Duration::from_millis(600)).await;
            }
            // A timed-out route can drop the socket before this fixture replies.
            let _ = ws.send(Message::text(reply.to_string())).await;
        }
        assert!(matches!(
            timeout(Duration::from_secs(2), ws.next())
                .await
                .expect("route drops its tunnel"),
            None | Some(Err(_)) | Some(Ok(Message::Close(_)))
        ));
        assert!(
            timeout(Duration::from_millis(30), listener.accept())
                .await
                .is_err(),
            "exactly one connection, without retries"
        );
    });
    let (_dir, client) = Client::new(config());
    {
        // Only the in-memory fixture uses HTTP; persisted endpoint validation stays HTTPS-only.
        let mut config = client.state.config.write().unwrap();
        config.endpoints[0].endpoint = format!("http://{addr}/custom/tunnel");
        config.endpoints[0].auth = auth;
        config.endpoints[0].timeout_ms = 1000;
        config.endpoints[0].max_retries = 5;
    }
    let _connection = seed(&client.state);
    let before = snapshot(&client.state);
    let router = client.router.clone();
    let call = tokio::spawn(async move {
        router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/endpoints/ep_a/route-test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({"host":"no-dns.invalid", "port":8443}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap()
    });
    timeout(Duration::from_secs(2), ready_rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        snapshot(&client.state),
        before,
        "no transient routing or observability changes"
    );
    release.notify_one();
    let response = timeout(Duration::from_secs(2), call)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let report: RouteTestReport = serde_json::from_slice(&bytes).unwrap();
    assert!(report.latency_ms < 1500);
    assert_eq!(snapshot(&client.state), before);
    timeout(Duration::from_secs(3), worker)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snapshot(&client.state), before);
    let marker = client
        .state
        .shared
        .connections
        .register("127.0.0.1:2".into(), "http", "marker.example:443".into())
        .unwrap();
    assert_eq!(
        client
            .state
            .shared
            .connections
            .snapshot()
            .last()
            .unwrap()
            .id,
        2,
        "the diagnostic did not allocate even a transient connection id"
    );
    drop(marker);
    report
}

#[tokio::test]
async fn real_tester_opens_one_tunnel_sends_only_metadata_and_drops_it() {
    for auth in [
        EndpointAuth::Token {
            token: ["local", "ws", "token"].join("-"),
        },
        EndpointAuth::Basic {
            user: "fixture".into(),
            pass: ["local", "ws", "pass"].join("-"),
        },
    ] {
        let report = real_ws_scenario(auth, Some(json!({"ok":true})), false).await;
        assert!(report.ok);
        assert!(report.error.is_none());
    }
}

#[tokio::test]
async fn real_tester_sanitizes_untrusted_worker_failure_fields() {
    for error in ["target".to_string(), "version".into(), untrusted_error()] {
        let report = real_ws_scenario(
            EndpointAuth::Token {
                token: ["local", "ws", "token"].join("-"),
            },
            Some(json!({"ok":false, "error":error, "detail":untrusted_error()})),
            false,
        )
        .await;
        assert!(!report.ok);
        let error = report.error.unwrap();
        assert!(
            !error.contains("relay.example")
                && !error.contains("https://")
                && !error.contains("route-pass")
                && !error.contains("route-token")
        );
    }
}

#[tokio::test]
async fn real_tester_bounds_the_complete_setup_by_endpoint_timeout() {
    let report = real_ws_scenario(
        EndpointAuth::Token {
            token: ["local", "ws", "token"].join("-"),
        },
        Some(json!({"ok":true})),
        true,
    )
    .await;
    assert!(
        !report.ok,
        "separate upgrade and handshake timeouts must not extend the endpoint budget"
    );
    assert!(report.error.unwrap().contains("timed out"));
}

#[tokio::test]
async fn real_tester_times_out_when_the_worker_never_confirms_the_target() {
    let report = real_ws_scenario(
        EndpointAuth::Token {
            token: ["local", "ws", "token"].join("-"),
        },
        None,
        false,
    )
    .await;
    assert!(!report.ok);
    assert!(report.error.unwrap().contains("timed out"));
}

#[tokio::test]
async fn real_tester_does_not_reflect_a_websocket_upgrade_error() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let worker = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            let mut byte = [0; 1];
            stream.read_exact(&mut byte).await.unwrap();
            request.push(byte[0]);
            assert!(request.len() < 4096);
        }
        let body = untrusted_error();
        stream.write_all(format!("HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nX-Untrusted: {}\r\nConnection: close\r\n\r\n{}", body.len(), body, body).as_bytes()).await.unwrap();
    });
    let (_dir, client) = Client::new(config());
    client.state.config.write().unwrap().endpoints[0].endpoint = format!("http://{addr}");
    let _connection = seed(&client.state);
    let before = snapshot(&client.state);
    let (status, body) = client
        .call_json("POST", "/api/endpoints/ep_a/route-test", Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], false);
    let text = body.to_string();
    assert!(
        !text.contains("relay.example")
            && !text.contains("https://")
            && !text.contains("route-pass")
            && !text.contains("route-token")
    );
    assert_eq!(snapshot(&client.state), before);
    timeout(Duration::from_secs(2), worker)
        .await
        .unwrap()
        .unwrap();
}
