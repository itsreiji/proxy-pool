use std::{
    collections::HashSet,
    env, fmt, fs,
    io::Write,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{error::Error, strategy::Strategy};

pub const SCHEMA_VERSION: u32 = 1;

/// Admission cap upper bound: the proxy builds a semaphore from this value.
pub const MAX_CONNECTIONS: usize = 1_000_000;

/// Per-endpoint concurrency upper bound.
///
/// The proxy builds one semaphore per endpoint from this value, so the limit
/// stays well below `tokio::sync::Semaphore::MAX_PERMITS`. The console's
/// endpoint form mirrors it.
pub const MAX_ENDPOINT_CONCURRENT: usize = 65_535;

/// Accepted web session lifetime range, in minutes (one minute to one week).
pub const MIN_JWT_TTL_MINUTES: u64 = 1;
pub const MAX_JWT_TTL_MINUTES: u64 = 10_080;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub schema: u32,
    pub web: WebConfig,
    pub proxy: ProxyConfig,
    pub relay: RelayConfig,
    pub endpoints: Vec<EndpointConfig>,
    pub pools: Vec<PoolConfig>,
    pub bindings: Vec<BindingConfig>,
}

/// Web UI listener settings.
///
/// The password hash and JWT secret are write-only secrets: the manual
/// [`fmt::Debug`] implementation redacts them so a logged config can never
/// leak them.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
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

impl fmt::Debug for WebConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebConfig")
            .field("bind", &self.bind)
            .field("username", &self.username)
            .field(
                "password_hash",
                &self.password_hash.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "jwt_secret",
                &self.jwt_secret.as_ref().map(|_| "<redacted>"),
            )
            .field("jwt_ttl_minutes", &self.jwt_ttl_minutes)
            .finish()
    }
}

/// Proxy listener settings.
///
/// The password hash is a write-only secret: the manual [`fmt::Debug`]
/// implementation redacts it so a logged config can never leak it.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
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

impl fmt::Debug for ProxyConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyConfig")
            .field("bind", &self.bind)
            .field("http", &self.http)
            .field("https", &self.https)
            .field("socks5", &self.socks5)
            .field("username", &self.username)
            .field(
                "password_hash",
                &self.password_hash.as_ref().map(|_| "<redacted>"),
            )
            .field("tls_cert", &self.tls_cert)
            .field("tls_key", &self.tls_key)
            .field("connect_timeout_ms", &self.connect_timeout_ms)
            .field("max_connections", &self.max_connections)
            .finish()
    }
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

/// One relay endpoint that can carry tunnels or fetch requests.
///
/// `auth` holds write-only secrets; its [`fmt::Debug`] is redacted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EndpointConfig {
    pub id: String,
    pub name: String,
    pub kind: EndpointKind,
    /// Worker root URL, e.g. `https://magpie-relay-1.example.workers.dev`.
    pub endpoint: String,
    pub capabilities: Vec<Capability>,
    pub auth: EndpointAuth,
    /// Exact canonical HTTPS origins; an empty list authorizes no fetch.
    pub allowed_origins: Vec<String>,
    pub enabled: bool,
    pub timeout_ms: u64,
    pub max_retries: u32,
    pub max_concurrent: usize,
    pub health_interval_s: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EndpointKind {
    Cloudflare,
    Vercel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Capability {
    Tunnel,
    Fetch,
}

/// Endpoint credentials.
///
/// The token and password are write-only secrets: the manual [`fmt::Debug`]
/// implementation redacts them so a logged config can never leak them.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum EndpointAuth {
    Token { token: String },
    Basic { user: String, pass: String },
}

impl fmt::Debug for EndpointAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Token { .. } => f
                .debug_struct("Token")
                .field("token", &"<redacted>")
                .finish(),
            Self::Basic { user, .. } => f
                .debug_struct("Basic")
                .field("user", user)
                .field("pass", &"<redacted>")
                .finish(),
        }
    }
}

impl Default for EndpointAuth {
    fn default() -> Self {
        Self::Token {
            token: String::new(),
        }
    }
}

