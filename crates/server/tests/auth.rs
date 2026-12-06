//! Login, JWT sessions, rate limiting and CSRF.
//!
//! Every credential here is a dummy value; the tests never touch a real
//! provider, deployment or credential.

mod common;

use std::{
    sync::OnceLock,
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    response::Response,
};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use proxy_pool_core::{auth::hash_password, config::Config};
use proxy_pool_server::{
    AppState, app,
    auth::{AuthState, Claims},
};
use tempfile::TempDir;
use tower::ServiceExt;

const USERNAME: &str = "operator";
const WRONG_PASSWORD: &str = "dummy-wrong-password";

/// The dummy login password, built at runtime: no real credential lives here.
fn password() -> String {
    ["dummy", "login", "password"].join("-")
}
/// A dummy 32-byte secret, hex encoded, built at runtime so no literal
/// credential-shaped value lives in the test.
fn secret_hex() -> String {
    (0u8..32).map(|byte| format!("{byte:02x}")).collect()
}
const HOST: &str = "127.0.0.1:8787";

fn password_hash() -> &'static str {
    static HASH: OnceLock<String> = OnceLock::new();
    HASH.get_or_init(|| hash_password(&password()).expect("the dummy password hashes"))
}

fn auth_config() -> Config {
    let mut config = common::test_config();
    config.web.username = USERNAME.into();
    config.web.password_hash = Some(password_hash().into());
    config.web.jwt_secret = Some(secret_hex());
    config
}

fn open_config() -> Config {
    let mut config = common::test_config();
    config.web.username = USERNAME.into();
    config.web.jwt_secret = Some(secret_hex());
    config
}

/// One router per test, cloned per request, so the rate limiter and the
/// session secret are shared exactly like a running server.
struct Client {
    router: Router,
    state: AppState,
}

impl Client {
    fn new(config: Config) -> (TempDir, Self) {
        let (dir, state) = common::test_state(config);
        let router = app(state.clone());
        (dir, Self { router, state })
    }

    fn authed() -> (TempDir, Self) {
        Self::new(auth_config())
    }

    async fn send(&self, request: Request<Body>) -> Response {
        self.router
            .clone()
            .oneshot(request)
            .await
            .expect("the router answers")
    }
}

fn login_request(username: &str, password: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/api/login")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::HOST, HOST)
        .body(Body::from(
            serde_json::json!({ "username": username, "password": password }).to_string(),
        ))
        .expect("a login request")
}

fn login_request_from(origin: &str, username: &str, password: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/api/login")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::HOST, HOST)
        .header(header::ORIGIN, origin)
        .body(Body::from(
            serde_json::json!({ "username": username, "password": password }).to_string(),
        ))
        .expect("a login request")
}

fn session_request(cookie: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder().uri("/api/session").method("GET");
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    builder.body(Body::empty()).expect("a session request")
}

fn session_cookie(response: &Response) -> String {
    response
        .headers()
        .get(header::SET_COOKIE)
        .expect("a Set-Cookie header")
        .to_str()
        .expect("an ASCII cookie")
        .split(';')
        .next()
        .expect("a cookie pair")
        .to_string()
}

async fn body_text(response: Response) -> String {
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("a body");
    String::from_utf8(body.to_vec()).expect("a UTF-8 body")
}

async fn body_json(response: Response) -> serde_json::Value {
    serde_json::from_str(&body_text(response).await).expect("a JSON body")
}

fn secret_bytes() -> [u8; 32] {
    std::array::from_fn(|index| index as u8)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after the epoch")
        .as_secs()
}

