mod common;

use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use axum::http::StatusCode;
use proxy_pool_core::{
    auth::hash_password,
    config::{Capability, EndpointAuth, EndpointConfig, PoolConfig, PoolMember},
    observability::LogLevel,
};
use serde_json::{Value, json};

fn endpoint(id: &str, name: &str) -> EndpointConfig {
    EndpointConfig {
        id: id.into(),
        name: name.into(),
        endpoint: "https://relay.example".into(),
        capabilities: vec![Capability::Tunnel],
        auth: EndpointAuth::Token {
            token: ["dummy", "observability", "token"].join("-"),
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
            .map(|id| PoolMember {
                endpoint: (*id).into(),
                ..PoolMember::default()
            })
            .collect(),
        ..PoolConfig::default()
    }
}

fn traffic_row(route: &str, kind: &str, id: Option<&str>, counters: [u64; 8]) -> Value {
    json!({
        "route": route,
        "kind": kind,
        "id": id,
        "upload_bytes": counters[0],
        "download_bytes": counters[1],
        "attempts": counters[2],
        "known_upload_attempts": counters[3],
        "complete_download_attempts": counters[4],
        "send_failures": counters[5],
        "cancelled_downloads": counters[6],
        "download_errors": counters[7],
    })
}

#[tokio::test]
async fn connections_are_listed_and_drop_removes_them() {
    let (_dir, client) = common::Client::new(common::test_config());
    let handle = client
        .state
        .shared
        .connections
        .register("127.0.0.1:1".into(), "http", "example.com:443".into())
        .unwrap();
    let pending = client
        .state
        .shared
        .connections
        .register("127.0.0.1:2".into(), "socks5", "[::1]:80".into())
        .unwrap();
    handle.set_route(Some("pool_a".into()), Some("ep_a".into()));
    handle.set_active();
    handle.counters().add_up(11);
    handle.counters().add_down(23);

    let (status, rows) = client.call_json("GET", "/api/connections", None).await;
    assert_eq!(status, StatusCode::OK);
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows[0]["id"].as_u64().unwrap() < rows[1]["id"].as_u64().unwrap());
    assert_eq!(rows[0].as_object().unwrap().len(), 10);
    assert_eq!(rows[0]["client"], "127.0.0.1:1");
    assert_eq!(rows[0]["listener"], "http");
    assert_eq!(rows[0]["target"], "example.com:443");
    assert_eq!(rows[0]["pool"], "pool_a");
    assert_eq!(rows[0]["endpoint"], "ep_a");
    assert_eq!(rows[0]["state"], "active");
    assert_eq!(rows[0]["up_bytes"], 11);
    assert_eq!(rows[0]["down_bytes"], 23);
    assert!(rows[0]["duration_ms"].is_u64());
    assert_eq!(rows[1]["state"], "connecting");
    assert!(rows[1]["pool"].is_null());
    assert!(rows[1]["endpoint"].is_null());
    drop(handle);
    let (_, rows) = client.call_json("GET", "/api/connections", None).await;
    assert_eq!(rows.as_array().unwrap().len(), 1);
    drop(pending);
    let (_, rows) = client.call_json("GET", "/api/connections", None).await;
    assert_eq!(rows, json!([]));
}

#[tokio::test]
async fn logs_filter_by_minimum_level_newest_first() {
    let (_dir, client) = common::Client::new(common::test_config());
    let before = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis();
    for (level, message) in [
        (LogLevel::Trace, "trace line"),
        (LogLevel::Debug, "debug line"),
        (LogLevel::Warn, "warn line"),
        (LogLevel::Error, "error line"),
        (LogLevel::Info, "info line"),
    ] {
        client.state.shared.logs.push(level, "test", message);
    }
    for (query, expected) in [
        (
            "",
            vec![
                "info line",
                "error line",
                "warn line",
                "debug line",
                "trace line",
            ],
        ),
        (
            "?level=trace",
            vec![
                "info line",
                "error line",
                "warn line",
                "debug line",
                "trace line",
            ],
        ),
        (
            "?level=DEBUG",
            vec!["info line", "error line", "warn line", "debug line"],
        ),
        ("?level=info", vec!["info line", "error line", "warn line"]),
        ("?level=warn", vec!["error line", "warn line"]),
        ("?level=error", vec!["error line"]),
        ("?level=warn&limit=1", vec!["error line"]),
    ] {
        let (status, rows) = client
            .call_json("GET", &format!("/api/logs{query}"), None)
            .await;
        assert_eq!(status, StatusCode::OK);
        let rows = rows.as_array().unwrap();
        let messages: Vec<_> = rows
            .iter()
            .map(|row| row["message"].as_str().unwrap())
            .collect();
        assert_eq!(messages, expected);
        for row in rows {
            assert_eq!(row.as_object().unwrap().len(), 4);
            assert_eq!(row["target"], "test");
            assert_eq!(
                row["level"],
                row["message"].as_str().unwrap().split(' ').next().unwrap()
            );
            assert!(u128::from(row["timestamp_ms"].as_u64().unwrap()) >= before);
        }
    }
}