/// Tunnel settings for an endpoint, independent of routing eligibility.
pub fn relay_for_endpoint(endpoint: &EndpointConfig) -> RelayConfig {
    let (token, username, password) = match &endpoint.auth {
        EndpointAuth::Token { token } => (token.clone(), String::new(), String::new()),
        EndpointAuth::Basic { user, pass } => (String::new(), user.clone(), pass.clone()),
    };
    RelayConfig {
        enabled: true,
        url: endpoint.endpoint.clone(),
        token,
        username,
        password,
        timeout_ms: endpoint.timeout_ms,
    }
}

/// A named group of endpoints selected by one [`Strategy`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PoolConfig {
    pub id: String,
    pub name: String,
    pub strategy: Strategy,
    pub sticky_window_minutes: u64,
    pub members: Vec<PoolMember>,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PoolMember {
    /// Referenced endpoint id.
    pub endpoint: String,
    pub enabled: bool,
    /// Relative weight for [`Strategy::Weighted`].
    pub weight: u32,
}

/// Binds a client (a listener id, or `*`) to an ordered list of pools.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BindingConfig {
    pub client: String,
    pub pool_ids: Vec<String>,
    pub allow_legacy_fallback: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            schema: SCHEMA_VERSION,
            web: WebConfig::default(),
            proxy: ProxyConfig::default(),
            relay: RelayConfig::default(),
            endpoints: Vec::new(),
            pools: Vec::new(),
            bindings: Vec::new(),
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

impl Default for EndpointConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            kind: EndpointKind::Cloudflare,
            endpoint: String::new(),
            capabilities: Vec::new(),
            auth: EndpointAuth::default(),
            allowed_origins: Vec::new(),
            enabled: true,
            timeout_ms: 20_000,
            max_retries: 1,
            max_concurrent: 32,
            health_interval_s: 60,
        }
    }
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            strategy: Strategy::default(),
            sticky_window_minutes: 30,
            members: Vec::new(),
            enabled: true,
        }
    }
}

impl Default for PoolMember {
    fn default() -> Self {
        Self {
            endpoint: String::new(),
            enabled: true,
            weight: 1,
        }
    }
}