#[tokio::test]
async fn login_sets_httponly_samesite_cookie() {
    let (_dir, client) = Client::authed();

    let response = client.send(login_request(USERNAME, &password())).await;
    assert_eq!(response.status(), StatusCode::OK);

    let set_cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .expect("a Set-Cookie header")
        .to_str()
        .expect("an ASCII cookie");
    assert!(set_cookie.contains("HttpOnly"), "the cookie is HttpOnly");
    assert!(
        set_cookie.contains("SameSite=Strict"),
        "the cookie is SameSite=Strict"
    );
    assert!(set_cookie.contains("Path=/"), "the cookie is scoped to /");

    let token = set_cookie
        .split(';')
        .next()
        .expect("a cookie pair")
        .strip_prefix("pp_session=")
        .expect("the session cookie");

    let auth = AuthState::from_store(&client.state.store()).expect("the auth state loads");
    let claims = auth.verify(token).expect("the issued token verifies");
    assert_eq!(claims.sub, USERNAME, "the token carries the subject");
    assert!(
        claims.exp > claims.iat,
        "the token expires after it is issued"
    );
}

#[tokio::test]
async fn startup_login_issues_positive_cookie_lifetimes_at_both_ttl_boundaries() {
    for ttl in [1, 10_080] {
        let mut config = auth_config();
        config.web.jwt_ttl_minutes = ttl;
        let (_dir, client) = Client::new(config);
        let response = client.send(login_request(USERNAME, &password())).await;
        assert_eq!(response.status(), StatusCode::OK);

        let cookie = response
            .headers()
            .get(header::SET_COOKIE)
            .expect("a session cookie")
            .to_str()
            .expect("an ASCII cookie");
        let age = if ttl == 1 { 60 } else { 604_800 };
        assert!(
            cookie.contains(&format!("Max-Age={age}")),
            "positive cookie lifetime"
        );
        let token = cookie
            .split(';')
            .next()
            .and_then(|pair| pair.strip_prefix("pp_session="))
            .expect("the token cookie pair");
        let claims = client.state.auth.verify(token).expect("the token verifies");
        assert!(
            claims.exp > claims.iat,
            "the session expires after issue time"
        );
    }
}

#[tokio::test]
async fn wrong_password_is_401_without_detail() {
    let (_dir, client) = Client::authed();

    let wrong_password = client.send(login_request(USERNAME, WRONG_PASSWORD)).await;
    assert_eq!(wrong_password.status(), StatusCode::UNAUTHORIZED);
    let unknown_user = client.send(login_request("nobody", &password())).await;
    assert_eq!(unknown_user.status(), StatusCode::UNAUTHORIZED);

    let wrong_password_body = body_text(wrong_password).await;
    let unknown_user_body = body_text(unknown_user).await;
    assert_eq!(
        wrong_password_body, unknown_user_body,
        "the response does not distinguish the two failures"
    );
    assert!(
        !wrong_password_body.contains(WRONG_PASSWORD),
        "the submitted password is never echoed"
    );
    assert!(
        !wrong_password_body.contains(password_hash()),
        "the stored hash is never echoed"
    );
}

#[tokio::test]
async fn a_wrongly_typed_password_is_a_generic_400_without_the_value() {
    let (_dir, client) = Client::authed();
    let value = "dummy-typed-credential";
    let request = Request::builder()
        .method("POST")
        .uri("/api/login")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::HOST, HOST)
        .body(Body::from(
            serde_json::json!({ "username": USERNAME, "password": [value] }).to_string(),
        ))
        .expect("a login request");

    let response = client.send(request).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let text = body_text(response).await;
    let body: serde_json::Value = serde_json::from_str(&text).expect("the envelope is JSON");
    assert_eq!(body["error"], "bad_request");
    assert_eq!(body["message"], "invalid JSON body");
    assert!(
        !text.contains(value),
        "the submitted value is never echoed: {text}"
    );
}

