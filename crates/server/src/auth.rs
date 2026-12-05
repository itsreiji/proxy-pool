//! Login, JWT sessions, CSRF protection and the session guard.
//!
//! The JWT secret is persisted in the config on first start and never logged
//! or returned. The session cookie is `HttpOnly`, `SameSite=Strict` and scoped
//! to `Path=/`; state-changing requests are also checked against a foreign
//! `Origin`/`Referer`.

use std::{
    convert::Infallible,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use axum::{
    Json,
    extract::{ConnectInfo, Extension, FromRequestParts, Request, State},
    http::{HeaderMap, HeaderValue, Method, header, request::Parts},
    middleware::Next,
    response::{IntoResponse, Response},
};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
use proxy_pool_core::{
    api::{LoginRequest, SessionInfo},
    auth::{constant_time_eq, verify_password},
    config::WebConfig,
};
use rand::RngExt;
use serde::{Deserialize, Serialize};
use serde_json::json;
use url::Url;

use crate::{ApiError, AppState, extract::ApiJson, rate_limit::RateLimiter, state::ConfigStore};

/// The session cookie name.
pub const COOKIE_NAME: &str = "pp_session";

/// The cookie that clears the session.
const CLEAR_COOKIE: &str = "pp_session=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0";

/// A validated session, inserted into the request extensions by the guard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub username: String,
    /// Unix seconds.
    pub expires_at: u64,
}

/// The JWT claims: subject, issue time and expiry (Unix seconds).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claims {
    pub sub: String,
    pub iat: u64,
    pub exp: u64,
}

/// Login, session and rate-limit state shared by every request.
///
/// The secret is deliberately not `Debug`: it must never reach a log line.
#[derive(Clone)]
pub struct AuthState {
    pub jwt_secret: [u8; 32],
    pub ttl: Duration,
    pub username: String,
    pub password_hash: Option<String>,
    pub limiter: RateLimiter,
    /// The web bind; a non-loopback bind is never open without a password.
    pub bind: SocketAddr,
}

impl AuthState {
    /// Builds the state from the running config, generating and persisting a
    /// JWT secret on first start.
    ///
    /// A failure to persist the secret is an error on purpose: the server must
    /// never run with an ephemeral secret that changes on every restart.
    pub fn from_store(store: &ConfigStore) -> Result<Self, ApiError> {
        let mut web = store.snapshot().web;
        let secret = match web
            .jwt_secret
            .as_deref()
            .filter(|secret| !secret.is_empty())
        {
            Some(secret) => secret_bytes(secret)?,
            None => {
                let generated = generate_secret();
                let hex = to_hex(&generated);
                store.mutate(|config| {
                    if config.web.jwt_secret.as_deref().is_none_or(str::is_empty) {
                        config.web.jwt_secret = Some(hex);
                    }
                    Ok(())
                })?;
                web = store.snapshot().web;
                match web.jwt_secret.as_deref() {
                    Some(secret) => secret_bytes(secret)?,
                    None => return Err(ApiError::internal("the web JWT secret was not saved")),
                }
            }
        };
        Ok(Self::from_web(&web, secret))
    }

    /// The state for an already-decoded secret.
    pub fn from_web(web: &WebConfig, jwt_secret: [u8; 32]) -> Self {
        Self {
            jwt_secret,
            ttl: Duration::from_secs(web.jwt_ttl_minutes.saturating_mul(60)),
            username: web.username.clone(),
            password_hash: web.password_hash.clone(),
            limiter: RateLimiter::new(),
            bind: web.bind,
        }
    }

    /// No login is configured and the bind is loopback: the API is open.
    pub fn is_open(&self) -> bool {
        self.password_hash.is_none() && self.bind.ip().is_loopback()
    }

