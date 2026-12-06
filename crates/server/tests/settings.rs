mod common;

use std::{fs, time::SystemTime};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use proxy_pool_core::{
    auth::{hash_password, verify_password},
    config::Config,
};
use proxy_pool_server::{AppState, WebServer, app};
use serde_json::{Value, json};
use tower::ServiceExt;

const OLD_CREDENTIAL: &str = "dummy-settings-original-credential";
const NEW_CREDENTIAL: &str = "dummy-settings-rotated-credential";

fn test_config() -> Config {
    let mut config = common::test_config();
    config.proxy.bind = "127.0.0.1:0".parse().unwrap();
    config.web.jwt_secret = Some("ab".repeat(32));
    config
}

fn assert_unchanged(client: &common::Client, before: &Config, disk: &[u8]) {
    assert!(client.state.store().snapshot() == *before, "memory changed");
    assert!(
        fs::read(&client.state.config_path).unwrap() == disk,
        "the config file changed"
    );
}

fn assert_safe(body: &Value, secrets: &[&str]) {
    let text = body.to_string();
    for secret in secrets {
        assert!(!text.contains(secret), "a response exposed a credential");
    }
    for forbidden in ["password_hash", "jwt_secret", "\"password\":", "$argon2"] {
        assert!(
            !text.contains(forbidden),
            "a response exposed a secret field"
        );
    }
}

async fn request(
    router: &Router,
    method: &str,
    path: &str,
    body: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json");
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let response = router
        .clone()
        .oneshot(builder.body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).expect("a JSON response"),
    )
}