#[tokio::test]
async fn five_failures_then_429_with_retry_after() {
    let (_dir, client) = Client::authed();

    for attempt in 1..=5 {
        let response = client.send(login_request(USERNAME, WRONG_PASSWORD)).await;
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "failure {attempt} is a plain 401"
        );
    }

    let limited = client.send(login_request(USERNAME, &password())).await;
    assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry_after = limited
        .headers()
        .get(header::RETRY_AFTER)
        .expect("a Retry-After header")
        .to_str()
        .expect("an ASCII value")
        .parse::<u64>()
        .expect("a number of seconds");
    assert!(
        (1..=60).contains(&retry_after),
        "Retry-After is within the window: {retry_after}"
    );

    let still_limited = client.send(login_request(USERNAME, &password())).await;
    assert_eq!(
        still_limited.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "a correct password does not bypass the window"
    );
}

#[tokio::test]
async fn expired_and_tampered_jwt_are_401() {
    let (_dir, client) = Client::authed();

    let expired = Claims {
        sub: USERNAME.into(),
        iat: now() - 100,
        exp: now() - 10,
    };
    let expired_token = encode(
        &Header::new(Algorithm::HS256),
        &expired,
        &EncodingKey::from_secret(&secret_bytes()).expect("a dummy HMAC key"),
    )
    .expect("the expired token encodes");
    let response = client
        .send(session_request(Some(&format!(
            "pp_session={expired_token}"
        ))))
        .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let login = client.send(login_request(USERNAME, &password())).await;
    let cookie = session_cookie(&login);
    let valid = cookie
        .strip_prefix("pp_session=")
        .expect("the session cookie")
        .to_string();
    let mut tampered = valid.clone();
    let last = tampered.pop().expect("a non-empty token");
    tampered.push(if last == 'A' { 'B' } else { 'A' });
    let response = client
        .send(session_request(Some(&format!("pp_session={tampered}"))))
        .await;
    assert_eq!(
        response.status(),
        StatusCode::UNAUTHORIZED,
        "a tampered signature is refused"
    );

    let response = client
        .send(session_request(Some(&format!("pp_session={valid}"))))
        .await;
    assert_eq!(response.status(), StatusCode::OK, "the valid token works");
}

#[tokio::test]
async fn api_requires_session_when_password_is_set() {
    let (_dir, client) = Client::authed();

    let response = client.send(session_request(None)).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let value = body_json(response).await;
    assert_eq!(value["error"], "unauthorized");

    let login = client.send(login_request(USERNAME, &password())).await;
    assert_eq!(login.status(), StatusCode::OK);
    let cookie = session_cookie(&login);

    let response = client.send(session_request(Some(&cookie))).await;
    assert_eq!(response.status(), StatusCode::OK);
    let value = body_json(response).await;
    assert_eq!(value["username"], USERNAME);
    assert!(
        value["expires_at"]
            .as_str()
            .is_some_and(|expiry| expiry.ends_with('Z')),
        "the session reports an RFC 3339 expiry"
    );
}

#[tokio::test]
async fn every_api_path_requires_a_session_including_the_bare_prefix() {
    let (_dir, client) = Client::authed();

    for path in ["/api", "/api/", "/api/does-not-exist"] {
        let response = client
            .send(
                Request::builder()
                    .uri(path)
                    .body(Body::empty())
                    .expect("a request"),
            )
            .await;
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{path} is guarded"
        );
        let value = body_json(response).await;
        assert_eq!(value["error"], "unauthorized", "{path}");
    }

    let login = client.send(login_request(USERNAME, &password())).await;
    let cookie = session_cookie(&login);
    for path in ["/api", "/api/", "/api/does-not-exist"] {
        let response = client
            .send(
                Request::builder()
                    .uri(path)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .expect("a request"),
            )
            .await;
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "{path} is a 404 once authenticated"
        );
        let value = body_json(response).await;
        assert_eq!(value["error"], "not_found", "{path}");
    }
}

#[tokio::test]
async fn state_changing_request_with_foreign_origin_is_403() {
    let (_dir, client) = Client::authed();

    let foreign = client
        .send(login_request_from(
            "https://evil.example",
            USERNAME,
            &password(),
        ))
        .await;
    assert_eq!(foreign.status(), StatusCode::FORBIDDEN);
    let body = body_text(foreign).await;
    assert!(
        !body.contains(&password()),
        "the refused body never echoes the password"
    );

    let same_origin = client
        .send(login_request_from(
            &format!("http://{HOST}"),
            USERNAME,
            &password(),
        ))
        .await;
    assert_eq!(
        same_origin.status(),
        StatusCode::OK,
        "a same-origin login is allowed"
    );
}