#[tokio::test]
async fn logs_default_to_200_and_clamp_limits_to_one_through_1000() {
    let (_dir, client) = common::Client::new(common::test_config());
    for i in 0..1005 {
        client
            .state
            .shared
            .logs
            .push(LogLevel::Info, "test", &format!("line {i}"));
    }
    for (query, count, oldest) in [
        ("", 200, "line 805"),
        ("?limit=0", 1, "line 1004"),
        ("?limit=1", 1, "line 1004"),
        ("?limit=2", 2, "line 1003"),
        ("?limit=1000", 1000, "line 5"),
        ("?limit=1001", 1000, "line 5"),
        ("?limit=18446744073709551615", 1000, "line 5"),
    ] {
        let (status, rows) = client
            .call_json("GET", &format!("/api/logs{query}"), None)
            .await;
        assert_eq!(status, StatusCode::OK);
        let rows = rows.as_array().unwrap();
        assert_eq!(rows.len(), count);
        assert_eq!(rows[0]["message"], "line 1004");
        assert_eq!(rows.last().unwrap()["message"], oldest);
    }
}

#[tokio::test]
async fn invalid_log_queries_return_non_reflecting_400_envelopes() {
    let (_dir, client) = common::Client::new(common::test_config());
    let private_value = ["private", "query", "value"].join("-");
    for path in ["/api/logs", "/api/logs/download"] {
        for query in [
            format!("level={private_value}"),
            "level=".into(),
            "level=warning".into(),
            "level=info&level=error".into(),
        ] {
            let (status, headers, text) = client
                .call_response("GET", &format!("{path}?{query}"), &[])
                .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(
                headers["content-type"]
                    .to_str()
                    .unwrap()
                    .starts_with("application/json")
            );
            assert!(!headers.contains_key("content-disposition"));
            assert!(
                !text.contains(&private_value),
                "submitted values must not be reflected"
            );
            let error: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(error["error"], "bad_request");
            assert!(error["message"].is_string());
            assert_eq!(error.as_object().unwrap().len(), 2);
        }
    }
    for query in [
        format!("limit={private_value}"),
        "limit=".into(),
        "limit=-1".into(),
        "limit=1.5".into(),
        "limit=18446744073709551616".into(),
        "limit=1&limit=2".into(),
    ] {
        let (status, text) = client.call("GET", &format!("/api/logs?{query}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            !text.contains(&private_value),
            "submitted values must not be reflected"
        );
        let error: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(error["error"], "bad_request");
        assert_eq!(error.as_object().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn log_download_is_a_chronological_escaped_redacted_attachment() {
    let mut config = common::test_config();
    config.endpoints = vec![endpoint("ep_a", "primary")];
    let secret = match &config.endpoints[0].auth {
        EndpointAuth::Token { token } => token.clone(),
        _ => unreachable!(),
    };
    let (_dir, client) = common::Client::new(config);
    for i in 0..205 {
        client
            .state
            .shared
            .logs
            .push(LogLevel::Info, "test", &format!("line {i}"));
    }
    client.state.shared.logs.push(
        LogLevel::Warn,
        &format!("test\r\n{secret}"),
        &format!("first\nsecond\r{secret}"),
    );
    client
        .state
        .shared
        .logs
        .push(LogLevel::Error, "test", "last error");

    let (status, headers, text) = client.call_response("GET", "/api/logs/download", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "text/plain; charset=utf-8");
    let disposition = headers["content-disposition"].to_str().unwrap();
    assert!(disposition.starts_with("attachment;"));
    assert!(disposition.contains("logs.txt"));
    assert_eq!(text.lines().count(), 207);
    assert!(text.lines().next().unwrap().ends_with("info test line 0"));
    assert!(
        text.lines()
            .last()
            .unwrap()
            .ends_with("error test last error")
    );
    assert!(text.contains("warn test\\r\\n[redacted] first\\nsecond\\r[redacted]\n"));
    assert!(
        !text.contains(&secret),
        "downloads must not contain configured secrets"
    );
    let (status, _, text) = client
        .call_response("GET", "/api/logs/download?level=WARN", &[])
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text.lines().count(), 2);
    assert!(
        text.lines()
            .next()
            .unwrap()
            .contains("warn test\\r\\n[redacted]")
    );
    assert!(
        text.lines()
            .last()
            .unwrap()
            .ends_with("error test last error")
    );
    let (_, rows) = client.call_json("GET", "/api/logs?level=warn", None).await;
    assert!(
        rows[1]["target"] == "test\r\n[redacted]"
            && rows[1]["message"] == "first\nsecond\r[redacted]",
        "JSON logs must mask configured values in both target and message"
    );
    assert!(
        !rows.to_string().contains(&secret),
        "JSON logs must not contain configured secrets"
    );
}

#[tokio::test]
async fn observability_routes_use_the_existing_session_guard() {
    let mut config = common::test_config();
    config.web.password_hash = Some(hash_password(&["dummy", "login", "pass"].join("-")).unwrap());
    let (_dir, client) = common::Client::new(config);
    client
        .state
        .shared
        .logs
        .push(LogLevel::Error, "test", "protected log");
    let _handle = client
        .state
        .shared
        .connections
        .register("127.0.0.1:1".into(), "http", "example.com:443".into())
        .unwrap();
    let (token, _) = client.state.auth.issue(SystemTime::now()).unwrap();
    let cookie = format!("pp_session={token}");
    let invalid_cookie = "pp_session=invalid-session";
    let bearer = format!("Bearer {token}");
    for path in [
        "/api/overview",
        "/api/connections",
        "/api/logs",
        "/api/logs/download",
        "/api/logs?level=invalid",
        "/api/logs/download?level=invalid",
    ] {
        for headers in [
            vec![],
            vec![("cookie", invalid_cookie)],
            vec![("authorization", bearer.as_str())],
        ] {
            let (status, response_headers, text) =
                client.call_response("GET", path, &headers).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            assert!(!response_headers.contains_key("content-disposition"));
            let error: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(error["error"], "unauthorized");
            assert!(!text.contains("protected log"));
            assert!(!text.contains("example.com"));
            assert!(
                !text.contains(&token),
                "auth responses must not echo session tokens"
            );
        }
    }
    for path in [
        "/api/overview",
        "/api/connections",
        "/api/logs",
        "/api/logs/download",
    ] {
        let (status, _, _) = client
            .call_response("GET", path, &[("cookie", &cookie)])
            .await;
        assert_eq!(status, StatusCode::OK);
    }
}

#[tokio::test]
async fn empty_observability_reads_have_honest_empty_and_zero_states() {
    let (_dir, client) = common::Client::new(common::test_config());
    for path in ["/api/connections", "/api/logs?level=error"] {
        let (status, rows) = client.call_json("GET", path, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(rows, json!([]));
    }
    let (status, _, text) = client.call_response("GET", "/api/logs/download", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(text.is_empty());
    let (_, overview) = client.call_json("GET", "/api/overview", None).await;
    assert_eq!(
        overview["routes"],
        json!([
            traffic_row("Overall", "overall", None, [0; 8]),
            traffic_row("Direct", "direct", None, [0; 8]),
        ])
    );
}

#[tokio::test]
async fn overview_routes_add_up() {
    let mut config = common::test_config();
    config.endpoints = vec![endpoint("ep_b", "secondary"), endpoint("ep_a", "primary")];
    config.pools = vec![
        pool("pool_z", "idle", &["ep_a"]),
        pool("pool_a", "active", &["ep_a", "ep_b"]),
    ];
    let (_dir, client) = common::Client::new(config);
    let shared = &client.state.shared;
    let success = shared.attempt(shared.stats.get("ep_a"), Some("pool_a"));
    success.begin();
    success.success(10);
    success.add_upload(11);
    success.add_download(13);
    success.record_known_upload();
    success.record_complete_download();
    success.end();
    let failure = shared.attempt(shared.stats.get("ep_b"), Some("pool_a"));
    failure.begin();
    failure.failure();
    failure.add_upload(17);
    failure.add_download(19);
    failure.record_send_failure();
    failure.record_cancelled_download();
    failure.record_download_error();
    failure.end();

    let (status, overview) = client.call_json("GET", "/api/overview", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        overview["routes"],
        json!([
            traffic_row("Overall", "overall", None, [28, 32, 2, 1, 1, 1, 1, 1]),
            traffic_row(
                "Pool active",
                "pool",
                Some("pool_a"),
                [28, 32, 2, 1, 1, 1, 1, 1]
            ),
            traffic_row("Pool idle", "pool", Some("pool_z"), [0; 8]),
            traffic_row("Direct", "direct", None, [0; 8]),
            traffic_row(
                "secondary",
                "endpoint",
                Some("ep_b"),
                [17, 19, 1, 0, 0, 1, 1, 1]
            ),
            traffic_row(
                "primary",
                "endpoint",
                Some("ep_a"),
                [11, 13, 1, 1, 1, 0, 0, 0]
            ),
        ])
    );
    assert_eq!(overview["totals"]["attempts"], 2);
    assert_eq!(overview["totals"]["successes"], 1);
    assert_eq!(overview["totals"]["failures"], 1);
    assert_eq!(overview["endpoints"][0]["id"], "ep_b");
}

#[tokio::test]
async fn shared_endpoints_and_direct_traffic_are_distinct_cuts() {
    let mut config = common::test_config();
    config.endpoints = vec![endpoint("ep_a", "shared")];
    config.pools = vec![
        pool("pool_b", "second", &["ep_a"]),
        pool("pool_a", "first", &["ep_a"]),
    ];
    let (_dir, client) = common::Client::new(config);
    let shared = &client.state.shared;
    for (pool, upload, download) in [
        (Some("pool_a"), 2, 3),
        (Some("pool_b"), 5, 7),
        (None, 11, 13),
    ] {
        let attempt = shared.attempt(pool.and_then(|_| shared.stats.get("ep_a")), pool);
        attempt.begin();
        attempt.success(1);
        attempt.add_upload(upload);
        attempt.add_download(download);
        attempt.end();
    }
    let (_, overview) = client.call_json("GET", "/api/overview", None).await;
    assert_eq!(
        overview["routes"],
        json!([
            traffic_row("Overall", "overall", None, [18, 23, 3, 0, 0, 0, 0, 0]),
            traffic_row(
                "Pool first",
                "pool",
                Some("pool_a"),
                [2, 3, 1, 0, 0, 0, 0, 0]
            ),
            traffic_row(
                "Pool second",
                "pool",
                Some("pool_b"),
                [5, 7, 1, 0, 0, 0, 0, 0]
            ),
            traffic_row("Direct", "direct", None, [11, 13, 1, 0, 0, 0, 0, 0]),
            traffic_row(
                "shared",
                "endpoint",
                Some("ep_a"),
                [7, 10, 2, 0, 0, 0, 0, 0]
            ),
        ])
    );
    assert_eq!(
        overview["totals"]["attempts"], 2,
        "the existing endpoint totals remain an independent read model"
    );
}

#[tokio::test]
async fn removed_endpoints_and_pools_keep_their_traffic_rows() {
    let mut config = common::test_config();
    config.endpoints = vec![endpoint("ep_a", "primary")];
    config.pools = vec![pool("pool_old", "old name", &["ep_a"])];
    let (_dir, client) = common::Client::new(config);
    let shared = &client.state.shared;
    let attempt = shared.attempt(shared.stats.get("ep_a"), Some("pool_old"));
    attempt.begin();
    attempt.failure();
    attempt.add_upload(3);
    attempt.end();
    shared
        .stats
        .get_or_create("ep_z_gone")
        .traffic()
        .add_download(7);
    shared
        .stats
        .get_or_create("ep_b_gone")
        .traffic()
        .add_download(5);
    client
        .state
        .store()
        .mutate(|config| {
            config.pools.clear();
            config.endpoints.clear();
            Ok(())
        })
        .unwrap();
    let (_, overview) = client.call_json("GET", "/api/overview", None).await;
    assert_eq!(
        overview["routes"],
        json!([
            traffic_row("Overall", "overall", None, [3, 0, 1, 0, 0, 0, 0, 0]),
            traffic_row(
                "Pool pool_old",
                "pool",
                Some("pool_old"),
                [3, 0, 1, 0, 0, 0, 0, 0]
            ),
            traffic_row("Direct", "direct", None, [0; 8]),
            traffic_row(
                "Removed ep_a",
                "removed",
                Some("ep_a"),
                [3, 0, 1, 0, 0, 0, 0, 0]
            ),
            traffic_row(
                "Removed ep_b_gone",
                "removed",
                Some("ep_b_gone"),
                [0, 5, 0, 0, 0, 0, 0, 0]
            ),
            traffic_row(
                "Removed ep_z_gone",
                "removed",
                Some("ep_z_gone"),
                [0, 7, 0, 0, 0, 0, 0, 0]
            ),
        ])
    );
    assert_eq!(overview["endpoints"], json!([]));
    assert_eq!(overview["totals"]["attempts"], 1);
    let (_, again) = client.call_json("GET", "/api/overview", None).await;
    assert_eq!(overview["routes"], again["routes"]);
}

#[tokio::test]
async fn runtime_added_idle_rows_are_visible_without_being_retained() {
    let (_dir, client) = common::Client::new(common::test_config());
    client
        .state
        .store()
        .mutate(|config| {
            config.endpoints.push(endpoint("ep_new", "new endpoint"));
            config.pools.push(pool("pool_new", "new pool", &["ep_new"]));
            Ok(())
        })
        .unwrap();
    for _ in 0..3 {
        let (status, overview) = client.call_json("GET", "/api/overview", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            overview["routes"],
            json!([
                traffic_row("Overall", "overall", None, [0; 8]),
                traffic_row("Pool new pool", "pool", Some("pool_new"), [0; 8]),
                traffic_row("Direct", "direct", None, [0; 8]),
                traffic_row("new endpoint", "endpoint", Some("ep_new"), [0; 8]),
            ])
        );
        assert!(
            client.state.shared.stats.iter().is_empty(),
            "overview must not create endpoint stats for an idle configured id"
        );
        assert!(
            client.state.shared.pool_snapshots().is_empty(),
            "overview must not create pool counters for an idle configured id"
        );
    }
    client
        .state
        .store()
        .mutate(|config| {
            config.pools.clear();
            config.endpoints.clear();
            Ok(())
        })
        .unwrap();
    let (_, overview) = client.call_json("GET", "/api/overview", None).await;
    assert_eq!(
        overview["routes"],
        json!([
            traffic_row("Overall", "overall", None, [0; 8]),
            traffic_row("Direct", "direct", None, [0; 8]),
        ])
    );
}

#[tokio::test]
async fn repeated_overview_reads_preserve_counter_membership_identity_and_values() {
    let mut config = common::test_config();
    config.endpoints = vec![
        endpoint("ep_live", "live"),
        endpoint("ep_removed", "removed"),
    ];
    config.pools = vec![
        pool("pool_m_live", "live", &["ep_live"]),
        pool("pool_b_removed", "removed", &["ep_removed"]),
    ];
    let (_dir, client) = common::Client::new(config);
    let shared = &client.state.shared;
    let live = shared.attempt(shared.stats.get("ep_live"), Some("pool_m_live"));
    live.begin();
    live.success(10);
    live.add_upload(11);
    live.add_download(13);
    live.record_known_upload();
    live.record_complete_download();
    let removed = shared.attempt(shared.stats.get("ep_removed"), Some("pool_b_removed"));
    removed.begin();
    removed.failure();
    removed.add_upload(17);
    removed.add_download(19);
    removed.record_send_failure();
    removed.record_cancelled_download();
    removed.record_download_error();
    removed.end();
    let direct = shared.attempt(None, None);
    direct.begin();
    direct.success(1);
    direct.add_upload(23);
    direct.add_download(29);
    direct.end();
    client
        .state
        .store()
        .mutate(|config| {
            config.endpoints = vec![
                endpoint("ep_new", "new endpoint"),
                endpoint("ep_live", "live"),
            ];
            config.pools = vec![
                pool("pool_z_new", "last", &["ep_new"]),
                pool("pool_m_live", "live", &["ep_live"]),
                pool("pool_a_new", "first", &["ep_live"]),
            ];
            Ok(())
        })
        .unwrap();

    let endpoints_before: BTreeMap<_, _> = shared
        .stats
        .iter()
        .into_iter()
        .map(|(id, stats)| {
            let values = (
                stats.traffic().snapshot(),
                stats.in_flight(),
                stats.latency_ms(),
            );
            (id, (stats, values))
        })
        .collect();
    let pools_before: BTreeMap<_, _> = shared
        .pool_snapshots()
        .into_iter()
        .map(|(id, counters)| {
            let values = counters.snapshot();
            (id, (counters, values))
        })
        .collect();
    let overall = (Arc::clone(&shared.overall), shared.overall.snapshot());
    let direct = (Arc::clone(&shared.direct), shared.direct.snapshot());
    assert_eq!(endpoints_before.len(), 2);
    assert!(!endpoints_before.contains_key("ep_new"));
    assert_eq!(pools_before.len(), 2);
    assert!(!pools_before.contains_key("pool_a_new"));
    assert!(!pools_before.contains_key("pool_z_new"));

    for _ in 0..3 {
        let (status, overview) = client.call_json("GET", "/api/overview", None).await;
        assert_eq!(status, StatusCode::OK);
        let pools_after: BTreeMap<_, _> = shared.pool_snapshots().into_iter().collect();
        assert_eq!(
            pools_after.keys().collect::<Vec<_>>(),
            pools_before.keys().collect::<Vec<_>>(),
            "overview must preserve pool registry membership"
        );
        for (id, (before, values)) in &pools_before {
            let after = &pools_after[id];
            assert!(
                Arc::ptr_eq(before, after),
                "overview must preserve pool counter identity"
            );
            assert_eq!(after.snapshot(), *values);
        }
        let endpoints_after: BTreeMap<_, _> = shared.stats.iter().into_iter().collect();
        assert_eq!(
            endpoints_after.keys().collect::<Vec<_>>(),
            endpoints_before.keys().collect::<Vec<_>>(),
            "overview must preserve endpoint registry membership"
        );
        for (id, (before, values)) in &endpoints_before {
            let after = &endpoints_after[id];
            assert!(
                Arc::ptr_eq(before, after),
                "overview must preserve endpoint stats identity"
            );
            assert_eq!(
                (
                    after.traffic().snapshot(),
                    after.in_flight(),
                    after.latency_ms()
                ),
                *values
            );
        }
        for ((before, values), after) in [(&overall, &shared.overall), (&direct, &shared.direct)] {
            assert!(
                Arc::ptr_eq(before, after),
                "overview must preserve aggregate counter identity"
            );
            assert_eq!(after.snapshot(), *values);
        }
        assert_eq!(
            overview["routes"],
            json!([
                traffic_row("Overall", "overall", None, [51, 61, 3, 1, 1, 1, 1, 1]),
                traffic_row("Pool first", "pool", Some("pool_a_new"), [0; 8]),
                traffic_row(
                    "Pool pool_b_removed",
                    "pool",
                    Some("pool_b_removed"),
                    [17, 19, 1, 0, 0, 1, 1, 1]
                ),
                traffic_row(
                    "Pool live",
                    "pool",
                    Some("pool_m_live"),
                    [11, 13, 1, 1, 1, 0, 0, 0]
                ),
                traffic_row("Pool last", "pool", Some("pool_z_new"), [0; 8]),
                traffic_row("Direct", "direct", None, [23, 29, 1, 0, 0, 0, 0, 0]),
                traffic_row("new endpoint", "endpoint", Some("ep_new"), [0; 8]),
                traffic_row(
                    "live",
                    "endpoint",
                    Some("ep_live"),
                    [11, 13, 1, 1, 1, 0, 0, 0]
                ),
                traffic_row(
                    "Removed ep_removed",
                    "removed",
                    Some("ep_removed"),
                    [17, 19, 1, 0, 0, 1, 1, 1]
                ),
            ])
        );
    }
    live.end();
}
