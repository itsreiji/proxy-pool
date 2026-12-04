use std::{
    net::{IpAddr, SocketAddr},
    path::PathBuf,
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

impl Default for Config {
    fn default() -> Self {
        Self {
            schema: SCHEMA_VERSION,
            web: WebConfig::default(),
            proxy: ProxyConfig::default(),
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
        Ok(())
    }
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
}
