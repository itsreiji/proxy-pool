//! JSON DTOs shared by the web server and the UI.
//!
//! The module is serde-only so it also compiles to WASM. Secrets are
//! write-only: responses carry `hasToken` / `hasPass`, never a token or a
//! password value, and the request types that do carry them redact their
//! [`std::fmt::Debug`] output.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::{
    config::{BindingConfig, Capability, EndpointAuth, EndpointConfig, EndpointKind, PoolConfig},
    strategy::Strategy,
};

/// One row of the endpoint registry.
///
/// The conversion from [`EndpointConfig`] only fills the static fields;
/// `health`, `in_flight` and the counters are merged by the server from the
/// shared health state and endpoint stats.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EndpointSummary {
    pub id: String,
    pub name: String,
    pub kind: EndpointKind,
    pub endpoint: String,
    pub capabilities: Vec<Capability>,
    /// Canonical HTTPS origins allowed to call a fetch endpoint. Not a secret.
    pub allowed_origins: Vec<String>,
    pub enabled: bool,
    /// `unknown`, `healthy` or `dead`.
    pub health: String,
    pub in_flight: u64,
    pub attempts: u64,
    pub successes: u64,
    pub failures: u64,
    pub latency_ms: Option<u64>,
    /// A token is configured; the value is never exposed.
    #[serde(rename = "hasToken")]
    pub has_token: bool,
    /// A basic-auth password is configured; the value is never exposed.
    #[serde(rename = "hasPass")]
    pub has_pass: bool,
}

impl From<&EndpointConfig> for EndpointSummary {
    fn from(endpoint: &EndpointConfig) -> Self {
        let (has_token, has_pass) = match &endpoint.auth {
            EndpointAuth::Token { token } => (!token.is_empty(), false),
            EndpointAuth::Basic { pass, .. } => (false, !pass.is_empty()),
        };
        Self {
            id: endpoint.id.clone(),
            name: endpoint.name.clone(),
            kind: endpoint.kind,
            endpoint: endpoint.endpoint.clone(),
            capabilities: endpoint.capabilities.clone(),
            allowed_origins: endpoint.allowed_origins.clone(),
            enabled: endpoint.enabled,
            health: "unknown".into(),
            in_flight: 0,
            attempts: 0,
            successes: 0,
            failures: 0,
            latency_ms: None,
            has_token,
            has_pass,
        }
    }
}

/// One pool with its members.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PoolSummary {
    pub id: String,
    pub name: String,
    pub strategy: Strategy,
    pub sticky_window_minutes: u64,
    pub enabled: bool,
    pub members: Vec<PoolMemberSummary>,
}

/// One member of a [`PoolSummary`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PoolMemberSummary {
    pub endpoint_id: String,
    /// Resolved by the server from the registry; empty in the raw conversion.
    pub endpoint_name: String,
    pub enabled: bool,
    pub weight: u32,
}

impl From<&PoolConfig> for PoolSummary {
    fn from(pool: &PoolConfig) -> Self {
        Self {
            id: pool.id.clone(),
            name: pool.name.clone(),
            strategy: pool.strategy,
            sticky_window_minutes: pool.sticky_window_minutes,
            enabled: pool.enabled,
            members: pool
                .members
                .iter()
                .map(|member| PoolMemberSummary {
                    endpoint_id: member.endpoint.clone(),
                    endpoint_name: String::new(),
                    enabled: member.enabled,
                    weight: member.weight,
                })
                .collect(),
        }
    }
}

/// A client's binding to an ordered list of pools.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BindingSummary {
    pub client: String,
    pub pool_ids: Vec<String>,
    pub allow_legacy_fallback: bool,
}

impl From<&BindingConfig> for BindingSummary {
    fn from(binding: &BindingConfig) -> Self {
        Self {
            client: binding.client.clone(),
            pool_ids: binding.pool_ids.clone(),
            allow_legacy_fallback: binding.allow_legacy_fallback,
        }
    }
}

/// The traffic summary served to the pools page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Overview {
    pub totals: TrafficTotals,
    pub endpoints: Vec<EndpointSummary>,
    /// RFC 3339 timestamp of when the snapshot was taken.
    pub generated_at: String,
}

