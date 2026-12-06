//! The bindings API: accepted client keys, pool references, ordered replace and
//! persistence.

mod common;

use axum::http::StatusCode;
use proxy_pool_core::config::{
    BindingConfig, Capability, Config, EndpointAuth, EndpointConfig, PoolConfig, PoolMember,
};
use serde_json::json;

fn endpoint(id: &str) -> EndpointConfig {
    EndpointConfig {
        id: id.into(),
        name: id.into(),
        endpoint: "https://relay.example".into(),
        capabilities: vec![Capability::Tunnel],
        auth: EndpointAuth::Token {
            token: ["dummy", "binding", "token"].join("-"),
        },
        ..EndpointConfig::default()
    }
}

fn pool(id: &str, name: &str) -> PoolConfig {
    PoolConfig {
        id: id.into(),
        name: name.into(),
        members: vec![PoolMember {
            endpoint: "ep_a".into(),
            ..PoolMember::default()
        }],
        ..PoolConfig::default()
    }
}

fn config_with(pools: Vec<PoolConfig>, bindings: Vec<BindingConfig>) -> Config {
    let mut config = common::test_config();
    config.endpoints = vec![endpoint("ep_a")];
    config.pools = pools;
    config.bindings = bindings;
    config
}

#[tokio::test]
async fn every_listener_id_is_accepted_as_a_binding_client() {
    let (_dir, client) = common::Client::new(config_with(vec![pool("pool_a", "first")], vec![]));
    for listener in ["http", "https", "socks5"] {
        let (status, body) = client
            .call_json(
                "PUT",
                &format!("/api/bindings/{listener}"),
                Some(json!({ "pool_ids": ["pool_a"], "allow_legacy_fallback": false })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{listener}");
        assert_eq!(body["client"], listener);
        let saved = Config::load(&client.state.config_path).expect("valid saved config");
        assert!(
            saved
                .bindings
                .iter()
                .any(|binding| binding.client == listener)
        );

        let (status, _) = client
            .call_json("DELETE", &format!("/api/bindings/{listener}"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{listener}");
    }
}

#[tokio::test]
async fn binding_rejects_unknown_client_and_pool() {
    let (_dir, client) = common::Client::new(config_with(vec![pool("pool_a", "first")], vec![]));

    let (status, body) = client
        .call_json(
            "PUT",
            "/api/bindings/ftp",
            Some(json!({ "pool_ids": ["pool_a"], "allow_legacy_fallback": false })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "bad_request");
    let message = body["message"].as_str().expect("a message");
    assert!(
        ["'*'", "'http'", "'https'", "'socks5'"]
            .iter()
            .all(|client| message.contains(client)),
        "the message names the accepted set: {message}"
    );
    assert!(
        client.state.store().snapshot().bindings.is_empty(),
        "a rejected binding changes nothing"
    );

    let (status, body) = client
        .call_json(
            "PUT",
            "/api/bindings/http",
            Some(json!({ "pool_ids": ["pool_missing"], "allow_legacy_fallback": false })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "bad_request");
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|message| message.contains("pool_missing")),
        "the reason names the pool: {body}"
    );
    assert!(client.state.store().snapshot().bindings.is_empty());
}

#[tokio::test]
async fn binding_replace_is_ordered_and_persisted() {
    let (_dir, client) = common::Client::new(config_with(
        vec![pool("pool_a", "first"), pool("pool_b", "second")],
        vec![],
    ));

    let (status, created) = client
        .call_json(
            "PUT",
            "/api/bindings/http",
            Some(json!({ "pool_ids": ["pool_b", "pool_a"], "allow_legacy_fallback": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(created["client"], "http");
    assert_eq!(created["pool_ids"], json!(["pool_b", "pool_a"]));
    assert_eq!(created["allow_legacy_fallback"], true);
    let saved = Config::load(&client.state.config_path).expect("the config is valid");
    assert_eq!(
        saved.bindings[0].pool_ids,
        ["pool_b", "pool_a"],
        "the order is the request's and it is persisted"
    );

    let (status, _) = client
        .call_json(
            "PUT",
            "/api/bindings/http",
            Some(json!({ "pool_ids": ["pool_a"], "allow_legacy_fallback": false })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let saved = Config::load(&client.state.config_path).expect("the config is valid");
    assert_eq!(saved.bindings.len(), 1, "a replace does not duplicate");
    assert_eq!(saved.bindings[0].pool_ids, ["pool_a"]);

    let (status, _) = client
        .call_json(
            "PUT",
            "/api/bindings/*",
            Some(json!({ "pool_ids": ["pool_b"], "allow_legacy_fallback": false })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "the wildcard client is accepted");

    let (status, list) = client.call_json("GET", "/api/bindings", None).await;
    assert_eq!(status, StatusCode::OK);
    let clients: Vec<&str> = list
        .as_array()
        .expect("a list of bindings")
        .iter()
        .map(|binding| binding["client"].as_str().expect("a client"))
        .collect();
    assert_eq!(clients, ["*", "http"], "the list is ordered by client");

    let (status, _) = client.call_json("DELETE", "/api/bindings/http", None).await;
    assert_eq!(status, StatusCode::OK);
    let saved = Config::load(&client.state.config_path).expect("the config is valid");
    assert_eq!(saved.bindings.len(), 1);
    assert_eq!(saved.bindings[0].client, "*");

    let (status, _) = client.call_json("DELETE", "/api/bindings/http", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn binding_rejects_a_duplicate_pool() {
    let (_dir, client) = common::Client::new(config_with(vec![pool("pool_a", "first")], vec![]));
    let (status, body) = client
        .call_json(
            "PUT",
            "/api/bindings/http",
            Some(json!({ "pool_ids": ["pool_a", "pool_a"], "allow_legacy_fallback": false })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "bad_request");
}
