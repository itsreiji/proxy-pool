use std::{
    env, fmt, fs,
    io::Write,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::error::Error;

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub schema: u32,
    pub web: WebConfig,
    pub proxy: ProxyConfig,
    pub relay: RelayConfig,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WebConfig {
    pub bind: SocketAddr,
    pub username: String,
    /// Argon2id hash. `None` means no web login (loopback only).
    pub password_hash: Option<String>,
    /// Generated on first run or by `init`. Never printed by the API.
    pub jwt_secret: Option<String>,
    pub jwt_ttl_minutes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProxyConfig {
    pub bind: SocketAddr,
    pub http: bool,
    pub https: bool,
    pub socks5: bool,
    pub username: String,
    /// Argon2id hash. `None` means no proxy auth (loopback only).
    pub password_hash: Option<String>,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    pub connect_timeout_ms: u64,
    pub max_connections: usize,
}

/// Relay connection settings.
///
/// The token and password are write-only secrets: the manual [`fmt::Debug`]
/// implementation redacts them so a logged config can never leak them.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RelayConfig {
    pub enabled: bool,
    /// Worker endpoint, e.g. `https://magpie-relay-1.example.workers.dev`.
    pub url: String,
    /// Relay token sent as `x-relay-auth`.
    pub token: String,
    /// Basic auth username, used when no token is set.
    pub username: String,
    /// Basic auth password, used when no token is set.
    pub password: String,
    /// Connect and handshake timeout in milliseconds.
    pub timeout_ms: u64,
}

impl fmt::Debug for RelayConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelayConfig")
            .field("enabled", &self.enabled)
            .field("url", &self.url)
            .field("token", &"<redacted>")
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .field("timeout_ms", &self.timeout_ms)
            .finish()
    }
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            url: String::new(),
            token: String::new(),
            username: String::new(),
            password: String::new(),
            timeout_ms: 10_000,
        }
    }
}

impl RelayConfig {
    pub fn validate(&self) -> Result<(), Error> {
        if self.timeout_ms < 1000 {
            return Err(Error::Invalid(
                "relay timeout_ms must be at least 1000".into(),
            ));
        }
        if !self.password.is_empty() && self.username.is_empty() {
            return Err(Error::Invalid(
                "relay username is required when a password is set".into(),
            ));
        }
        if !self.enabled {
            return Ok(());
        }
        if self.url.is_empty() {
            return Err(Error::Invalid(
                "relay url is required when the relay is enabled".into(),
            ));
        }
        // Never echo the url in the error: it may embed credentials.
        let url = url::Url::parse(&self.url)
            .map_err(|_| Error::Invalid("relay url is not a valid URL".into()))?;
        if !matches!(url.scheme(), "http" | "https" | "ws" | "wss") {
            return Err(Error::Invalid(
                "relay url must use http, https, ws or wss".into(),
            ));
        }
        if url.host_str().is_none_or(str::is_empty) {
            return Err(Error::Invalid("relay url has no host".into()));
        }
        // Same rule as the transport's tunnel_url; the url is never echoed
        // because its userinfo may hold a password.
        if !url.username().is_empty() || url.password().is_some() {
            return Err(Error::Invalid(
                "relay url must not embed credentials; use token or username/password".into(),
            ));
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err(Error::Invalid(
                "relay url must not have a query or fragment".into(),
            ));
        }
        Ok(())
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            schema: SCHEMA_VERSION,
            web: WebConfig::default(),
            proxy: ProxyConfig::default(),
            relay: RelayConfig::default(),
        }
    }
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            bind: SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 8787),
            username: "admin".into(),
            password_hash: None,
            jwt_secret: None,
            jwt_ttl_minutes: 720,
        }
    }
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            bind: SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 3333),
            http: true,
            https: false,
            socks5: false,
            username: "proxy".into(),
            password_hash: None,
            tls_cert: None,
            tls_key: None,
            connect_timeout_ms: 10_000,
            max_connections: 512,
        }
    }
}