    /// Issues a session token for the configured user.
    pub fn issue(&self, now: SystemTime) -> Result<(String, Claims), ApiError> {
        let iat = unix_seconds(now);
        let claims = Claims {
            sub: self.username.clone(),
            iat,
            exp: iat.saturating_add(self.ttl.as_secs()),
        };
        let token = encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &EncodingKey::from_secret(&self.jwt_secret)
                .map_err(|_| ApiError::internal("the session key is invalid"))?,
        )
        .map_err(|_| ApiError::internal("could not issue the session token"))?;
        Ok((token, claims))
    }

    /// Validates a session token; `None` for anything expired or tampered.
    pub fn verify(&self, token: &str) -> Option<Claims> {
        let mut validation = Validation::new(Algorithm::HS256);
        // No leeway: an expired token is refused at its expiry second.
        validation.leeway = 0;
        validation.validate_aud = false;
        validation.set_required_spec_claims(&["exp", "sub"]);
        // A token for another subject is refused even if it was signed with
        // this deployment's key (for example after a username change).
        validation.sub = Some(self.username.clone());
        decode::<Claims>(
            token,
            &DecodingKey::from_secret(&self.jwt_secret).ok()?,
            &validation,
        )
        .ok()
        .map(|data| data.claims)
    }

    /// The `Set-Cookie` value for a session token.
    pub fn cookie(&self, token: &str) -> String {
        format!(
            "{COOKIE_NAME}={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={}",
            self.ttl.as_secs()
        )
    }
}

fn generate_secret() -> [u8; 32] {
    let mut secret = [0u8; 32];
    rand::rng().fill(&mut secret);
    secret
}

fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;

    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        // Writing to a String cannot fail.
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Decodes the configured secret, which `init` writes as 32 bytes of hex.
///
/// The error never echoes the value.
fn secret_bytes(secret: &str) -> Result<[u8; 32], ApiError> {
    let message = || ApiError::internal("web jwt_secret must be 32 bytes of hex");
    let secret = secret.trim();
    if secret.len() != 64 {
        return Err(message());
    }
    let mut out = [0u8; 32];
    for (index, chunk) in secret.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let text = std::str::from_utf8(chunk).map_err(|_| message())?;
        out[index] = u8::from_str_radix(text, 16).map_err(|_| message())?;
    }
    Ok(out)
}

fn unix_seconds(now: SystemTime) -> u64 {
    now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// Formats Unix seconds as an RFC 3339 UTC timestamp.
pub fn rfc3339(seconds: u64) -> String {
    let days = (seconds / 86_400) as i64;
    let rest = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let (hour, minute, second) = (rest / 3600, (rest % 3600) / 60, rest % 60);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.to_owned())
}

fn is_state_changing(method: &Method) -> bool {
    matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    )
}

/// Accepts a request with no `Origin`/`Referer`, or one whose origin matches
/// the request's scheme, host and port. Anything unparsable is refused.
fn same_origin(headers: &HeaderMap, request_scheme: &str) -> bool {
    let Some(value) = headers
        .get(header::ORIGIN)
        .or_else(|| headers.get(header::REFERER))
    else {
        return true;
    };
    let Ok(raw) = value.to_str() else {
        return false;
    };
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") || url.scheme() != request_scheme {
        return false;
    }
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let default_port = if request_scheme == "https" { 443 } else { 80 };
    let (host_name, host_port) = split_host(host, default_port);
    let origin_host = url.host_str().unwrap_or_default();
    normalize_host(origin_host).eq_ignore_ascii_case(normalize_host(host_name))
        && url.port_or_known_default() == Some(host_port)
}

fn normalize_host(host: &str) -> &str {
    host.trim_start_matches('[').trim_end_matches(']')
}

fn split_host(host: &str, default_port: u16) -> (&str, u16) {
    if let Some(rest) = host.strip_prefix('[')
        && let Some((name, tail)) = rest.split_once(']')
    {
        let port = tail
            .strip_prefix(':')
            .and_then(|port| port.parse().ok())
            .unwrap_or(default_port);
        return (name, port);
    }
    match host.rsplit_once(':') {
        Some((name, port)) if !name.contains(':') => (name, port.parse().unwrap_or(default_port)),
        _ => (host, default_port),
    }
}

/// Refuses a state-changing request whose origin is not this server.
pub async fn csrf_check(request: Request, next: Next) -> Response {
    // The web server is plain HTTP in M5; an absolute-form URI still carries
    // its own scheme.
    let scheme = request.uri().scheme_str().unwrap_or("http").to_owned();
    if is_state_changing(request.method()) && !same_origin(request.headers(), &scheme) {
        return ApiError::forbidden("cross-origin request refused").into_response();
    }
    next.run(request).await
}