impl Default for BindingConfig {
    fn default() -> Self {
        Self {
            client: "*".into(),
            pool_ids: Vec::new(),
            allow_legacy_fallback: false,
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
        if self.proxy.max_connections == 0 || self.proxy.max_connections > MAX_CONNECTIONS {
            return Err(Error::Invalid(format!(
                "max_connections must be between 1 and {MAX_CONNECTIONS}"
            )));
        }
        if self.web.jwt_ttl_minutes == 0 || self.web.jwt_ttl_minutes > MAX_JWT_TTL_MINUTES {
            return Err(Error::Invalid(format!(
                "jwt_ttl_minutes must be between 1 and {MAX_JWT_TTL_MINUTES}"
            )));
        }
        self.relay.validate()?;
        self.validate_pools()?;
        Ok(())
    }

    /// Validates the endpoint, pool and binding arrays.
    ///
    /// Error messages name an endpoint id or index, never a credential or an
    /// endpoint URL (which may embed userinfo).
    fn validate_pools(&self) -> Result<(), Error> {
        let mut endpoint_ids: HashSet<&str> = HashSet::new();
        let mut endpoint_names: HashSet<String> = HashSet::new();
        for (index, endpoint) in self.endpoints.iter().enumerate() {
            let label = if endpoint.id.is_empty() {
                format!("endpoint #{index}")
            } else {
                format!("endpoint '{}'", endpoint.id)
            };
            if endpoint.id.is_empty() {
                return Err(Error::Invalid(format!("{label}: id is empty")));
            }
            if !endpoint.id.starts_with("ep_") {
                return Err(Error::Invalid(format!("{label}: id must start with 'ep_'")));
            }
            if !endpoint_ids.insert(endpoint.id.as_str()) {
                return Err(Error::Invalid(format!("{label}: duplicate id")));
            }
            if endpoint.name.is_empty() {
                return Err(Error::Invalid(format!("{label}: name is empty")));
            }
            if !endpoint_names.insert(endpoint.name.to_lowercase()) {
                return Err(Error::Invalid(format!(
                    "{label}: duplicate name (names are case-insensitive)"
                )));
            }
            // The url is never echoed: it may embed credentials.
            let url = url::Url::parse(&endpoint.endpoint)
                .map_err(|_| Error::Invalid(format!("{label}: endpoint url is not a valid URL")))?;
            if url.scheme() != "https" {
                return Err(Error::Invalid(format!(
                    "{label}: endpoint url must use https"
                )));
            }
            if url.host_str().is_none_or(str::is_empty) {
                return Err(Error::Invalid(format!("{label}: endpoint url has no host")));
            }
            if !url.username().is_empty() || url.password().is_some() {
                return Err(Error::Invalid(format!(
                    "{label}: endpoint url must not embed credentials; use auth"
                )));
            }
            if url.query().is_some() || url.fragment().is_some() {
                return Err(Error::Invalid(format!(
                    "{label}: endpoint url must not have a query or fragment"
                )));
            }
            if endpoint.capabilities.is_empty() {
                return Err(Error::Invalid(format!(
                    "{label}: at least one capability is required"
                )));
            }
            for (position, capability) in endpoint.capabilities.iter().enumerate() {
                if endpoint.capabilities[..position].contains(capability) {
                    return Err(Error::Invalid(format!("{label}: duplicate capability")));
                }
            }
            if endpoint.kind == EndpointKind::Vercel
                && endpoint.capabilities.contains(&Capability::Tunnel)
            {
                return Err(Error::Invalid(format!(
                    "{label}: a vercel endpoint is fetch-only"
                )));
            }
            match &endpoint.auth {
                EndpointAuth::Token { token } if token.is_empty() => {
                    return Err(Error::Invalid(format!("{label}: auth token is empty")));
                }
                EndpointAuth::Basic { user, pass } if user.is_empty() || pass.is_empty() => {
                    return Err(Error::Invalid(format!(
                        "{label}: basic auth requires both a user and a pass"
                    )));
                }
                _ => {}
            }
            if endpoint.timeout_ms < 1000 {
                return Err(Error::Invalid(format!(
                    "{label}: timeout_ms must be at least 1000"
                )));
            }
            if endpoint.max_concurrent == 0 || endpoint.max_concurrent > MAX_ENDPOINT_CONCURRENT {
                return Err(Error::Invalid(format!(
                    "{label}: max_concurrent must be between 1 and {MAX_ENDPOINT_CONCURRENT}"
                )));
            }
            if endpoint.health_interval_s == 0 {
                return Err(Error::Invalid(format!(
                    "{label}: health_interval_s must be greater than 0"
                )));
            }
            if endpoint.max_retries > 8 {
                return Err(Error::Invalid(format!(
                    "{label}: max_retries must be at most 8"
                )));
            }
            crate::fetch::OriginPolicy::new(&endpoint.allowed_origins).map_err(|_| {
                Error::Invalid(format!(
                    "{label}: allowed_origins must contain canonical HTTPS origins"
                ))
            })?;
        }

        let mut pool_ids: HashSet<&str> = HashSet::new();
        let mut pool_names: HashSet<String> = HashSet::new();
        for (index, pool) in self.pools.iter().enumerate() {
            let label = if pool.id.is_empty() {
                format!("pool #{index}")
            } else {
                format!("pool '{}'", pool.id)
            };
            if pool.id.is_empty() {
                return Err(Error::Invalid(format!("{label}: id is empty")));
            }
            if !pool.id.starts_with("pool_") {
                return Err(Error::Invalid(format!(
                    "{label}: id must start with 'pool_'"
                )));
            }
            if !pool_ids.insert(pool.id.as_str()) {
                return Err(Error::Invalid(format!("{label}: duplicate id")));
            }
            if pool.name.is_empty() {
                return Err(Error::Invalid(format!("{label}: name is empty")));
            }
            if !pool_names.insert(pool.name.to_lowercase()) {
                return Err(Error::Invalid(format!(
                    "{label}: duplicate name (names are case-insensitive)"
                )));
            }
            let mut members: HashSet<&str> = HashSet::new();
            for member in &pool.members {
                if !endpoint_ids.contains(member.endpoint.as_str()) {
                    return Err(Error::Invalid(format!(
                        "{label}: member references unknown endpoint '{}'",
                        member.endpoint
                    )));
                }
                if !members.insert(member.endpoint.as_str()) {
                    return Err(Error::Invalid(format!(
                        "{label}: duplicate member '{}'",
                        member.endpoint
                    )));
                }
                if member.weight == 0 {
                    return Err(Error::Invalid(format!(
                        "{label}: member '{}' weight must be at least 1",
                        member.endpoint
                    )));
                }
            }
        }

        let mut clients: HashSet<&str> = HashSet::new();
        for binding in &self.bindings {
            if binding.client.is_empty() {
                return Err(Error::Invalid("binding client is empty".into()));
            }
            if !clients.insert(binding.client.as_str()) {
                return Err(Error::Invalid(format!(
                    "duplicate binding for client '{}'",
                    binding.client
                )));
            }
            let mut pool_refs: HashSet<&str> = HashSet::new();
            for pool_id in &binding.pool_ids {
                if !pool_ids.contains(pool_id.as_str()) {
                    return Err(Error::Invalid(format!(
                        "binding for client '{}' references unknown pool '{}'",
                        binding.client, pool_id
                    )));
                }
                if !pool_refs.insert(pool_id.as_str()) {
                    return Err(Error::Invalid(format!(
                        "binding for client '{}' lists pool '{}' twice",
                        binding.client, pool_id
                    )));
                }
            }
        }
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Self, Error> {
        let text = fs::read_to_string(path)?;
        warn_if_permissive(path);
        let cfg: Self = toml::from_str(&text).map_err(|err| sanitized_toml_error(&err, &text))?;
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
        if let Err(error) = fs::rename(&tmp, path) {
            // The temp file holds secrets (token, password hash); never leave
            // it behind when the atomic swap fails.
            let _ = fs::remove_file(&tmp);
            return Err(error.into());
        }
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

/// Turns a TOML parse error into a message with only its position.
///
/// `toml::de::Error`'s own Display quotes the offending source line, which may
/// contain a credential. The span and the input are used to compute the line
/// and column instead, and the source content is never echoed.
fn sanitized_toml_error(err: &toml::de::Error, text: &str) -> Error {
    let Some(span) = err.span() else {
        return Error::Invalid("TOML parse error".into());
    };
    let offset = span.start.min(text.len());
    // get() never panics on a non-boundary offset; an empty prefix then
    // reports the start of the file.
    let before = text.get(..offset).unwrap_or("");
    let mut line = 1;
    let mut column = 1;
    for ch in before.chars() {
        if ch == '\n' {
            line += 1;
            column = 1;
        } else {
            column += 1;
        }
    }
    Error::Invalid(format!("TOML parse error at line {line}, column {column}"))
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
    fn relay_for_endpoint_preserves_tunnel_settings_for_both_auth_forms() {
        for auth in [
            EndpointAuth::Token {
                token: ["fixture", "token"].join("-"),
            },
            EndpointAuth::Basic {
                user: "fixture".into(),
                pass: ["fixture", "pass"].join("-"),
            },
        ] {
            let endpoint = EndpointConfig {
                endpoint: "https://relay.example/custom/tunnel".into(),
                enabled: false,
                auth,
                timeout_ms: 1234,
                ..EndpointConfig::default()
            };
            let relay = relay_for_endpoint(&endpoint);
            assert!(
                relay.enabled,
                "manual testing does not change relay semantics"
            );
            assert_eq!(relay.url, "https://relay.example/custom/tunnel");
            assert_eq!(relay.timeout_ms, 1234);
            match &endpoint.auth {
                EndpointAuth::Token { token } => {
                    assert!(relay.token == *token);
                    assert!(relay.username.is_empty() && relay.password.is_empty());
                }
                EndpointAuth::Basic { user, pass } => {
                    assert!(relay.token.is_empty());
                    assert!(relay.username == *user && relay.password == *pass);
                }
            }
        }
    }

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
    fn runtime_limits_accept_boundaries_and_reject_values_outside_them() {
        let mut cfg = Config::default();
        cfg.proxy.max_connections = 1_000_000;
        cfg.web.jwt_ttl_minutes = 1;
        assert!(cfg.validate().is_ok(), "the minimum and maximum are valid");

        cfg.proxy.max_connections = 1_000_001;
        assert_invalid(&cfg);

        cfg.proxy.max_connections = 1_000_000;
        cfg.web.jwt_ttl_minutes = 0;
        assert_invalid(&cfg);

        cfg.web.jwt_ttl_minutes = 10_080;
        assert!(cfg.validate().is_ok(), "one week is a valid session TTL");
        cfg.web.jwt_ttl_minutes = 10_081;
        assert_invalid(&cfg);
    }

    #[test]
    fn runtime_limits_are_enforced_when_loading_toml() {
        let dir = tempfile::tempdir().expect("a temp directory");
        let path = dir.path().join("config.toml");
        for (max_connections, jwt_ttl_minutes) in [(1_000_001, 720), (512, 0), (512, 10_081)] {
            let mut cfg = Config::default();
            cfg.proxy.max_connections = max_connections;
            cfg.web.jwt_ttl_minutes = jwt_ttl_minutes;
            fs::write(&path, toml::to_string(&cfg).expect("config serializes"))
                .expect("invalid test config writes");
            assert!(Config::load(&path).is_err(), "unsafe config is rejected");
        }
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

    #[test]
    fn config_debug_redacts_every_secret() {
        let mut cfg = Config::default();
        cfg.web.password_hash = Some("dummy-web-password-hash".into());
        cfg.web.jwt_secret = Some("dummy-web-jwt-secret".into());
        cfg.proxy.password_hash = Some("dummy-proxy-password-hash".into());
        cfg.relay.token = "dummy-relay-token".into();
        cfg.relay.password = "dummy-relay-password".into();
        cfg.endpoints = vec![test_endpoint()];
        cfg.endpoints[0].auth = EndpointAuth::Basic {
            user: "alice".into(),
            pass: "dummy-endpoint-password".into(),
        };

        let debug = format!("{cfg:?}");
        for secret in [
            "dummy-web-password-hash",
            "dummy-web-jwt-secret",
            "dummy-proxy-password-hash",
            "dummy-relay-token",
            "dummy-relay-password",
            "dummy-endpoint-password",
        ] {
            assert!(
                !debug.contains(secret),
                "a config secret must not be printed"
            );
        }
        assert_eq!(
            debug.matches("<redacted>").count(),
            6,
            "every secret is redacted"
        );
        assert!(
            debug.contains("jwt_ttl_minutes"),
            "plain fields stay visible"
        );
        assert!(
            debug.contains("max_connections"),
            "plain fields stay visible"
        );
    }

    fn test_endpoint() -> EndpointConfig {
        EndpointConfig {
            id: "ep_0123456789abcdef".into(),
            name: "primary".into(),
            endpoint: "https://relay.example".into(),
            capabilities: vec![Capability::Tunnel],
            auth: EndpointAuth::Token {
                token: "test-token".into(),
            },
            ..EndpointConfig::default()
        }
    }

    fn test_pool() -> PoolConfig {
        PoolConfig {
            id: "pool_0123456789abcdef".into(),
            name: "default".into(),
            members: vec![PoolMember {
                endpoint: "ep_0123456789abcdef".into(),
                ..PoolMember::default()
            }],
            ..PoolConfig::default()
        }
    }

    fn test_binding() -> BindingConfig {
        BindingConfig {
            client: "*".into(),
            pool_ids: vec!["pool_0123456789abcdef".into()],
            ..BindingConfig::default()
        }
    }

    fn pool_config() -> Config {
        let mut cfg = Config::default();
        cfg.endpoints = vec![test_endpoint()];
        cfg.pools = vec![test_pool()];
        cfg.bindings = vec![test_binding()];
        cfg
    }

    fn assert_invalid(cfg: &Config) -> String {
        let err = cfg.validate().expect_err("config must be rejected");
        assert!(matches!(err, Error::Invalid(_)), "unexpected error: {err}");
        err.to_string()
    }

    #[test]
    fn pool_config_defaults_load() {
        let cfg = Config::default();
        assert!(cfg.endpoints.is_empty());
        assert!(cfg.pools.is_empty());
        assert!(cfg.bindings.is_empty());

        let endpoint = EndpointConfig::default();
        assert_eq!(endpoint.kind, EndpointKind::Cloudflare);
        assert!(endpoint.enabled);
        assert_eq!(endpoint.timeout_ms, 20_000);
        assert_eq!(endpoint.max_retries, 1);
        assert_eq!(endpoint.max_concurrent, 32);
        assert_eq!(endpoint.health_interval_s, 60);
        assert!(endpoint.capabilities.is_empty());
        assert!(endpoint.allowed_origins.is_empty());
        assert_eq!(
            endpoint.auth,
            EndpointAuth::Token {
                token: String::new()
            }
        );

        let pool = PoolConfig::default();
        assert_eq!(pool.strategy, Strategy::RoundRobin);
        assert_eq!(pool.sticky_window_minutes, 30);
        assert!(pool.enabled);

        let member = PoolMember::default();
        assert!(member.enabled);
        assert_eq!(member.weight, 1);

        let binding = BindingConfig::default();
        assert_eq!(binding.client, "*");
        assert!(binding.pool_ids.is_empty());
        assert!(!binding.allow_legacy_fallback);
    }

    #[test]
    fn m2_toml_without_pool_arrays_still_loads() {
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
"#;
        let cfg: Config = toml::from_str(text).unwrap();
        assert!(cfg.endpoints.is_empty());
        assert!(cfg.pools.is_empty());
        assert!(cfg.bindings.is_empty());
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn toml_parse_errors_do_not_echo_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let secret = "dummy-secret-value";
        // The bare token value is invalid TOML; the raw error would quote the
        // line, so this asserts the sanitized error does not.
        let text = format!(
            r#"
schema = 1

[[endpoints]]
id = "ep_0123456789abcdef"
name = "primary"
endpoint = "https://relay.example"
capabilities = ["tunnel"]
auth = {{ type = "token", token = {secret} }}
"#
        );
        fs::write(&path, text).unwrap();

        let err = Config::load(&path).expect_err("malformed TOML must fail");
        assert!(matches!(err, Error::Invalid(_)), "unexpected error: {err}");
        let message = err.to_string();
        assert!(
            !message.contains(secret),
            "the secret must not be printed: {message}"
        );
        assert!(
            message.contains("line 9") && message.contains("column"),
            "the position is reported: {message}"
        );
    }

    #[test]
    fn full_pool_config_roundtrips() {
        let cfg = pool_config();
        assert!(cfg.validate().is_ok());
        let text = toml::to_string_pretty(&cfg).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(cfg, back);
    }

    #[test]
    fn endpoint_auth_debug_redacts_credentials() {
        let token = EndpointAuth::Token {
            token: "secret-token-value".into(),
        };
        let debug = format!("{token:?}");
        assert!(
            !debug.contains("secret-token-value"),
            "token must not be printed"
        );
        assert!(debug.contains("<redacted>"), "token is redacted");
        assert!(debug.contains("Token"), "variant stays visible");

        let basic = EndpointAuth::Basic {
            user: "alice".into(),
            pass: "secret-password-value".into(),
        };
        let debug = format!("{basic:?}");
        assert!(
            !debug.contains("secret-password-value"),
            "password must not be printed"
        );
        assert!(debug.contains("<redacted>"), "password is redacted");
        assert!(debug.contains("alice"), "user stays visible");
    }

    #[test]
    fn endpoint_id_must_start_with_ep() {
        let mut cfg = pool_config();
        cfg.endpoints[0].id = "pool_0123456789abcdef".into();
        // Keep the member reference pointing at the same id, so only the
        // prefix rule can reject this config.
        cfg.pools[0].members[0].endpoint = "pool_0123456789abcdef".into();
        let message = assert_invalid(&cfg);
        assert!(
            message.contains("id must start with 'ep_'"),
            "expected the prefix error, got: {message}"
        );
    }

    #[test]
    fn endpoint_ids_must_be_unique() {
        let mut cfg = pool_config();
        let mut second = test_endpoint();
        second.name = "secondary".into();
        cfg.endpoints.push(second);
        assert_invalid(&cfg);
    }

    #[test]
    fn endpoint_names_must_be_unique_case_insensitively() {
        let mut cfg = pool_config();
        let mut second = test_endpoint();
        second.id = "ep_fedcba9876543210".into();
        second.name = "PRIMARY".into();
        cfg.endpoints.push(second);
        assert_invalid(&cfg);
    }

    #[test]
    fn endpoint_names_must_not_be_empty() {
        let mut cfg = pool_config();
        cfg.endpoints[0].name.clear();
        assert_invalid(&cfg);
    }

    #[test]
    fn pool_id_must_start_with_pool() {
        let mut cfg = pool_config();
        cfg.pools[0].id = "ep_0123456789abcdef".into();
        cfg.bindings[0].pool_ids = vec!["ep_0123456789abcdef".into()];
        assert_invalid(&cfg);
    }

    #[test]
    fn pool_ids_must_be_unique() {
        let mut cfg = pool_config();
        let mut second = test_pool();
        second.name = "second".into();
        cfg.pools.push(second);
        assert_invalid(&cfg);
    }

    #[test]
    fn pool_names_must_be_unique_case_insensitively() {
        let mut cfg = pool_config();
        let mut second = test_pool();
        second.id = "pool_fedcba9876543210".into();
        second.name = "DEFAULT".into();
        cfg.pools.push(second);
        assert_invalid(&cfg);
    }

    #[test]
    fn pool_names_must_not_be_empty() {
        let mut cfg = pool_config();
        cfg.pools[0].name.clear();
        assert_invalid(&cfg);
    }

    #[test]
    fn endpoint_url_must_be_https_with_a_host() {
        let mut cfg = pool_config();
        for url in [
            "not a url",
            "relay.example",
            "https://",
            "http://relay.example",
            "https://relay.example?q=1",
            "https://relay.example#frag",
        ] {
            cfg.endpoints[0].endpoint = url.into();
            assert_invalid(&cfg);
        }
        cfg.endpoints[0].endpoint = "https://relay.example/path".into();
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn endpoint_url_with_credentials_is_rejected_without_echoing_them() {
        let mut cfg = pool_config();
        cfg.endpoints[0].endpoint = "https://relay-user:embedded-secret@relay.example".into();
        let embedded = url::Url::parse(&cfg.endpoints[0].endpoint)
            .expect("test url parses")
            .password()
            .expect("test url carries a password")
            .to_string();
        let message = assert_invalid(&cfg);
        assert!(
            !message.contains(&embedded),
            "the embedded password must not be printed"
        );
    }

    #[test]
    fn endpoint_capabilities_must_not_be_empty() {
        let mut cfg = pool_config();
        cfg.endpoints[0].capabilities.clear();
        assert_invalid(&cfg);
    }

    #[test]
    fn endpoint_capabilities_must_not_repeat() {
        let mut cfg = pool_config();
        cfg.endpoints[0].capabilities = vec![Capability::Tunnel, Capability::Tunnel];
        assert_invalid(&cfg);
    }

    #[test]
    fn vercel_endpoint_is_fetch_only() {
        let mut cfg = pool_config();
        cfg.endpoints[0].kind = EndpointKind::Vercel;
        cfg.endpoints[0].capabilities = vec![Capability::Tunnel];
        assert_invalid(&cfg);
        cfg.endpoints[0].capabilities = vec![Capability::Fetch];
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn endpoint_auth_must_have_credentials() {
        let mut cfg = pool_config();
        cfg.endpoints[0].auth = EndpointAuth::Token {
            token: String::new(),
        };
        assert_invalid(&cfg);
        cfg.endpoints[0].auth = EndpointAuth::Basic {
            user: String::new(),
            pass: "secret".into(),
        };
        assert_invalid(&cfg);
        cfg.endpoints[0].auth = EndpointAuth::Basic {
            user: "alice".into(),
            pass: String::new(),
        };
        assert_invalid(&cfg);
        cfg.endpoints[0].auth = EndpointAuth::Basic {
            user: "alice".into(),
            pass: "secret".into(),
        };
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn endpoint_timeout_below_one_second_is_invalid() {
        let mut cfg = pool_config();
        cfg.endpoints[0].timeout_ms = 999;
        assert_invalid(&cfg);
        cfg.endpoints[0].timeout_ms = 1000;
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn endpoint_max_concurrent_must_be_positive() {
        let mut cfg = pool_config();
        cfg.endpoints[0].max_concurrent = 0;
        assert_invalid(&cfg);
    }

    #[test]
    fn endpoint_max_concurrent_is_capped() {
        let mut cfg = pool_config();
        cfg.endpoints[0].max_concurrent = MAX_ENDPOINT_CONCURRENT;
        assert!(
            cfg.validate().is_ok(),
            "the last accepted value is valid at the boundary"
        );
        cfg.endpoints[0].max_concurrent = MAX_ENDPOINT_CONCURRENT + 1;
        let message = assert_invalid(&cfg);
        assert!(
            message.contains(&MAX_ENDPOINT_CONCURRENT.to_string()),
            "the limit is named: {message}"
        );
        cfg.endpoints[0].max_concurrent = usize::MAX;
        assert_invalid(&cfg);
    }

    #[test]
    fn endpoint_health_interval_must_be_positive() {
        let mut cfg = pool_config();
        cfg.endpoints[0].health_interval_s = 0;
        assert_invalid(&cfg);
    }

    #[test]
    fn endpoint_max_retries_is_capped() {
        let mut cfg = pool_config();
        cfg.endpoints[0].max_retries = 9;
        assert_invalid(&cfg);
        cfg.endpoints[0].max_retries = 8;
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn pool_member_must_reference_an_endpoint() {
        let mut cfg = pool_config();
        cfg.pools[0].members[0].endpoint = "ep_missing".into();
        assert_invalid(&cfg);
    }

    #[test]
    fn pool_member_cannot_repeat() {
        let mut cfg = pool_config();
        let member = cfg.pools[0].members[0].clone();
        cfg.pools[0].members.push(member);
        assert_invalid(&cfg);
    }

    #[test]
    fn pool_member_weight_must_be_positive() {
        let mut cfg = pool_config();
        cfg.pools[0].members[0].weight = 0;
        assert_invalid(&cfg);
    }

    #[test]
    fn binding_must_reference_a_pool() {
        let mut cfg = pool_config();
        cfg.bindings[0].pool_ids = vec!["pool_missing".into()];
        assert_invalid(&cfg);
    }

    #[test]
    fn binding_pool_ids_cannot_repeat() {
        let mut cfg = pool_config();
        let id = cfg.bindings[0].pool_ids[0].clone();
        cfg.bindings[0].pool_ids.push(id);
        assert_invalid(&cfg);
    }

    #[test]
    fn binding_clients_must_be_unique() {
        let mut cfg = pool_config();
        cfg.bindings.push(BindingConfig {
            client: "*".into(),
            ..BindingConfig::default()
        });
        assert_invalid(&cfg);
    }

    #[test]
    fn binding_client_must_not_be_empty() {
        let mut cfg = pool_config();
        cfg.bindings[0].client.clear();
        assert_invalid(&cfg);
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

    #[test]
    fn a_failed_rename_removes_the_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // Renaming a file onto a directory fails, which forces the atomic
        // swap to fail after the secret-bearing temp file was written.
        fs::create_dir(&path).unwrap();

        Config::default().save(&path).unwrap_err();

        assert!(
            !tmp_path(&path).exists(),
            "the temp file must not outlive a failed save"
        );
    }
}
