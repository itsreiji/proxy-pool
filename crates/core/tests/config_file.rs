use std::path::{Path, PathBuf};

use proxy_pool_core::config::{Capability, Config, EndpointAuth, EndpointKind, config_path_from};
use proxy_pool_core::error::Error;
use proxy_pool_core::strategy::Strategy;

#[test]
fn save_then_load_roundtrips() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let cfg = Config::default();
    cfg.save(&path).unwrap();
    assert_eq!(Config::load(&path).unwrap(), cfg);
}

#[cfg(unix)]
#[test]
fn saved_config_is_0600() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    Config::default().save(&path).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[test]
fn invalid_toml_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "schema = [").unwrap();
    // Parse errors are sanitized: they carry only a line and column, never
    // the source text.
    assert!(matches!(Config::load(&path), Err(Error::Invalid(_))));
}

#[test]
fn missing_file_is_io_error() {
    let dir = tempfile::tempdir().unwrap();
    assert!(matches!(
        Config::load(&dir.path().join("nope.toml")),
        Err(Error::Io(_))
    ));
}

#[test]
fn full_pool_toml_loads_and_validates() {
    let text = r#"
schema = 1

[web]
bind = "127.0.0.1:8787"

[proxy]
bind = "127.0.0.1:3333"

[relay]
enabled = true
url = "https://relay.example"
token = "relay-token"

[[endpoints]]
id = "ep_0123456789abcdef"
name = "primary"
kind = "cloudflare"
endpoint = "https://relay-1.example.workers.dev"
capabilities = ["tunnel"]
auth = { type = "token", token = "endpoint-token" }
allowed_origins = ["https://app.example"]
timeout_ms = 15000
max_retries = 2
max_concurrent = 8
health_interval_s = 30

[[endpoints]]
id = "ep_fedcba9876543210"
name = "edge"
kind = "vercel"
endpoint = "https://relay-2.example.vercel.app"
capabilities = ["fetch"]
auth = { type = "basic", user = "user", pass = "pass" }
enabled = false

[[pools]]
id = "pool_0123456789abcdef"
name = "default"
strategy = "sticky"
sticky_window_minutes = 10

[[pools.members]]
endpoint = "ep_0123456789abcdef"
weight = 2

[[pools.members]]
endpoint = "ep_fedcba9876543210"

[[bindings]]
client = "*"
pool_ids = ["pool_0123456789abcdef"]

[[bindings]]
client = "http"
pool_ids = ["pool_0123456789abcdef"]
allow_legacy_fallback = true
"#;
    let cfg: Config = toml::from_str(text).unwrap();
    cfg.validate().unwrap();

    assert_eq!(cfg.endpoints.len(), 2);
    let first = &cfg.endpoints[0];
    assert_eq!(first.id, "ep_0123456789abcdef");
    assert_eq!(first.name, "primary");
    assert_eq!(first.kind, EndpointKind::Cloudflare);
    assert_eq!(first.capabilities, vec![Capability::Tunnel]);
    assert_eq!(
        first.auth,
        EndpointAuth::Token {
            token: "endpoint-token".into()
        }
    );
    assert_eq!(first.allowed_origins, vec!["https://app.example"]);
    assert_eq!(first.timeout_ms, 15000);
    assert_eq!(first.max_retries, 2);
    assert_eq!(first.max_concurrent, 8);
    assert_eq!(first.health_interval_s, 30);
    assert!(first.enabled);

    let second = &cfg.endpoints[1];
    assert_eq!(second.kind, EndpointKind::Vercel);
    assert_eq!(second.capabilities, vec![Capability::Fetch]);
    assert_eq!(
        second.auth,
        EndpointAuth::Basic {
            user: "user".into(),
            pass: "pass".into()
        }
    );
    assert!(!second.enabled);
    assert_eq!(second.timeout_ms, 20_000, "defaults fill missing fields");

    assert_eq!(cfg.pools.len(), 1);
    let pool = &cfg.pools[0];
    assert_eq!(pool.strategy, Strategy::Sticky);
    assert_eq!(pool.sticky_window_minutes, 10);
    assert_eq!(pool.members.len(), 2);
    assert_eq!(pool.members[0].weight, 2);
    assert_eq!(pool.members[1].weight, 1, "member weight defaults to 1");
    assert!(pool.enabled);

    assert_eq!(cfg.bindings.len(), 2);
    assert_eq!(cfg.bindings[0].client, "*");
    assert!(!cfg.bindings[0].allow_legacy_fallback);
    assert_eq!(cfg.bindings[1].client, "http");
    assert!(cfg.bindings[1].allow_legacy_fallback);
}