impl Config {
    pub fn validate(&self) -> Result<(), Error> {
        if self.schema != SCHEMA_VERSION {
            return Err(Error::UnsupportedSchema {
                found: self.schema,
                expected: SCHEMA_VERSION,
            });
        }
        if !self.proxy.http && !self.proxy.https && !self.proxy.socks5 {
            return Err(Error::Invalid("no proxy listener enabled".into()));
        }
        if self.proxy.username.is_empty() {
            return Err(Error::Invalid("proxy username is empty".into()));
        }
        if self.web.username.is_empty() {
            return Err(Error::Invalid("web username is empty".into()));
        }
        if !self.proxy.bind.ip().is_loopback() && self.proxy.password_hash.is_none() {
            return Err(Error::Invalid(
                "proxy bind is not loopback and no proxy password is set".into(),
            ));
        }
        if !self.web.bind.ip().is_loopback() && self.web.password_hash.is_none() {
            return Err(Error::Invalid(
                "web bind is not loopback and no web password is set".into(),
            ));
        }
        if self.proxy.https && (self.proxy.tls_cert.is_none() || self.proxy.tls_key.is_none()) {
            return Err(Error::Invalid(
                "https listener requires both tls_cert and tls_key".into(),
            ));
        }
        if self.proxy.connect_timeout_ms < 1000 {
            return Err(Error::Invalid(
                "connect_timeout_ms must be at least 1000".into(),
            ));
        }
        if self.proxy.max_connections == 0 {
            return Err(Error::Invalid(
                "max_connections must be greater than 0".into(),
            ));
        }
        self.relay.validate()?;
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Self, Error> {
        let text = fs::read_to_string(path)?;
        warn_if_permissive(path);
        let cfg: Self = toml::from_str(&text)?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn save(&self, path: &Path) -> Result<(), Error> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            create_private_dir(parent)?;
        }
        let text = toml::to_string_pretty(self)?;
        let tmp = tmp_path(path);
        write_private_file(&tmp, text.as_bytes())?;
        fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn default_path() -> Result<PathBuf, Error> {
        config_path_from(
            env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).as_deref(),
            env::var_os("HOME").map(PathBuf::from).as_deref(),
        )
        .ok_or_else(|| Error::Invalid("neither XDG_CONFIG_HOME nor HOME is set".into()))
    }
}

pub fn config_path_from(xdg: Option<&Path>, home: Option<&Path>) -> Option<PathBuf> {
    xdg.map(|d| d.join("proxy-pool/config.toml"))
        .or_else(|| home.map(|h| h.join(".config/proxy-pool/config.toml")))
}

fn tmp_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".tmp");
    PathBuf::from(name)
}

#[cfg(unix)]
fn warn_if_permissive(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = fs::metadata(path) {
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            tracing::warn!(
                path = %path.display(),
                mode = format_args!("{mode:04o}"),
                "config file is readable by other users; expected 0600"
            );
        }
    }
}

#[cfg(not(unix))]
fn warn_if_permissive(_path: &Path) {}

#[cfg(unix)]
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

#[cfg(not(unix))]
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(path)
}

#[cfg(unix)]
fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    // mode() only applies at creation; a pre-existing temp file keeps its mode.
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(bytes)?;
    file.sync_all()
}