/// Aggregate counters across every endpoint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrafficTotals {
    pub attempts: u64,
    pub successes: u64,
    pub failures: u64,
    pub in_flight: u64,
    pub latency_ms: Option<u64>,
}

/// A login request.
///
/// The password is a write-only secret: [`fmt::Debug`] redacts it.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
}

impl fmt::Debug for LoginRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginRequest")
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
}

/// The current session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub username: String,
    /// RFC 3339 expiry of the session token.
    pub expires_at: String,
}

/// Write-only credentials for an endpoint.
///
/// Every field is optional: an absent or blank value keeps the stored secret.
/// [`fmt::Debug`] reports presence only, never a value.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AuthInput {
    pub token: Option<String>,
    pub user: Option<String>,
    pub pass: Option<String>,
}

impl fmt::Debug for AuthInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthInput")
            .field("token", &self.token.is_some())
            .field("user", &self.user)
            .field("pass", &self.pass.is_some())
            .finish()
    }
}

/// A request to create a manual endpoint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EndpointCreate {
    pub name: String,
    pub endpoint: String,
    pub kind: EndpointKind,
    pub capabilities: Vec<Capability>,
    pub auth: AuthInput,
    pub allowed_origins: Vec<String>,
    pub enabled: bool,
    pub timeout_ms: u64,
    pub max_retries: u32,
    pub max_concurrent: usize,
    pub health_interval_s: u64,
}

/// A partial endpoint edit: every field is optional and absent means keep.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EndpointUpdate {
    pub name: Option<String>,
    pub endpoint: Option<String>,
    pub capabilities: Option<Vec<Capability>>,
    pub allowed_origins: Option<Vec<String>>,
    pub enabled: Option<bool>,
    pub timeout_ms: Option<u64>,
    pub max_retries: Option<u32>,
    pub max_concurrent: Option<usize>,
    pub health_interval_s: Option<u64>,
    pub auth: Option<AuthInput>,
}

/// A pool member in a create or update request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PoolMemberInput {
    pub endpoint_id: String,
    pub enabled: bool,
    pub weight: u32,
}

/// A request to create a pool.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PoolCreate {
    pub name: String,
    pub strategy: Strategy,
    pub sticky_window_minutes: u64,
    pub members: Vec<PoolMemberInput>,
    pub enabled: bool,
}

/// A partial pool edit: every field is optional and absent means keep.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PoolUpdate {
    pub name: Option<String>,
    pub strategy: Option<Strategy>,
    pub sticky_window_minutes: Option<u64>,
    pub members: Option<Vec<PoolMemberInput>>,
    pub enabled: Option<bool>,
}

/// A request to replace a client binding.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BindingUpdate {
    pub pool_ids: Vec<String>,
    pub allow_legacy_fallback: bool,
}

/// A request to deploy the Vercel fetch relay.
///
/// The provider token is a write-only secret: [`fmt::Debug`] redacts it.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct DeployVercelRequest {
    pub project: String,
    pub origins: Vec<String>,
    pub endpoint_name: Option<String>,
    pub token: String,
}

impl fmt::Debug for DeployVercelRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeployVercelRequest")
            .field("project", &self.project)
            .field("origins", &self.origins)
            .field("endpoint_name", &self.endpoint_name)
            .field("token", &"<redacted>")
            .finish()
    }
}

/// The registered endpoint after a deploy. It never carries either credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeployVercelResponse {
    pub endpoint_id: String,
    pub endpoint_name: String,
    pub endpoint_url: String,
    pub updated: bool,
}

/// One endpoint's manual test outcome.
///
/// A manual test reports only: it never writes routing health.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndpointTestReport {
    /// `healthy` when the probe answered 204, `dead` otherwise.
    pub status: String,
    pub latency_ms: Option<u64>,
    /// A human error with no credential and no endpoint URL.
    pub error: Option<String>,
}

/// One member's outcome in a manual pool test.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolMemberTest {
    pub endpoint_id: String,
    pub endpoint_name: String,
    /// `healthy`, `dead`, `skipped` or `missing`.
    pub status: String,
    pub latency_ms: Option<u64>,
    /// A human error with no credential and no endpoint URL.
    pub error: Option<String>,
}