#[test]
fn xdg_wins_over_home() {
    let p = config_path_from(Some(Path::new("/xdg")), Some(Path::new("/home/u"))).unwrap();
    assert_eq!(p, PathBuf::from("/xdg/proxy-pool/config.toml"));
    let p = config_path_from(None, Some(Path::new("/home/u"))).unwrap();
    assert_eq!(p, PathBuf::from("/home/u/.config/proxy-pool/config.toml"));
    assert!(config_path_from(None, None).is_none());
}

fn fetch_config() -> Config {
    use proxy_pool_core::config::EndpointConfig;
    Config {
        endpoints: vec![EndpointConfig {
            id: "ep_fetch".into(),
            name: "fetch".into(),
            endpoint: "https://relay.example/base".into(),
            capabilities: vec![Capability::Fetch],
            auth: EndpointAuth::Token {
                token: "synthetic".into(),
            },
            ..EndpointConfig::default()
        }],
        ..Config::default()
    }
}

#[test]
fn invalid_approval_entries_fail_config_load_without_echoing_input() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    for origin in [
        "*",
        "https://*.example",
        "http://api.example",
        "https://api.example/",
        "https://api.example/path",
        "https://api.example?private=value",
        "https://api.example#fragment",
        "https://user:fixture@api.example",
        "https://@api.example",
        "https:///api.example",
        "https://api.example:0",
        "https://api.example:",
        "https://api.example:0443",
        "https://api.example\\path",
        "https://api%2eexample",
        " https://api.example",
        "https://api.example\n",
    ] {
        let mut cfg = fetch_config();
        cfg.endpoints[0].allowed_origins = vec!["https://api.example".into(), origin.into()];
        cfg.save(&path).unwrap();
        let result = Config::load(&path);
        assert!(result.is_err(), "invalid approval accepted");
        let message = result.unwrap_err().to_string();
        assert!(!message.contains(origin), "approval echoed in error");
    }
}

#[test]
fn schema_one_empty_approvals_and_vercel_fetch_only_remain_valid() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let mut cfg = fetch_config();
    for kind in [EndpointKind::Cloudflare, EndpointKind::Vercel] {
        cfg.endpoints[0].kind = kind;
        cfg.save(&path).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.schema, 1);
        assert!(loaded.endpoints[0].allowed_origins.is_empty());
    }
    cfg.endpoints[0].capabilities.push(Capability::Tunnel);
    assert!(cfg.validate().is_err());
    cfg.endpoints[0].kind = EndpointKind::Cloudflare;
    assert!(cfg.validate().is_ok());
}

#[test]
fn fetch_config_requires_https_and_authentication() {
    let mut cfg = fetch_config();
    cfg.endpoints[0].allowed_origins = vec!["https://api.example".into()];
    assert!(cfg.validate().is_ok());
    cfg.endpoints[0].endpoint = "http://127.0.0.1:8787".into();
    assert!(cfg.validate().is_err());
    cfg.endpoints[0].endpoint = "https://relay.example".into();
    cfg.endpoints[0].auth = EndpointAuth::default();
    assert!(cfg.validate().is_err());
}