#[cfg(not(unix))]
fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_valid() {
        assert!(Config::default().validate().is_ok());
    }

    #[test]
    fn public_proxy_bind_requires_credentials() {
        let mut cfg = Config::default();
        cfg.proxy.bind = "0.0.0.0:3333".parse().unwrap();
        assert!(matches!(cfg.validate(), Err(Error::Invalid(_))));
        cfg.proxy.password_hash = Some("$argon2id$fake".into());
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn https_listener_requires_cert_and_key() {
        let mut cfg = Config::default();
        cfg.proxy.https = true;
        assert!(matches!(cfg.validate(), Err(Error::Invalid(_))));
        cfg.proxy.tls_cert = Some("/tmp/cert.pem".into());
        cfg.proxy.tls_key = Some("/tmp/key.pem".into());
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn at_least_one_listener_must_be_enabled() {
        let mut cfg = Config::default();
        cfg.proxy.http = false;
        cfg.proxy.socks5 = false;
        assert!(matches!(cfg.validate(), Err(Error::Invalid(_))));
    }

    #[test]
    fn unknown_schema_is_rejected() {
        let mut cfg = Config::default();
        cfg.schema = 99;
        assert!(matches!(
            cfg.validate(),
            Err(Error::UnsupportedSchema {
                found: 99,
                expected: 1
            })
        ));
    }

    #[test]
    fn toml_roundtrip_preserves_config() {
        let cfg = Config::default();
        let text = toml::to_string_pretty(&cfg).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(cfg, back);
    }

    #[test]
    fn relay_defaults_are_disabled_and_valid() {
        let relay = RelayConfig::default();
        assert!(!relay.enabled);
        assert!(relay.url.is_empty());
        assert_eq!(relay.timeout_ms, 10_000);
        assert!(Config::default().validate().is_ok());
    }

    #[test]
    fn relay_enabled_requires_a_url() {
        let mut cfg = Config::default();
        cfg.relay.enabled = true;
        assert!(matches!(cfg.validate(), Err(Error::Invalid(_))));
        cfg.relay.url = "https://relay.example".into();
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn relay_url_must_be_http_or_ws_with_a_host() {
        let mut cfg = Config::default();
        cfg.relay.enabled = true;
        for url in [
            "not a url",
            "relay.example",
            "https://",
            "ftp://relay.example",
        ] {
            cfg.relay.url = url.into();
            assert!(matches!(cfg.validate(), Err(Error::Invalid(_))), "{url}");
        }
        for url in [
            "https://relay.example",
            "http://relay.example:8787",
            "wss://relay.example/tunnel",
            "ws://127.0.0.1:8787",
        ] {
            cfg.relay.url = url.into();
            assert!(cfg.validate().is_ok(), "{url}");
        }
    }

    #[test]
    fn relay_url_with_credentials_is_rejected_without_echoing_them() {
        let mut cfg = Config::default();
        cfg.relay.enabled = true;
        cfg.relay.url = "https://relay-user:not-a-secret@relay.example".into();
        let embedded = url::Url::parse(&cfg.relay.url)
            .expect("test url parses")
            .password()
            .expect("test url carries a password")
            .to_string();
        let err = cfg
            .validate()
            .expect_err("a credential-bearing url must be rejected");
        assert!(matches!(err, Error::Invalid(_)));
        let message = err.to_string();
        assert!(
            !message.contains(&embedded),
            "the embedded password must not be printed"
        );

        for url in ["https://relay.example?q=1", "https://relay.example#frag"] {
            cfg.relay.url = url.into();
            assert!(matches!(cfg.validate(), Err(Error::Invalid(_))), "{url}");
        }
    }

    #[test]
    fn relay_timeout_below_one_second_is_invalid() {
        let mut cfg = Config::default();
        cfg.relay.timeout_ms = 999;
        assert!(matches!(cfg.validate(), Err(Error::Invalid(_))));
        cfg.relay.timeout_ms = 1000;
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn relay_password_requires_a_username() {
        let mut cfg = Config::default();
        cfg.relay.password = "relay-password".into();
        assert!(matches!(cfg.validate(), Err(Error::Invalid(_))));
        cfg.relay.username = "relay-user".into();
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn m1_toml_without_relay_still_loads() {
        let text = r#"
schema = 1

[web]
bind = "127.0.0.1:8787"

[proxy]
bind = "127.0.0.1:3333"
"#;
        let cfg: Config = toml::from_str(text).unwrap();
        assert_eq!(cfg.relay, RelayConfig::default());
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn relay_fields_survive_a_toml_roundtrip() {
        let mut cfg = Config::default();
        cfg.relay = RelayConfig {
            enabled: true,
            url: "https://relay.example".into(),
            token: "relay-token".into(),
            username: "relay-user".into(),
            password: "relay-password".into(),
            timeout_ms: 5000,
        };
        let text = toml::to_string_pretty(&cfg).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(cfg.relay, back.relay);
    }

    #[test]
    fn relay_debug_redacts_credentials() {
        let relay = RelayConfig {
            enabled: true,
            url: "https://relay.example".into(),
            token: "secret-token-value".into(),
            username: "relay-user".into(),
            password: "secret-password-value".into(),
            timeout_ms: 1000,
        };
        let debug = format!("{relay:?}");
        assert!(
            !debug.contains("secret-token-value"),
            "token must not be printed"
        );
        assert!(
            !debug.contains("secret-password-value"),
            "password must not be printed"
        );
        assert!(debug.contains("relay.example"), "endpoint stays visible");
    }

    #[cfg(unix)]
    #[test]
    fn save_forces_0600_on_a_preexisting_temp_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let tmp = tmp_path(&path);
        fs::write(&tmp, "").unwrap();
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644)).unwrap();

        Config::default().save(&path).unwrap();

        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
