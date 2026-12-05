//! Config transfer: export redacts secrets unless explicitly confirmed, and
//! import merges by id without a partial write on a conflict.

mod common;

use axum::http::StatusCode;
use proxy_pool_core::config::{
    BindingConfig, Capability, Config, EndpointAuth, EndpointConfig, PoolConfig, PoolMember,
};
use serde_json::Value;

fn dummy_token() -> String {
    ["dummy", "transfer", "token"].join("-")
}

fn dummy_pass() -> String {
    ["dummy", "transfer", "pass"].join("-")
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

fn basic_endpoint(id: &str, name: &str) -> EndpointConfig {
    EndpointConfig {
        auth: EndpointAuth::Basic {
            user: "alice".into(),
            pass: dummy_pass(),
        },
        ..endpoint(id, name)
    }
}

fn pool(id: &str, name: &str, endpoint: &str) -> PoolConfig {
    PoolConfig {
        id: id.into(),
        name: name.into(),
        members: vec![PoolMember {
            endpoint: endpoint.into(),
            ..PoolMember::default()
        }],
        ..PoolConfig::default()
    }
}

fn binding(client: &str, pool: &str) -> BindingConfig {
    BindingConfig {
        client: client.into(),
        pool_ids: vec![pool.into()],
        allow_legacy_fallback: false,
    }
}

/// A config that carries every secret kind the config can hold.
fn full_config() -> Config {
    let mut config = common::test_config();
    config.web.jwt_secret = Some("cd".repeat(32));
    config.proxy.password_hash = Some(["dummy", "proxy", "hash"].join("-"));
    config.relay.username = "relay-user".into();
    config.relay.token = ["dummy", "relay", "token"].join("-");
    config.relay.password = ["dummy", "relay", "pass"].join("-");
    config.endpoints = vec![
        endpoint("ep_a", "primary"),
        basic_endpoint("ep_b", "secondary"),
    ];
    config.pools = vec![pool("pool_a", "default", "ep_a")];
    config.bindings = vec![binding("http", "pool_a")];
    config
}

#[tokio::test]
async fn export_excludes_secrets_by_default() {
    let password = ["dummy", "export", "password"].join("-");
    let (_dir, client) = common::Client::with_login(full_config(), &password).await;
    let expected = client.state.store().snapshot();

    let (status, text) = client.call("GET", "/api/export").await;
    assert_eq!(status, StatusCode::OK);
    let exported: Config = toml::from_str(&text).expect("the export is a TOML config");

    assert_eq!(exported.endpoints.len(), 2, "the full config is exported");
    for endpoint in &exported.endpoints {
        match &endpoint.auth {
            EndpointAuth::Token { token } => assert!(token.is_empty(), "no token is exported"),
            EndpointAuth::Basic { pass, .. } => assert!(pass.is_empty(), "no pass is exported"),
        }
    }
    assert_eq!(exported.web.password_hash, None);
    assert_eq!(exported.web.jwt_secret, None);
    assert_eq!(exported.proxy.password_hash, None);
    assert!(exported.relay.token.is_empty());
    assert!(exported.relay.password.is_empty());
    assert_eq!(exported.pools, expected.pools, "non-secret data is kept");
    assert_eq!(exported.bindings, expected.bindings);

    for secret in [
        &expected.web.password_hash.clone().expect("a hash"),
        &password,
        &expected.web.jwt_secret.clone().expect("a secret"),
        &expected.proxy.password_hash.clone().expect("a hash"),
        &expected.relay.token,
        &expected.relay.password,
        &dummy_token(),
        &dummy_pass(),
    ] {
        assert!(
            !text.contains(secret.as_str()),
            "a secret must never be in the default export"
        );
    }
}

#[tokio::test]
async fn export_with_secrets_requires_confirmation() {
    let password = ["dummy", "export", "password"].join("-");
    let (_dir, client) = common::Client::with_login(full_config(), &password).await;
    let expected = client.state.store().snapshot();

    let (status, text) = client.call("GET", "/api/export?secrets=true").await;
    assert_eq!(status, StatusCode::OK);
    let exported: Config = toml::from_str(&text).expect("the export is a TOML config");
    assert_eq!(
        exported, expected,
        "an explicit ?secrets=true exports the config unchanged"
    );

    let (status, body) = client
        .call_json("GET", "/api/export?secrets=yes", None)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "bad_request");
}

#[tokio::test]
async fn import_merges_by_id_and_409_on_conflict_without_partial_write() {
    let mut base = common::test_config();
    base.endpoints = vec![endpoint("ep_a", "primary")];
    let (_dir, client) = common::Client::new(base);

    // The body carries global secrets that import must never apply.
    let imported = Config {
        web: proxy_pool_core::config::WebConfig {
            password_hash: Some(["imported", "web", "hash"].join("-")),
            jwt_secret: Some("ef".repeat(32)),
            ..proxy_pool_core::config::WebConfig::default()
        },
        relay: proxy_pool_core::config::RelayConfig {
            token: ["imported", "relay", "token"].join("-"),
            ..proxy_pool_core::config::RelayConfig::default()
        },
        endpoints: vec![endpoint("ep_b", "secondary")],
        pools: vec![pool("pool_b", "imported", "ep_b")],
        bindings: vec![binding("http", "pool_b")],
        ..Config::default()
    };
    let body = toml::to_string_pretty(&imported).expect("the import body serializes");

    let (status, text) = client.call_text("POST", "/api/import", &body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let report: Value = serde_json::from_str(&text).expect("a JSON report");
    assert_eq!(report["imported_endpoints"], 1);
    assert_eq!(report["imported_pools"], 1);
    assert_eq!(report["imported_bindings"], 1);

    let merged = client.state.store().snapshot();
    assert_eq!(merged.endpoints.len(), 2);
    assert_eq!(merged.pools.len(), 1);
    assert_eq!(merged.bindings.len(), 1);
    assert_eq!(
        merged.web.password_hash, None,
        "the global web secret is not imported"
    );
    assert_eq!(merged.relay.token, "", "the relay secret is not imported");
    assert_eq!(
        Config::load(&client.state.config_path).expect("the config is valid"),
        merged,
        "the merge is persisted"
    );

    // A conflicting id refuses the whole import: ep_new must not be written.
    let conflicting = Config {
        endpoints: vec![endpoint("ep_a", "duplicate"), endpoint("ep_new", "new")],
        ..Config::default()
    };
    let body = toml::to_string_pretty(&conflicting).expect("the body serializes");
    let before = client.state.store().snapshot();
    let (status, text) = client.call_text("POST", "/api/import", &body).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        text.contains("ep_a"),
        "the conflict names the existing id: {text}"
    );
    assert_eq!(
        client.state.store().snapshot(),
        before,
        "a 409 leaves memory unchanged"
    );
    assert!(
        client
            .state
            .store()
            .snapshot()
            .endpoints
            .iter()
            .all(|endpoint| endpoint.id != "ep_new"),
        "no part of the refused import is written"
    );
    assert_eq!(
        Config::load(&client.state.config_path).expect("the config is valid"),
        before,
        "a 409 leaves the config file unchanged"
    );

    // A malformed body is a 400 and never echoes the submitted secret.
    let bad = format!(
        "[[endpoints]]\nid = \"ep_x\"\nauth = {{ token = {} }}\n",
        dummy_token()
    );
    let (status, text) = client.call_text("POST", "/api/import", &bad).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        !text.contains(&dummy_token()),
        "a parse error never echoes the body: {text}"
    );
}