/// The response of a manual pool test.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolTestReport {
    pub pool_id: String,
    pub members: Vec<PoolMemberTest>,
}

/// The error envelope: a stable code plus a human message with no secret.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiError {
    pub error: String,
    pub message: String,
}

/// Options for a config export. Secrets are excluded unless asked for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportOptions {
    #[serde(default)]
    pub include_secrets: bool,
}

/// What an import merged into the config.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportReport {
    pub imported_endpoints: usize,
    pub imported_pools: usize,
    pub imported_bindings: usize,
}

/// The read-only settings summary served to the console.
///
/// It carries display values and presence flags only: a password hash, a JWT
/// secret or a relay token is never part of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingsSummary {
    pub version: String,
    /// The configured `RUST_LOG` filter, or the `info` default.
    pub log_level: String,
    pub web: WebListenerSummary,
    pub proxy: ProxyListenerSummary,
    pub relay: RelaySummary,
}

/// The web console listener.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebListenerSummary {
    pub bind: String,
    pub username: String,
    /// A login is configured; the hash is never exposed.
    pub has_password: bool,
}

/// The proxy listener.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyListenerSummary {
    pub bind: String,
    pub http: bool,
    pub https: bool,
    pub socks5: bool,
    pub username: String,
    /// Proxy auth is configured; the hash is never exposed.
    pub has_password: bool,
    pub has_tls_cert: bool,
    pub has_tls_key: bool,
    pub max_connections: usize,
}

/// The relay connection settings, with credentials as presence flags only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelaySummary {
    pub enabled: bool,
    pub has_token: bool,
    pub has_pass: bool,
    pub timeout_ms: u64,
}

#[cfg(test)]
mod tests {
    use std::fmt::Debug;

    use serde::{Serialize, de::DeserializeOwned};

    use super::*;
    use crate::{
        config::{
            BindingConfig, Capability, EndpointAuth, EndpointConfig, EndpointKind, PoolConfig,
            PoolMember,
        },
        strategy::Strategy,
    };

    fn roundtrip<T>(value: &T)
    where
        T: Serialize + DeserializeOwned + PartialEq + Debug,
    {
        let json = serde_json::to_string(value).expect("a DTO serializes to JSON");
        let back: T = serde_json::from_str(&json).expect("a DTO deserializes from JSON");
        assert_eq!(&back, value, "a DTO survives a JSON roundtrip");
    }

    fn test_endpoint() -> EndpointConfig {
        EndpointConfig {
            id: "ep_0123456789abcdef".into(),
            name: "primary".into(),
            endpoint: "https://relay.example".into(),
            capabilities: vec![Capability::Tunnel],
            auth: EndpointAuth::Token {
                token: "dummy-token-value".into(),
            },
            ..EndpointConfig::default()
        }
    }

    fn test_pool() -> PoolConfig {
        PoolConfig {
            id: "pool_0123456789abcdef".into(),
            name: "default".into(),
            strategy: Strategy::Weighted,
            members: vec![PoolMember {
                endpoint: "ep_0123456789abcdef".into(),
                weight: 3,
                ..PoolMember::default()
            }],
            ..PoolConfig::default()
        }
    }

    fn test_binding() -> BindingConfig {
        BindingConfig {
            client: "*".into(),
            pool_ids: vec!["pool_0123456789abcdef".into()],
            allow_legacy_fallback: true,
        }
    }

    fn test_settings() -> SettingsSummary {
        SettingsSummary {
            version: "0.1.0".into(),
            log_level: "info".into(),
            web: WebListenerSummary {
                bind: "127.0.0.1:8787".into(),
                username: "operator".into(),
                has_password: true,
            },
            proxy: ProxyListenerSummary {
                bind: "127.0.0.1:8080".into(),
                http: true,
                https: false,
                socks5: false,
                username: "proxy-user".into(),
                has_password: true,
                has_tls_cert: true,
                has_tls_key: false,
                max_connections: 512,
            },
            relay: RelaySummary {
                enabled: true,
                has_token: true,
                has_pass: false,
                timeout_ms: 30_000,
            },
        }
    }