/// The peer address of the request, when the server was started with
/// connect info. Loopback otherwise: tests and in-process calls have no peer.
#[derive(Debug, Clone, Copy)]
pub struct ClientIp(pub IpAddr);

impl<S: Send + Sync> FromRequestParts<S> for ClientIp {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let ip = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map_or(IpAddr::V4(Ipv4Addr::LOCALHOST), |ConnectInfo(addr)| {
                addr.ip()
            });
        Ok(Self(ip))
    }
}

/// Requires a valid session unless no login is configured on loopback.
pub async fn require_session(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    let auth = &state.auth;
    if auth.is_open() {
        return next.run(request).await;
    }
    let Some(token) = cookie_value(request.headers(), COOKIE_NAME) else {
        return ApiError::Unauthorized.into_response();
    };
    let Some(claims) = auth.verify(&token) else {
        return ApiError::Unauthorized.into_response();
    };
    request.extensions_mut().insert(Session {
        username: claims.sub,
        expires_at: claims.exp,
    });
    next.run(request).await
}

/// `POST /api/login`: verifies the credentials and sets the session cookie.
pub async fn login(
    State(state): State<AppState>,
    peer: ClientIp,
    ApiJson(request): ApiJson<LoginRequest>,
) -> Result<Response, ApiError> {
    let auth = &state.auth;
    let Some(hash) = auth.password_hash.as_deref() else {
        return Err(ApiError::bad_request("no web login is configured"));
    };
    let peer = peer.0;
    let now = Instant::now();
    if let Err(retry_after) = auth.limiter.check(&peer, now) {
        return Err(ApiError::RateLimited {
            retry_after_s: retry_after.as_secs().max(1),
        });
    }

    // Both checks always run, so a wrong username and a wrong password cost
    // the same and the response never says which one failed.
    let username_matches = constant_time_eq(request.username.as_bytes(), auth.username.as_bytes());
    let password_matches = verify_password(hash, &request.password).unwrap_or(false);
    if !(username_matches && password_matches) {
        auth.limiter.record_failure(peer, now);
        return Err(ApiError::Unauthorized);
    }
    auth.limiter.record_success(&peer);

    let (token, claims) = auth.issue(SystemTime::now())?;
    let cookie = HeaderValue::from_str(&auth.cookie(&token))
        .map_err(|_| ApiError::internal("could not build the session cookie"))?;
    let mut response = Json(SessionInfo {
        username: claims.sub,
        expires_at: rfc3339(claims.exp),
    })
    .into_response();
    response.headers_mut().insert(header::SET_COOKIE, cookie);
    Ok(response)
}

/// `POST /api/logout`: clears the session cookie.
pub async fn logout() -> Response {
    let mut response = Json(json!({ "status": "ok" })).into_response();
    response
        .headers_mut()
        .insert(header::SET_COOKIE, HeaderValue::from_static(CLEAR_COOKIE));
    response
}

