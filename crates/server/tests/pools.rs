//! The pools API: create with member references, bound-pool deletion, and the
//! bounded fan-out test.
//!
//! Every credential is a dummy value built at runtime and every listener is
//! loopback.

mod common;

use std::time::Duration;

use axum::http::StatusCode;
use proxy_pool_core::{
    config::{
        BindingConfig, Capability, Config, EndpointAuth, EndpointConfig, PoolConfig, PoolMember,
    },
    health::HealthStatus,
};
use serde_json::{Value, json};

fn dummy_token() -> String {
    ["dummy", "pool", "token"].join("-")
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

fn pool(id: &str, name: &str, members: &[&str]) -> PoolConfig {
    PoolConfig {
        id: id.into(),
        name: name.into(),
        members: members
            .iter()
            .map(|endpoint| PoolMember {
                endpoint: (*endpoint).into(),
                ..PoolMember::default()
            })
            .collect(),
        ..PoolConfig::default()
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

fn pool_payload(name: &str, members: Value) -> Value {
    json!({
        "name": name,
        "strategy": "round-robin",
        "sticky_window_minutes": 30,
        "members": members,
        "enabled": true,
    })
}

#[tokio::test]
async fn pool_member_must_reference_an_existing_endpoint() {
    let (_dir, client) = common::Client::new(config_with(
        vec![endpoint("ep_a", "primary")],
        vec![],
        vec![],
    ));

    let (status, body) = client
        .call_json(
            "POST",
            "/api/pools",
            Some(pool_payload(
                "default",
                json!([{ "endpoint_id": "ep_missing", "enabled": true, "weight": 1 }]),
            )),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "bad_request");
    let message = body["message"].as_str().expect("a message");
    assert!(
        message.contains("ep_missing"),
        "the reason names the member: {message}"
    );
    assert!(
        client.state.store().snapshot().pools.is_empty(),
        "a rejected create changes nothing"
    );

    let (status, created) = client
        .call_json(
            "POST",
            "/api/pools",
            Some(pool_payload(
                "default",
                json!([{ "endpoint_id": "ep_a", "enabled": true, "weight": 2 }]),
            )),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let id = created["id"].as_str().expect("a pool id");
    assert!(id.starts_with("pool_"), "a registry id: {id}");
    assert_eq!(created["members"][0]["endpoint_name"], "primary");
    assert_eq!(created["members"][0]["weight"], 2);
    assert_eq!(created["strategy"], "round-robin");

    let (status, pools) = client.call_json("GET", "/api/pools", None).await;
    assert_eq!(status, StatusCode::OK);
    let pools = pools.as_array().expect("a list of pools");
    assert_eq!(pools.len(), 1);
    assert_eq!(
        pools[0]["members"][0]["endpoint_name"], "primary",
        "the member name is resolved from the registry"
    );

    let (status, body) = client
        .call_json(
            "POST",
            "/api/pools",
            Some(pool_payload(
                "DEFAULT",
                json!([{ "endpoint_id": "ep_a", "enabled": true, "weight": 1 }]),
            )),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "conflict");
    assert_eq!(
        client.state.store().snapshot().pools.len(),
        1,
        "the duplicate name changed nothing"
    );
}

#[tokio::test]
async fn delete_pool_is_409_while_bound() {
    let binding = BindingConfig {
        client: "*".into(),
        pool_ids: vec!["pool_a".into()],
        allow_legacy_fallback: false,
    };
    let (_dir, client) = common::Client::new(config_with(
        vec![endpoint("ep_a", "primary")],
        vec![pool("pool_a", "default", &["ep_a"])],
        vec![binding],
    ));
    let before = Config::load(&client.state.config_path).expect("the config is valid");

    let (status, body) = client.call_json("DELETE", "/api/pools/pool_a", None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "conflict");
    let message = body["message"].as_str().expect("a message");
    assert!(
        message.contains("pool_a") && message.contains("'*'"),
        "the reason names the pool and the bound client: {message}"
    );
    assert_eq!(
        client.state.store().snapshot().pools.len(),
        1,
        "nothing is deleted"
    );
    assert_eq!(
        Config::load(&client.state.config_path).expect("the config is valid"),
        before,
        "a 409 leaves the config file unchanged"
    );

    client
        .state
        .store()
        .mutate(|config| {
            config.bindings.clear();
            Ok(())
        })
        .expect("the binding is removed");
    let (status, _) = client.call_json("DELETE", "/api/pools/pool_a", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(client.state.store().snapshot().pools.is_empty());

    let (status, _) = client.call_json("DELETE", "/api/pools/pool_a", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn pool_test_reports_each_member_without_touching_health() {
    let refusing_a = common::refusing_server().await;
    let refusing_b = common::refusing_server().await;
    let mut first = endpoint("ep_a", "primary");
    first.endpoint = format!("https://{}", refusing_a.addr);
    first.timeout_ms = 1000;
    let mut second = endpoint("ep_b", "secondary");
    second.endpoint = format!("https://{}", refusing_b.addr);
    second.timeout_ms = 1000;
    let mut pool_a = pool("pool_a", "default", &["ep_a", "ep_b"]);
    pool_a.members[1].enabled = false;
    let (_dir, client) =
        common::Client::new(config_with(vec![first, second], vec![pool_a], vec![]));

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
        .call_json("POST", "/api/pools/pool_a/test", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let members = report["members"].as_array().expect("per-member rows");
    assert_eq!(members.len(), 2);
    assert_eq!(members[0]["endpoint_id"], "ep_a");
    assert_eq!(members[0]["endpoint_name"], "primary");
    assert_eq!(members[0]["status"], "dead", "nothing listens on the port");
    assert!(
        members[0]["latency_ms"].as_u64().is_some(),
        "the latency is measured"
    );
    let error = members[0]["error"].as_str().expect("an error text");
    assert!(!error.is_empty());
    assert!(
        !error.contains(&dummy_token()),
        "the error never carries a credential"
    );
    assert!(
        !error.contains(&refusing_a.addr.ip().to_string()),
        "the error never carries the endpoint url"
    );
    assert_eq!(members[1]["endpoint_id"], "ep_b");
    assert_eq!(
        members[1]["status"], "skipped",
        "a disabled member is not probed"
    );
    assert_eq!(members[1]["latency_ms"], Value::Null);

    assert_eq!(
        client.state.shared.health.snapshot("ep_a"),
        Some(before),
        "a manual pool test never writes routing health"
    );
    assert_eq!(
        client.state.shared.health.status("ep_b"),
        HealthStatus::Unknown,
        "the skipped member is untouched"
    );

    let (status, _) = client
        .call_json("POST", "/api/pools/pool_missing/test", None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