#[tokio::test]
async fn proxy_edits_persist_every_option_and_return_the_get_summary() {
    let (_dir, client) = common::Client::new(test_config());
    let before = client.state.store().snapshot();
    let (status, body) = client
        .call_json(
            "PATCH",
            "/api/settings/proxy",
            Some(json!({
                "bind": "[::1]:0",
                "http": false,
                "https": true,
                "socks5": true,
                "username": "next-proxy",
                "tls_cert": "/dummy/settings-cert.pem",
                "tls_key": "/dummy/settings-key.pem",
                "connect_timeout_ms": 1234,
                "max_connections": 7
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let mut expected = before;
    expected.proxy.bind = "[::1]:0".parse().unwrap();
    expected.proxy.http = false;
    expected.proxy.https = true;
    expected.proxy.socks5 = true;
    expected.proxy.username = "next-proxy".into();
    expected.proxy.tls_cert = Some("/dummy/settings-cert.pem".into());
    expected.proxy.tls_key = Some("/dummy/settings-key.pem".into());
    expected.proxy.connect_timeout_ms = 1234;
    expected.proxy.max_connections = 7;
    assert!(client.state.store().snapshot() == expected);
    assert!(Config::load(&client.state.config_path).unwrap() == expected);
    assert_eq!(expected.schema, 1);
    let (status, get) = client.call_json("GET", "/api/settings", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body == get,
        "PATCH and GET must return the same safe summary"
    );
    assert_eq!(body["proxy"]["bind"], "[::1]:0");
    assert_eq!(body["proxy"]["http"], false);
    assert_eq!(body["proxy"]["https"], true);
    assert_eq!(body["proxy"]["socks5"], true);
    assert_eq!(body["proxy"]["username"], "next-proxy");
    assert_eq!(body["proxy"]["max_connections"], 7);
    assert_eq!(body["proxy"]["has_tls_cert"], true);
    assert_eq!(body["proxy"]["has_tls_key"], true);
    assert_safe(
        &body,
        &["/dummy/settings-cert.pem", "/dummy/settings-key.pem"],
    );
    assert_eq!(body["proxy"]["connect_timeout_ms"], 1234);
}

#[tokio::test]
async fn absent_and_empty_credentials_keep_hashes_and_nonempty_rotates_them() {
    let mut config = test_config();
    config.proxy.password_hash = Some(hash_password(OLD_CREDENTIAL).unwrap());
    let (_dir, client) = common::Client::with_login(config, OLD_CREDENTIAL).await;
    for listener in ["proxy", "web"] {
        let path = format!("/api/settings/{listener}");
        let before = client.state.store().snapshot();
        let disk = fs::read(&client.state.config_path).unwrap();
        for patch in [json!({}), json!({ "password": "" })] {
            let (status, body) = client.call_json("PATCH", &path, Some(patch)).await;
            assert_eq!(status, StatusCode::OK);
            assert_unchanged(&client, &before, &disk);
            assert_safe(&body, &[OLD_CREDENTIAL, NEW_CREDENTIAL]);
        }
        let (status, body) = client
            .call_json("PATCH", &path, Some(json!({ "password": NEW_CREDENTIAL })))
            .await;
        assert_eq!(status, StatusCode::OK);
        let saved = Config::load(&client.state.config_path).unwrap();
        assert!(saved == client.state.store().snapshot());
        let (hash, old) = if listener == "proxy" {
            (
                saved.proxy.password_hash.as_ref(),
                before.proxy.password_hash.as_ref(),
            )
        } else {
            (
                saved.web.password_hash.as_ref(),
                before.web.password_hash.as_ref(),
            )
        };
        let hash = hash.expect("a persisted hash");
        assert!(Some(hash) != old, "rotation must replace the hash");
        assert!(hash.starts_with("$argon2id$"));
        assert!(verify_password(hash, NEW_CREDENTIAL).unwrap());
        assert!(!verify_password(hash, OLD_CREDENTIAL).unwrap());
        assert!(saved.web.jwt_secret == before.web.jwt_secret);
        assert_safe(&body, &[OLD_CREDENTIAL, NEW_CREDENTIAL, hash]);
        assert_eq!(body[listener]["has_password"], true);
        let (_, get) = client.call_json("GET", "/api/settings", None).await;
        assert!(
            body == get,
            "PATCH and GET must return the same safe summary"
        );
        let disk = fs::read_to_string(&client.state.config_path).unwrap();
        assert!(!disk.contains(OLD_CREDENTIAL) && !disk.contains(NEW_CREDENTIAL));
        let logs = client.state.shared.logs.render_text(None);
        assert!(!logs.contains(NEW_CREDENTIAL) && !logs.contains(hash));
    }
}

#[tokio::test]
async fn empty_credentials_keep_unconfigured_auth_and_new_auth_waits_for_restart() {
    let (_dir, client) = common::Client::new(test_config());
    for listener in ["proxy", "web"] {
        let (status, body) = client
            .call_json(
                "PATCH",
                &format!("/api/settings/{listener}"),
                Some(json!({ "password": "" })),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body[listener]["has_password"], false);
    }
    let (status, _) = client
        .call_json(
            "PATCH",
            "/api/settings/web",
            Some(json!({ "password": NEW_CREDENTIAL })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        client.state.auth.is_open(),
        "running open mode is unchanged"
    );
    assert_eq!(client.call("GET", "/api/settings").await.0, StatusCode::OK);
    let restarted = AppState::load(client.state.config_path.clone()).unwrap();
    assert!(!restarted.auth.is_open());
    assert_eq!(
        request(&app(restarted), "GET", "/api/settings", "", &[])
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn tls_paths_support_keep_clear_set_and_atomic_https_validation() {
    let (_dir, client) = common::Client::new(test_config());
    let (status, _) = client
        .call_json(
            "PATCH",
            "/api/settings/proxy",
            Some(json!({
                "https": true, "tls_cert": "/dummy/cert.pem", "tls_key": "/dummy/key.pem"
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let before = client.state.store().snapshot();
    let disk = fs::read(&client.state.config_path).unwrap();
    let (status, _) = client
        .call_json("PATCH", "/api/settings/proxy", Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_unchanged(&client, &before, &disk);
    for patch in [
        json!({ "tls_cert": "", "username": "must-not-publish" }),
        json!({ "tls_key": "", "password": NEW_CREDENTIAL }),
        json!({ "tls_cert": "", "tls_key": "" }),
    ] {
        let (status, body) = client
            .call_json("PATCH", "/api/settings/proxy", Some(patch))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_safe(&body, &[NEW_CREDENTIAL]);
        assert_unchanged(&client, &before, &disk);
    }
    let (status, body) = client
        .call_json(
            "PATCH",
            "/api/settings/proxy",
            Some(json!({
                "https": false, "tls_cert": "", "tls_key": ""
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["proxy"]["has_tls_cert"], false);
    assert_eq!(body["proxy"]["has_tls_key"], false);
    let saved = Config::load(&client.state.config_path).unwrap();
    assert!(saved.proxy.tls_cert.is_none() && saved.proxy.tls_key.is_none());
    let (status, body) = client
        .call_json(
            "PATCH",
            "/api/settings/proxy",
            Some(json!({ "tls_cert": "/dummy/next.pem" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["proxy"]["has_tls_cert"], true);
    assert_eq!(body["proxy"]["has_tls_key"], false);
    let saved = Config::load(&client.state.config_path).unwrap();
    assert!(saved.proxy.tls_cert.as_deref() == Some(std::path::Path::new("/dummy/next.pem")));
    assert!(saved.proxy.tls_key.is_none());
}

#[tokio::test]
async fn invalid_proxy_options_leave_disk_and_memory_unchanged() {
    let (_dir, client) = common::Client::new(test_config());
    let before = client.state.store().snapshot();
    let disk = fs::read(&client.state.config_path).unwrap();
    for patch in [
        json!({ "https": true, "username": "must-not-publish" }),
        json!({ "http": false }),
        json!({ "username": "" }),
        json!({ "bind": "0.0.0.0:0" }),
        json!({ "connect_timeout_ms": 999, "password": NEW_CREDENTIAL }),
        json!({ "max_connections": 0, "tls_cert": "/dummy/rejected.pem" }),
        json!({ "max_connections": 1_000_001 }),
    ] {
        let (status, body) = client
            .call_json("PATCH", "/api/settings/proxy", Some(patch))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "bad_request");
        assert_safe(&body, &[NEW_CREDENTIAL, "/dummy/rejected.pem"]);
        assert_unchanged(&client, &before, &disk);
    }
}

#[tokio::test]
async fn invalid_web_options_leave_disk_and_memory_unchanged() {
    let (_dir, client) = common::Client::new(test_config());
    let before = client.state.store().snapshot();
    let disk = fs::read(&client.state.config_path).unwrap();
    for patch in [
        json!({ "username": "", "password": NEW_CREDENTIAL, "jwt_ttl_minutes": 17 }),
        json!({ "bind": "0.0.0.0:0", "username": "must-not-publish" }),
        json!({ "jwt_ttl_minutes": 0 }),
        json!({ "jwt_ttl_minutes": 10_081 }),
    ] {
        let (status, body) = client
            .call_json("PATCH", "/api/settings/web", Some(patch))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "bad_request");
        assert_safe(&body, &[NEW_CREDENTIAL]);
        assert_unchanged(&client, &before, &disk);
    }
}

#[tokio::test]
async fn invalid_binds_and_json_never_reflect_submitted_values() {
    let (_dir, client) = common::Client::new(test_config());
    let before = client.state.store().snapshot();
    let disk = fs::read(&client.state.config_path).unwrap();
    for listener in ["proxy", "web"] {
        let path = format!("/api/settings/{listener}");
        let bad_type = if listener == "proxy" {
            "http"
        } else {
            "jwt_ttl_minutes"
        };
        for body in [
            json!({ "bind": format!("user:{NEW_CREDENTIAL}@127.0.0.1:0") }).to_string(),
            json!({ "bind": [NEW_CREDENTIAL] }).to_string(),
            json!({ "password": { "credential": NEW_CREDENTIAL } }).to_string(),
            json!({ bad_type: NEW_CREDENTIAL }).to_string(),
            format!("{{\"password\":\"{NEW_CREDENTIAL}\",\"bind\":"),
            format!("{{\"{NEW_CREDENTIAL}\":true}}"),
            "[]".into(),
            "null".into(),
        ] {
            let (status, body) = request(&client.router, "PATCH", &path, &body, &[]).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(body["error"], "bad_request");
            assert_safe(&body, &[NEW_CREDENTIAL]);
            assert_unchanged(&client, &before, &disk);
        }
    }
}

#[tokio::test]
async fn jwt_and_stored_hash_edits_are_rejected_including_with_other_valid_edits() {
    let (_dir, client) = common::Client::new(test_config());
    let before = client.state.store().snapshot();
    let disk = fs::read(&client.state.config_path).unwrap();
    for listener in ["proxy", "web"] {
        for patch in [
            json!({ "jwt_secret": NEW_CREDENTIAL, "username": "must-not-publish" }),
            json!({ "jwt_secret": null, "password": NEW_CREDENTIAL }),
            json!({ "password_hash": NEW_CREDENTIAL }),
        ] {
            let (status, body) = client
                .call_json("PATCH", &format!("/api/settings/{listener}"), Some(patch))
                .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(body["error"], "bad_request");
            assert_safe(&body, &[NEW_CREDENTIAL]);
            assert_unchanged(&client, &before, &disk);
        }
    }
}

#[tokio::test]
async fn failed_atomic_saves_leave_disk_memory_and_running_auth_unchanged() {
    let (_dir, client) = common::Client::new(test_config());
    let before = client.state.store().snapshot();
    let disk = fs::read(&client.state.config_path).unwrap();
    let token = client.state.auth.issue(SystemTime::now()).unwrap().0;
    let mut tmp = client.state.config_path.as_os_str().to_owned();
    tmp.push(".tmp");
    fs::create_dir(std::path::PathBuf::from(tmp)).unwrap();
    for listener in ["proxy", "web"] {
        let (status, body) = client
            .call_json(
                "PATCH",
                &format!("/api/settings/{listener}"),
                Some(json!({
                    "username": "must-not-publish", "password": NEW_CREDENTIAL
                })),
            )
            .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body["error"], "internal");
        assert_safe(&body, &[NEW_CREDENTIAL]);
        assert_unchanged(&client, &before, &disk);
        assert!(client.state.auth.verify(&token).is_some());
        assert!(client.state.auth.is_open());
    }
}

#[tokio::test]
async fn web_edits_persist_but_login_session_bind_and_ttl_wait_for_restart() {
    let (_dir, client) = common::Client::with_login(test_config(), OLD_CREDENTIAL).await;
    let before = client.state.store().snapshot();
    let token = client.state.auth.issue(SystemTime::now()).unwrap().0;
    let server = WebServer::bind(client.state.clone()).unwrap();
    let bound = server.local_addr();
    assert!(bound.ip().is_loopback());
    assert_ne!(bound.port(), 0);
    let (status, body) = client
        .call_json(
            "PATCH",
            "/api/settings/web",
            Some(json!({
                "bind": "[::1]:0", "username": "next-admin",
                "password": NEW_CREDENTIAL, "jwt_ttl_minutes": 17
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["web"]["bind"], "[::1]:0");
    assert_eq!(body["web"]["username"], "next-admin");
    assert_eq!(body["web"]["has_password"], true);
    assert_eq!(body["web"]["jwt_ttl_minutes"], 17);
    let (_, get) = client.call_json("GET", "/api/settings", None).await;
    assert!(
        body == get,
        "PATCH and GET must return the same safe summary"
    );
    let saved = Config::load(&client.state.config_path).unwrap();
    assert!(saved == client.state.store().snapshot());
    assert!(saved.proxy == before.proxy && saved.web.jwt_secret == before.web.jwt_secret);
    assert_eq!(saved.web.jwt_ttl_minutes, 17);
    assert!(verify_password(saved.web.password_hash.as_deref().unwrap(), NEW_CREDENTIAL).unwrap());
    assert_safe(
        &body,
        &[
            OLD_CREDENTIAL,
            NEW_CREDENTIAL,
            saved.web.password_hash.as_deref().unwrap(),
        ],
    );
    assert_eq!(
        server.local_addr(),
        bound,
        "the running listener is not rebound"
    );
    assert!(client.state.auth.password_hash == before.web.password_hash);
    assert_eq!(client.state.auth.bind, before.web.bind);
    assert_eq!(
        client.state.auth.ttl.as_secs(),
        before.web.jwt_ttl_minutes * 60
    );
    assert!(client.state.auth.verify(&token).is_some());
    let (status, session) = client.call_json("GET", "/api/session", None).await;
    assert_eq!(status, StatusCode::OK, "the existing cookie stays valid");
    assert_eq!(session["username"], before.web.username);
    for (username, credential, expected) in [
        ("admin", OLD_CREDENTIAL, StatusCode::OK),
        ("admin", NEW_CREDENTIAL, StatusCode::UNAUTHORIZED),
        ("next-admin", NEW_CREDENTIAL, StatusCode::UNAUTHORIZED),
    ] {
        let (status, body) = client
            .call_json(
                "POST",
                "/api/login",
                Some(json!({ "username": username, "password": credential })),
            )
            .await;
        assert_eq!(status, expected);
        assert_safe(&body, &[OLD_CREDENTIAL, NEW_CREDENTIAL]);
    }
    let restarted = AppState::load(client.state.config_path.clone()).unwrap();
    assert!(restarted.auth.jwt_secret == client.state.auth.jwt_secret);
    assert_eq!(restarted.auth.bind, saved.web.bind);
    assert_eq!(restarted.auth.ttl.as_secs(), 17 * 60);
    assert!(
        restarted.auth.verify(&token).is_none(),
        "restart applies the new username"
    );
    let router = app(restarted);
    for (username, credential, expected) in [
        ("admin", OLD_CREDENTIAL, StatusCode::UNAUTHORIZED),
        ("next-admin", OLD_CREDENTIAL, StatusCode::UNAUTHORIZED),
        ("next-admin", NEW_CREDENTIAL, StatusCode::OK),
    ] {
        let (status, body) = request(
            &router,
            "POST",
            "/api/login",
            &json!({
                "username": username, "password": credential
            })
            .to_string(),
            &[],
        )
        .await;
        assert_eq!(status, expected);
        assert_safe(&body, &[OLD_CREDENTIAL, NEW_CREDENTIAL]);
    }
}

#[tokio::test]
async fn settings_edits_require_the_session_cookie_and_same_origin() {
    let (_dir, client) = common::Client::with_login(test_config(), OLD_CREDENTIAL).await;
    let before = client.state.store().snapshot();
    let disk = fs::read(&client.state.config_path).unwrap();
    let token = client.state.auth.issue(SystemTime::now()).unwrap().0;
    let cookie = format!("pp_session={token}");
    let bearer = format!("Bearer {token}");
    for listener in ["proxy", "web"] {
        let path = format!("/api/settings/{listener}");
        for headers in [
            vec![],
            vec![("authorization", bearer.as_str())],
            vec![("cookie", "pp_session=invalid")],
        ] {
            let (status, body) = request(&client.router, "PATCH", &path, "{}", &headers).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            assert_eq!(body["error"], "unauthorized");
            assert_unchanged(&client, &before, &disk);
        }
        let (status, body) = request(
            &client.router,
            "PATCH",
            &path,
            &json!({ "username": "must-not-publish" }).to_string(),
            &[
                ("cookie", &cookie),
                ("host", "127.0.0.1"),
                ("origin", "http://foreign.invalid"),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "forbidden");
        assert_unchanged(&client, &before, &disk);
        let (status, _) = request(
            &client.router,
            "PATCH",
            &path,
            "{}",
            &[
                ("cookie", &cookie),
                ("host", "127.0.0.1"),
                ("origin", "http://127.0.0.1"),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }
}

#[tokio::test]
async fn concurrent_listener_edits_preserve_each_others_changes() {
    let (_dir, client) = common::Client::new(test_config());
    let (proxy, web) = tokio::join!(
        client.call_json(
            "PATCH",
            "/api/settings/proxy",
            Some(json!({ "username": "next-proxy" }))
        ),
        client.call_json(
            "PATCH",
            "/api/settings/web",
            Some(json!({ "username": "next-admin" }))
        )
    );
    assert_eq!(proxy.0, StatusCode::OK);
    assert_eq!(web.0, StatusCode::OK);
    assert_eq!(proxy.1["proxy"]["username"], "next-proxy");
    assert_eq!(web.1["web"]["username"], "next-admin");
    let saved = Config::load(&client.state.config_path).unwrap();
    assert!(saved == client.state.store().snapshot());
    assert_eq!(saved.proxy.username, "next-proxy");
    assert_eq!(saved.web.username, "next-admin");
}