    #[test]
    fn endpoint_summary_never_carries_secrets() {
        let token = "dummy-token-value";
        let endpoint = EndpointConfig {
            auth: EndpointAuth::Token {
                token: token.into(),
            },
            ..test_endpoint()
        };
        let summary = EndpointSummary::from(&endpoint);
        assert!(summary.has_token, "a token is reported as present");
        assert!(!summary.has_pass, "no password is configured");
        let json = serde_json::to_string(&summary).expect("the summary serializes");
        assert!(
            !json.contains(token),
            "the token value must never be serialized"
        );
        assert!(
            json.contains("\"hasToken\":true"),
            "the presence flag is serialized as hasToken"
        );
        assert!(
            !json.contains("has_token"),
            "the wire name is camelCase, not snake_case"
        );
        let value: serde_json::Value = serde_json::from_str(&json).expect("the summary is JSON");
        assert_eq!(
            value.get("hasToken").and_then(serde_json::Value::as_bool),
            Some(true),
            "the exact wire key is hasToken"
        );
        assert_eq!(
            value.get("hasPass").and_then(serde_json::Value::as_bool),
            Some(false),
            "the exact wire key is hasPass"
        );

        let pass = "dummy-pass-value";
        let endpoint = EndpointConfig {
            auth: EndpointAuth::Basic {
                user: "alice".into(),
                pass: pass.into(),
            },
            ..test_endpoint()
        };
        let summary = EndpointSummary::from(&endpoint);
        assert!(summary.has_pass, "a password is reported as present");
        assert!(!summary.has_token, "no token is configured");
        let json = serde_json::to_string(&summary).expect("the summary serializes");
        assert!(
            !json.contains(pass),
            "the password value must never be serialized"
        );
        assert!(
            json.contains("\"hasPass\":true"),
            "the presence flag is serialized as hasPass"
        );
        assert!(
            !json.contains("has_pass"),
            "the wire name is camelCase, not snake_case"
        );
        let value: serde_json::Value = serde_json::from_str(&json).expect("the summary is JSON");
        assert_eq!(
            value.get("hasPass").and_then(serde_json::Value::as_bool),
            Some(true),
            "the exact wire key is hasPass"
        );
        assert_eq!(
            value.get("hasToken").and_then(serde_json::Value::as_bool),
            Some(false),
            "the exact wire key is hasToken"
        );
    }