#[tokio::test]
async fn loopback_without_password_is_open() {
    let (_dir, client) = Client::new(open_config());

    let response = client.send(session_request(None)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let value = body_json(response).await;
    assert_eq!(value["username"], USERNAME);
}

#[tokio::test]
async fn logout_clears_the_cookie() {
    let (_dir, client) = Client::authed();
    let login = client.send(login_request(USERNAME, &password())).await;
    let cookie = session_cookie(&login);

    let response = client
        .send(
            Request::builder()
                .method("POST")
                .uri("/api/logout")
                .header(header::HOST, HOST)
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .expect("a logout request"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let set_cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .expect("a Set-Cookie header")
        .to_str()
        .expect("an ASCII cookie");
    assert!(set_cookie.contains("Max-Age=0"), "the cookie is cleared");
    assert!(set_cookie.contains("HttpOnly"), "the clear keeps HttpOnly");
}

#[tokio::test]
async fn missing_jwt_secret_is_generated_and_persisted() {
    let mut config = auth_config();
    config.web.jwt_secret = None;
    let (_dir, client) = Client::new(config);

    let saved = Config::load(&client.state.config_path).expect("the config is valid");
    let secret = saved.web.jwt_secret.clone().expect("a secret is persisted");
    assert_eq!(secret.len(), 64, "32 bytes as hex");
    assert!(
        secret.chars().all(|c| c.is_ascii_hexdigit()),
        "hex characters only"
    );

    // The same secret is reloaded rather than rotated on every start.
    let (_dir2, reloaded) = common::test_state(saved.clone());
    assert_eq!(
        reloaded.store().snapshot().web.jwt_secret.as_deref(),
        Some(secret.as_str()),
        "a restart keeps the persisted secret"
    );

    // A login still works and the response never carries the secret.
    let response = client.send(login_request(USERNAME, &password())).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_text(response).await;
    assert!(!body.contains(&secret), "the JWT secret is never returned");
}

#[test]
fn startup_fails_when_the_jwt_secret_cannot_be_persisted() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let mut config = auth_config();
    config.web.jwt_secret = None;
    let path = common::write_config(&dir, &config);

    // A directory at the atomic-save temp path makes the save fail
    // deterministically, even when the test runs as root.
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    std::fs::create_dir(std::path::PathBuf::from(tmp)).expect("the temp path is a directory");

    let error = match AppState::load(path.clone()) {
        Ok(_) => panic!("the server refuses to start"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("web auth"),
        "the error names the auth failure: {error}"
    );

    let saved = Config::load(&path).expect("the config is still valid");
    assert!(
        saved.web.jwt_secret.is_none(),
        "a failed save never leaves a secret behind"
    );

    // Once the obstruction is gone, startup succeeds and persists a secret:
    // nothing ephemeral was cached by the failed attempt.
    std::fs::remove_dir(
        path.parent()
            .expect("the config has a parent")
            .join("config.toml.tmp"),
    )
    .expect("the obstruction is removed");
    let state = AppState::load(path).expect("the server starts once the config is writable");
    assert!(
        state.store().snapshot().web.jwt_secret.is_some(),
        "a real secret is persisted"
    );
}

#[test]
fn non_loopback_without_password_is_refused() {
    let mut config = Config::default();
    config.web.bind = "0.0.0.0:8787".parse().expect("an address");
    config.web.password_hash = None;
    assert!(
        config.validate().is_err(),
        "a non-loopback web bind requires a password"
    );

    config.web.password_hash = Some(password_hash().into());
    assert!(
        config.validate().is_ok(),
        "a password allows a non-loopback bind"
    );
}