/// `GET /api/session`: the current user and expiry.
///
/// With no login configured there is no session, so `expires_at` is empty and
/// the UI shows its "no login configured" notice.
pub async fn session(
    State(state): State<AppState>,
    session: Option<Extension<Session>>,
) -> Json<SessionInfo> {
    match session {
        Some(Extension(session)) => Json(SessionInfo {
            username: session.username,
            expires_at: rfc3339(session.expires_at),
        }),
        None => Json(SessionInfo {
            username: state.auth.username.clone(),
            expires_at: String::new(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        net::SocketAddr,
        time::{Duration, SystemTime},
    };

    use axum::http::{HeaderMap, HeaderValue, header};
    use proxy_pool_core::config::WebConfig;

    use super::{AuthState, COOKIE_NAME, rfc3339, same_origin, secret_bytes};

    fn state(web: &WebConfig) -> AuthState {
        AuthState::from_web(web, [7u8; 32])
    }

    #[test]
    fn rfc3339_formats_known_instants() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_700_000_000), "2023-11-14T22:13:20Z");
        assert_eq!(rfc3339(1_767_225_600), "2026-01-01T00:00:00Z");
    }

    #[test]
    fn hex_secrets_decode_and_invalid_text_is_refused() {
        let hex: String = (0u8..32).map(|byte| format!("{byte:02x}")).collect();
        let decoded = secret_bytes(&hex).expect("64 hex chars decode");
        assert_eq!(decoded, std::array::from_fn(|index| index as u8));
        assert!(secret_bytes("short").is_err());
        assert!(secret_bytes(&"z".repeat(64)).is_err());
    }

    #[test]
    fn same_origin_matches_scheme_host_and_port() {
        let headers = |pairs: &[(header::HeaderName, &str)]| {
            let mut map = HeaderMap::new();
            for (name, value) in pairs {
                map.insert(name.clone(), HeaderValue::from_str(value).expect("a value"));
            }
            map
        };
        let host = (header::HOST, "127.0.0.1:8787");
        let http_origin = (header::ORIGIN, "http://127.0.0.1:8787");
        let https_origin = (header::ORIGIN, "https://127.0.0.1:8787");
        assert!(
            same_origin(&headers(&[]), "http"),
            "no origin header is allowed"
        );
        assert!(same_origin(&headers(&[host.clone(), http_origin]), "http"));
        assert!(
            !same_origin(&headers(&[host.clone(), https_origin.clone()]), "http"),
            "an https origin is refused for an http request"
        );
        assert!(
            same_origin(&headers(&[host.clone(), https_origin]), "https"),
            "the same origin is allowed when the scheme matches"
        );
        assert!(
            !same_origin(
                &headers(&[host.clone(), (header::ORIGIN, "https://evil.example")]),
                "http"
            ),
            "a foreign origin is refused"
        );
        assert!(
            !same_origin(
                &headers(&[(header::ORIGIN, "http://127.0.0.1:8787")]),
                "http"
            ),
            "an origin without a host header cannot be checked"
        );
        assert!(
            same_origin(
                &headers(&[
                    host,
                    (header::REFERER, "http://127.0.0.1:8787/pools?tab=bindings")
                ]),
                "http"
            ),
            "a referer with a path matches"
        );
        assert!(
            !same_origin(
                &headers(&[
                    (header::HOST, "127.0.0.1:8787"),
                    (header::ORIGIN, "http://127.0.0.1:9999")
                ]),
                "http"
            ),
            "a different port is a different origin"
        );
    }

    #[test]
    fn the_cookie_is_httponly_strict_and_scoped() {
        let web = WebConfig::default();
        let state = state(&web);
        let cookie = state.cookie("token-value");
        assert!(cookie.starts_with(&format!("{COOKIE_NAME}=")));
        assert!(cookie.contains("HttpOnly"));
        assert!(cookie.contains("SameSite=Strict"));
        assert!(cookie.contains("Path=/"));
        assert!(cookie.contains("Max-Age=43200"), "720 minutes");
    }

    #[test]
    fn open_only_on_loopback_without_a_password() {
        let web = WebConfig::default();
        assert!(state(&web).is_open());

        let with_password = WebConfig {
            password_hash: Some("!unusable".into()),
            ..WebConfig::default()
        };
        assert!(!state(&with_password).is_open());

        let public = WebConfig {
            bind: "0.0.0.0:8787".parse::<SocketAddr>().expect("an address"),
            ..WebConfig::default()
        };
        assert!(
            !state(&public).is_open(),
            "a non-loopback bind is never open"
        );
    }

    #[test]
    fn an_issued_token_verifies_and_expires() {
        let web = WebConfig::default();
        let state = state(&web);
        let now = SystemTime::now();
        let (token, claims) = state.issue(now).expect("a token is issued");
        assert_eq!(claims.sub, web.username);
        let verified = state.verify(&token).expect("the token verifies");
        assert_eq!(verified, claims);

        let expired = state
            .issue(now - Duration::from_secs(721 * 60))
            .expect("an old token");
        assert!(
            state.verify(&expired.0).is_none(),
            "an expired token is refused"
        );
        assert!(
            state.verify(&format!("{}x", token)).is_none(),
            "a tampered token is refused"
        );
    }
}