    #[test]
    fn api_dtos_roundtrip() {
        let endpoint = test_endpoint();
        let summary = EndpointSummary::from(&endpoint);
        roundtrip(&summary);
        roundtrip(&PoolSummary::from(&test_pool()));
        roundtrip(&PoolMemberSummary {
            endpoint_id: "ep_0123456789abcdef".into(),
            endpoint_name: "primary".into(),
            enabled: false,
            weight: 2,
        });
        roundtrip(&BindingSummary::from(&test_binding()));
        roundtrip(&Overview {
            totals: TrafficTotals {
                attempts: 7,
                successes: 5,
                failures: 2,
                in_flight: 1,
                latency_ms: Some(42),
            },
            endpoints: vec![summary],
            generated_at: "2026-12-05T00:00:00Z".into(),
        });
        roundtrip(&TrafficTotals {
            attempts: 0,
            successes: 0,
            failures: 0,
            in_flight: 0,
            latency_ms: None,
        });
        roundtrip(&LoginRequest {
            username: "admin".into(),
            password: "dummy-login-password".into(),
        });
        roundtrip(&SessionInfo {
            username: "admin".into(),
            expires_at: "2026-12-05T12:00:00Z".into(),
        });
        roundtrip(&EndpointCreate {
            name: "primary".into(),
            endpoint: "https://relay.example".into(),
            kind: EndpointKind::Vercel,
            capabilities: vec![Capability::Fetch],
            auth: AuthInput {
                token: Some("dummy-token-value".into()),
                user: None,
                pass: None,
            },
            allowed_origins: vec!["https://api.example".into()],
            enabled: true,
            timeout_ms: 20_000,
            max_retries: 1,
            max_concurrent: 32,
            health_interval_s: 60,
        });
        roundtrip(&EndpointUpdate {
            name: Some("renamed".into()),
            endpoint: Some("https://relay.example".into()),
            capabilities: Some(vec![Capability::Tunnel]),
            allowed_origins: Some(Vec::new()),
            enabled: Some(false),
            timeout_ms: Some(5000),
            max_retries: Some(0),
            max_concurrent: Some(4),
            health_interval_s: Some(30),
            auth: Some(AuthInput {
                token: None,
                user: Some("alice".into()),
                pass: Some("dummy-pass-value".into()),
            }),
        });
        roundtrip(&AuthInput {
            token: None,
            user: None,
            pass: None,
        });

        // Partial PATCH payloads: an omitted field stays `None`, so the
        // server keeps the stored value.
        let patch: EndpointUpdate =
            serde_json::from_str(r#"{"enabled": false}"#).expect("a partial patch deserializes");
        assert_eq!(patch.enabled, Some(false));
        assert!(patch.name.is_none(), "an omitted field stays None");
        assert!(patch.auth.is_none(), "an omitted auth stays None");

        let empty: EndpointUpdate =
            serde_json::from_str("{}").expect("an empty patch deserializes");
        assert_eq!(empty, EndpointUpdate::default());

        let auth: AuthInput = serde_json::from_str("{}").expect("an empty auth input deserializes");
        assert_eq!(auth, AuthInput::default());

        // `Some(vec![])` is an explicit clear of a list; an absent field keeps
        // the stored list. The two are not the same request.
        let clear: EndpointUpdate = serde_json::from_str(r#"{"allowed_origins": []}"#)
            .expect("a list-clearing patch deserializes");
        assert_eq!(clear.allowed_origins, Some(Vec::new()));
        assert!(
            EndpointUpdate::default().allowed_origins.is_none(),
            "an absent list is not an empty list"
        );
        roundtrip(&PoolCreate {
            name: "default".into(),
            strategy: Strategy::Sticky,
            sticky_window_minutes: 30,
            members: vec![PoolMemberInput {
                endpoint_id: "ep_0123456789abcdef".into(),
                enabled: true,
                weight: 1,
            }],
            enabled: true,
        });
        roundtrip(&PoolUpdate {
            name: Some("renamed".into()),
            strategy: Some(Strategy::Latency),
            sticky_window_minutes: Some(5),
            members: Some(Vec::new()),
            enabled: Some(false),
        });
        roundtrip(&PoolMemberInput {
            endpoint_id: "ep_0123456789abcdef".into(),
            enabled: false,
            weight: 2,
        });
        roundtrip(&BindingUpdate {
            pool_ids: vec!["pool_0123456789abcdef".into()],
            allow_legacy_fallback: false,
        });
        roundtrip(&ApiError {
            error: "conflict".into(),
            message: "the endpoint is used by a pool".into(),
        });
        roundtrip(&EndpointTestReport {
            status: "healthy".into(),
            latency_ms: Some(12),
            error: None,
        });
        roundtrip(&PoolTestReport {
            pool_id: "pool_0123456789abcdef".into(),
            members: vec![PoolMemberTest {
                endpoint_id: "ep_0123456789abcdef".into(),
                endpoint_name: "primary".into(),
                status: "dead".into(),
                latency_ms: Some(30),
                error: Some("the endpoint answered HTTP 500".into()),
            }],
        });
        roundtrip(&ExportOptions {
            include_secrets: true,
        });
        roundtrip(&ImportReport {
            imported_endpoints: 1,
            imported_pools: 2,
            imported_bindings: 3,
        });
        roundtrip(&test_settings());
        roundtrip(&DeployVercelRequest {
            project: "demo".into(),
            origins: vec!["https://api.example".into()],
            endpoint_name: Some("relay-primary".into()),
            token: "dummy-provider-token".into(),
        });
        roundtrip(&DeployVercelResponse {
            endpoint_id: "ep_0123456789abcdef".into(),
            endpoint_name: "relay-primary".into(),
            endpoint_url: "https://demo-abc.vercel.app".into(),
            updated: false,
        });
    }

    #[test]
    fn config_conversions_fill_the_summaries() {
        let endpoint = test_endpoint();
        let summary = EndpointSummary::from(&endpoint);
        assert_eq!(summary.id, endpoint.id);
        assert_eq!(summary.name, endpoint.name);
        assert_eq!(summary.endpoint, endpoint.endpoint);
        assert_eq!(summary.kind, EndpointKind::Cloudflare);
        assert_eq!(summary.capabilities, vec![Capability::Tunnel]);
        assert!(
            summary.allowed_origins.is_empty(),
            "the default endpoint authorizes no origin"
        );
        assert!(summary.enabled);

        let with_origins = EndpointConfig {
            allowed_origins: vec!["https://api.example".into()],
            ..test_endpoint()
        };
        assert_eq!(
            EndpointSummary::from(&with_origins).allowed_origins,
            vec!["https://api.example"],
            "the summary carries the allowed origins; they are not a secret"
        );
        assert_eq!(summary.health, "unknown");
        assert_eq!(summary.attempts, 0);
        assert_eq!(summary.latency_ms, None);
        assert!(summary.has_token);
        assert!(!summary.has_pass);

        let pool = test_pool();
        let summary = PoolSummary::from(&pool);
        assert_eq!(summary.id, pool.id);
        assert_eq!(summary.name, pool.name);
        assert_eq!(summary.strategy, Strategy::Weighted);
        assert_eq!(summary.sticky_window_minutes, pool.sticky_window_minutes);
        assert!(summary.enabled);
        assert_eq!(summary.members.len(), 1);
        assert_eq!(summary.members[0].endpoint_id, "ep_0123456789abcdef");
        assert_eq!(summary.members[0].weight, 3);

        let binding = test_binding();
        let summary = BindingSummary::from(&binding);
        assert_eq!(summary.client, binding.client);
        assert_eq!(summary.pool_ids, binding.pool_ids);
        assert!(summary.allow_legacy_fallback);
    }

    #[test]
    fn request_dtos_redact_credentials_in_debug() {
        let login = LoginRequest {
            username: "admin".into(),
            password: "dummy-login-password".into(),
        };
        let debug = format!("{login:?}");
        assert!(
            !debug.contains("dummy-login-password"),
            "the login password must not be printed"
        );
        assert!(debug.contains("admin"), "the username stays visible");

        let auth = AuthInput {
            token: Some("dummy-token-value".into()),
            user: Some("alice".into()),
            pass: Some("dummy-pass-value".into()),
        };
        let debug = format!("{auth:?}");
        assert!(
            !debug.contains("dummy-token-value"),
            "the token must not be printed"
        );
        assert!(
            !debug.contains("dummy-pass-value"),
            "the pass must not be printed"
        );
        assert!(debug.contains("alice"), "the user stays visible");

        let deploy = DeployVercelRequest {
            project: "demo".into(),
            origins: vec!["https://api.example".into()],
            endpoint_name: None,
            token: "dummy-provider-token".into(),
        };
        let debug = format!("{deploy:?}");
        assert!(
            !debug.contains("dummy-provider-token"),
            "the provider token must not be printed"
        );
        assert!(debug.contains("<redacted>"), "the token is marked redacted");
        assert!(debug.contains("demo"), "the project stays visible");
    }

    #[test]
    fn export_options_default_to_no_secrets() {
        assert!(!ExportOptions::default().include_secrets);
    }

    #[test]
    fn settings_summary_wire_shape_is_stable() {
        // The server and the console share this type, but the wire keys are a
        // contract with any other client too: a rename is a breaking change,
        // not an internal refactor.
        let value = serde_json::to_value(test_settings()).expect("the settings summary serializes");
        for key in ["version", "log_level", "web", "proxy", "relay"] {
            assert!(value.get(key).is_some(), "missing top-level key {key}");
        }
        for key in ["bind", "username", "has_password"] {
            assert!(value["web"].get(key).is_some(), "missing web key {key}");
        }
        for key in [
            "bind",
            "http",
            "https",
            "socks5",
            "username",
            "has_password",
            "has_tls_cert",
            "has_tls_key",
            "max_connections",
        ] {
            assert!(value["proxy"].get(key).is_some(), "missing proxy key {key}");
        }
        for key in ["enabled", "has_token", "has_pass", "timeout_ms"] {
            assert!(value["relay"].get(key).is_some(), "missing relay key {key}");
        }
        let text = value.to_string();
        for forbidden in ["password_hash", "jwt_secret", "\"token\":", "\"password\":"] {
            assert!(
                !text.contains(forbidden),
                "the summary never carries a secret field: {forbidden}"
            );
        }
    }
}
