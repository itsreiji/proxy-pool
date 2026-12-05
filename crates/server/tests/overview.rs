//! The overview and settings read models: traffic totals match the shared
//! stats, and settings never carries a secret value.

mod common;

use axum::http::StatusCode;
use proxy_pool_core::config::{Capability, EndpointAuth, EndpointConfig};
use serde_json::Value;

fn dummy_token() -> String {
    ["dummy", "overview", "token"].join("-")
}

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

#[tokio::test]
async fn overview_totals_match_stats() {
    let mut config = common::test_config();
    config.endpoints = vec![endpoint("ep_a", "primary"), endpoint("ep_b", "secondary")];
    let (_dir, client) = common::Client::new(config);

    let stats_a = client
        .state
        .shared
        .stats
        .get("ep_a")
        .expect("stats exist for ep_a");
    stats_a.begin();
    stats_a.record_success(10);
    stats_a.end();
    let stats_b = client
        .state
        .shared
        .stats
        .get("ep_b")
        .expect("stats exist for ep_b");
    stats_b.begin();
    stats_b.record_failure();

    let (status, overview) = client.call_json("GET", "/api/overview", None).await;
    assert_eq!(status, StatusCode::OK);

    let totals = &overview["totals"];
    assert_eq!(totals["attempts"], stats_a.attempts() + stats_b.attempts());
    assert_eq!(
        totals["successes"],
        stats_a.successes() + stats_b.successes()
    );
    assert_eq!(totals["failures"], stats_a.failures() + stats_b.failures());
    assert_eq!(
        totals["in_flight"],
        stats_a.in_flight() + stats_b.in_flight()
    );
    assert_eq!(
        totals["latency_ms"], 10,
        "the totals average the endpoint latency samples"
    );
    assert_eq!(totals["attempts"], 2);
    assert_eq!(totals["in_flight"], 1);

    let generated_at = overview["generated_at"].as_str().expect("a timestamp");
    assert!(generated_at.ends_with('Z'), "{generated_at}");

    let endpoints = overview["endpoints"].as_array().expect("endpoint rows");
    assert_eq!(endpoints.len(), 2);
    let row = endpoints
        .iter()
        .find(|row| row["id"] == "ep_b")
        .expect("the second endpoint");
    assert_eq!(row["attempts"], 1);
    assert_eq!(row["failures"], 1);
    assert_eq!(row["successes"], 0);
    assert_eq!(row["in_flight"], 1);
    assert_eq!(row["latency_ms"], Value::Null);
    let row = endpoints
        .iter()
        .find(|row| row["id"] == "ep_a")
        .expect("the first endpoint");
    assert_eq!(row["latency_ms"], 10);
    assert_eq!(row["hasToken"], true);
}

#[tokio::test]
async fn settings_never_returns_secrets() {
    let password = ["dummy", "web", "password"].join("-");
    let proxy_hash = ["dummy", "proxy", "hash"].join("-");
    let jwt_secret = "ab".repeat(32);
    let relay_token = ["dummy", "relay", "token"].join("-");
    let relay_pass = ["dummy", "relay", "pass"].join("-");
    let endpoint_token = dummy_token();

    let mut config = common::test_config();
    config.web.username = "operator".into();
    config.web.jwt_secret = Some(jwt_secret.clone());
    config.proxy.password_hash = Some(proxy_hash.clone());
    config.relay.username = "relay-user".into();
    config.relay.token = relay_token.clone();
    config.relay.password = relay_pass.clone();
    config.endpoints = vec![endpoint("ep_a", "primary")];
    let (_dir, client) = common::Client::with_login(config, &password).await;
    let web_hash = client
        .state
        .store()
        .snapshot()
        .web
        .password_hash
        .expect("the login configured a hash");

    let (status, text) = client.call("GET", "/api/settings").await;
    assert_eq!(status, StatusCode::OK);
    let settings: Value = serde_json::from_str(&text).expect("a JSON body");

    assert_eq!(settings["version"], client.state.version);
    assert!(
        settings["log_level"]
            .as_str()
            .is_some_and(|level| !level.is_empty()),
        "the log level is displayed"
    );
    assert_eq!(settings["web"]["bind"], "127.0.0.1:0");
    assert_eq!(settings["web"]["username"], "operator");
    assert_eq!(settings["web"]["has_password"], true);
    assert_eq!(settings["proxy"]["has_password"], true);
    assert_eq!(settings["proxy"]["http"], true);
    assert_eq!(settings["relay"]["has_token"], true);
    assert_eq!(settings["relay"]["has_pass"], true);

    for secret in [
        &web_hash,
        &password,
        &proxy_hash,
        &jwt_secret,
        &relay_token,
        &relay_pass,
        &endpoint_token,
    ] {
        assert!(
            !text.contains(secret.as_str()),
            "a secret value must never be returned"
        );
    }
    assert!(!text.contains("password_hash"));
    assert!(!text.contains("jwt_secret"));
}
