//! The Vercel deploy API: one request deploys, verifies and registers a
//! fetch-only endpoint through the config store.
//!
//! Every provider and health interaction is an in-process fake. No test reads
//! ambient credentials, contacts a provider or prints a credential; every
//! listener stays loopback.

mod common;

use std::{
    collections::{HashSet, VecDeque},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use proxy_pool_core::{
    auth::hash_password,
    config::{Capability, Config, EndpointAuth, EndpointKind},
};
use proxy_pool_deploy::{
    DeployError, DeployReport, DeployRequest, HealthProbe, ProviderRequest, ProviderResponse,
    Secret, Transport, VercelApi, deploy_vercel,
};
use proxy_pool_server::{AppState, api::deploy::VercelDeployer, app_with_deploy};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

/// A dummy provider token: no real credential lives in the test source.
fn provider_token() -> String {
    ["dummy", "provider", "access", "token"].join("-")
}

/// A second dummy provider token, to prove nothing is cached between requests.
fn second_provider_token() -> String {
    ["dummy", "provider", "second", "token"].join("-")
}

fn deploy_body(token: &str) -> Value {
    json!({
        "project": "demo",
        "origins": ["https://api.example"],
        "endpoint_name": "relay-primary",
        "token": token,
    })
}

fn json_response(status: u16, body: &str) -> ProviderResponse {
    ProviderResponse {
        status,
        body: body.as_bytes().to_vec(),
    }
}

#[derive(Clone, Debug)]
struct Recorded {
    token: String,
    path: String,
}

/// A provider transport that records each request and replays canned answers.
struct RecordingTransport {
    records: Arc<Mutex<Vec<Recorded>>>,
    responses: VecDeque<ProviderResponse>,
}

impl Transport for RecordingTransport {
    async fn execute(
        &mut self,
        token: &Secret,
        request: ProviderRequest,
    ) -> Result<ProviderResponse, DeployError> {
        self.records
            .lock()
            .expect("the records lock")
            .push(Recorded {
                token: token.expose().to_string(),
                path: request.path,
            });
        self.responses.pop_front().ok_or(DeployError::Provider)
    }
}

/// A health probe that records each authenticated probe.
struct RecordingHealth {
    calls: Arc<Mutex<Vec<(String, EndpointAuth)>>>,
    status: u16,
}

impl HealthProbe for RecordingHealth {
    async fn probe(&mut self, origin: &str, auth: &EndpointAuth) -> Result<u16, DeployError> {
        self.calls
            .lock()
            .expect("the health lock")
            .push((origin.to_string(), auth.clone()));
        Ok(self.status)
    }
}

/// The deploy backend used by the route tests: the real orchestration over a
/// recording provider and health probe.
#[derive(Clone)]
struct RecordingDeployer {
    records: Arc<Mutex<Vec<Recorded>>>,
    health_calls: Arc<Mutex<Vec<(String, EndpointAuth)>>>,
    responses: Arc<Mutex<Vec<ProviderResponse>>>,
    runs: Arc<AtomicUsize>,
    health_status: u16,
}

impl RecordingDeployer {
    /// A project lookup, two environment upserts, a deployment and a ready
    /// poll, with a healthy deployment.
    fn success() -> Self {
        Self {
            records: Arc::default(),
            health_calls: Arc::default(),
            responses: Arc::new(Mutex::new(vec![
                json_response(200, r#"{"id":"prj_demo","name":"demo"}"#),
                json_response(200, "{}"),
                json_response(200, "{}"),
                json_response(
                    200,
                    r#"{"id":"dpl_1","url":"https://demo-abc.vercel.app","projectId":"prj_demo","readyState":"QUEUED"}"#,
                ),
                json_response(
                    200,
                    r#"{"id":"dpl_1","url":"https://demo-abc.vercel.app","projectId":"prj_demo","readyState":"READY"}"#,
                ),
            ])),
            runs: Arc::default(),
            health_status: 204,
        }
    }

    /// A provider that refuses the access token on the first request.
    fn provider_denied() -> Self {
        let mut deployer = Self::success();
        deployer.responses = Arc::new(Mutex::new(vec![json_response(403, "")]));
        deployer
    }

    fn runs(&self) -> usize {
        self.runs.load(Ordering::SeqCst)
    }

    fn records(&self) -> Vec<Recorded> {
        self.records.lock().expect("the records lock").clone()
    }

    fn health_calls(&self) -> Vec<(String, EndpointAuth)> {
        self.health_calls.lock().expect("the health lock").clone()
    }
}

impl VercelDeployer for RecordingDeployer {
    async fn deploy(
        &self,
        config_path: &Path,
        request: &DeployRequest,
        token: Secret,
    ) -> Result<DeployReport, DeployError> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        // Clone the canned answers out of the shared template so a second
        // request replays the same provider sequence.
        let responses = {
            let template = self.responses.lock().expect("the responses lock");
            template
                .iter()
                .map(|response| ProviderResponse {
                    status: response.status,
                    body: response.body.clone(),
                })
                .collect()
        };
        let mut provider = VercelApi::new(
            RecordingTransport {
                records: Arc::clone(&self.records),
                responses,
            },
            token,
        );
        let mut health = RecordingHealth {
            calls: Arc::clone(&self.health_calls),
            status: self.health_status,
        };
        deploy_vercel(&mut provider, &mut health, config_path, request).await
    }
}

/// The full router over a temporary config, with the recording deploy backend.
fn test_app(deployer: RecordingDeployer) -> (TempDir, AppState, Router) {
    let (dir, state) = common::test_state(common::test_config());
    let router = app_with_deploy(state.clone(), deployer);
    (dir, state, router)
}

async fn post(router: Router, body: Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("POST")
        .uri("/api/deploy/vercel")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("a request");
    let response = router.oneshot(request).await.expect("the router answers");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("a body");
    let value = serde_json::from_slice(&bytes).expect("a JSON body");
    (status, value)
}

#[tokio::test]
async fn deploy_uses_the_token_once_and_never_returns_it() {
    let first = provider_token();
    let deployer = RecordingDeployer::success();
    let (_dir, state, router) = test_app(deployer.clone());

    let (status, body) = post(router.clone(), deploy_body(&first)).await;
    assert_eq!(status, StatusCode::OK, "the deployment succeeds: {body}");

    let records = deployer.records();
    assert!(!records.is_empty(), "the provider was called");
    assert_eq!(
        deployer.runs(),
        1,
        "the token is used for exactly one deploy"
    );
    assert!(
        records.iter().all(|record| record.token == first),
        "every provider request carries the submitted token"
    );
    let distinct: HashSet<&str> = records.iter().map(|record| record.token.as_str()).collect();
    assert_eq!(distinct.len(), 1, "exactly one token was used");

    // The token is never persisted and never echoed back.
    let disk = std::fs::read_to_string(&state.config_path).expect("the config file");
    assert!(!disk.contains(&first), "the token is not stored on disk");
    assert!(
        !format!("{:?}", state.store().snapshot()).contains(&first),
        "the token is not kept in memory"
    );
    assert!(
        !body.to_string().contains(&first),
        "the token is not returned"
    );

    // A later request never reuses an earlier token.
    let seen = records.len();
    let second = second_provider_token();
    let (status, _) = post(router, deploy_body(&second)).await;
    assert_eq!(status, StatusCode::OK, "the second deployment succeeds");
    let records = deployer.records();
    assert!(
        records[seen..].iter().all(|record| record.token == second),
        "the second request uses only its own token"
    );
    assert!(
        !records[seen..].iter().any(|record| record.token == first),
        "the first token is never reused"
    );
    assert_eq!(deployer.runs(), 2, "each request runs one deployment");
}

#[tokio::test]
async fn deploy_registers_fetch_only_endpoint() {
    let deployer = RecordingDeployer::success();
    let (_dir, state, router) = test_app(deployer.clone());

    let (status, body) = post(router, deploy_body(&provider_token())).await;
    assert_eq!(status, StatusCode::OK, "the deployment succeeds: {body}");

    let saved = Config::load(&state.config_path).expect("the saved config is valid");
    assert_eq!(
        saved.endpoints.len(),
        1,
        "exactly one endpoint is registered"
    );
    let endpoint = &saved.endpoints[0];
    assert_eq!(endpoint.kind, EndpointKind::Vercel);
    assert_eq!(
        endpoint.capabilities,
        vec![Capability::Fetch],
        "the endpoint is fetch-only"
    );
    assert_eq!(endpoint.name, "relay-primary");
    assert_eq!(endpoint.endpoint, "https://demo-abc.vercel.app");
    assert_eq!(
        endpoint.allowed_origins,
        vec!["https://api.example".to_string()]
    );
    assert!(
        matches!(&endpoint.auth, EndpointAuth::Token { token } if !token.is_empty()),
        "the endpoint credential is stored"
    );
    assert!(saved.pools.is_empty(), "no pool is created");
    assert!(saved.bindings.is_empty(), "no binding is created");
    assert_eq!(
        state.store().snapshot(),
        saved,
        "memory and disk agree after registration"
    );

    assert_eq!(body["endpoint_id"], endpoint.id);
    assert_eq!(body["endpoint_name"], endpoint.name);
    assert_eq!(body["endpoint_url"], endpoint.endpoint);
    assert_eq!(body["updated"], false);

    let calls = deployer.health_calls();
    assert_eq!(calls.len(), 1, "exactly one authenticated health probe");
    assert_eq!(calls[0].0, "https://demo-abc.vercel.app");
    assert_eq!(
        calls[0].1, endpoint.auth,
        "the probe uses the stored endpoint credential"
    );

    let records = deployer.records();
    let paths: Vec<&str> = records.iter().map(|record| record.path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "/v9/projects/demo",
            "/v10/projects/prj_demo/env?upsert=true",
            "/v10/projects/prj_demo/env?upsert=true",
            "/v13/deployments?skipAutoDetectionConfirmation=1",
            "/v13/deployments/dpl_1",
        ],
        "the fixed provider paths are used in order"
    );
}

#[tokio::test]
async fn failed_deploy_leaves_config_unchanged() {
    let deployer = RecordingDeployer::provider_denied();
    let (_dir, state, router) = test_app(deployer);

    let before = state.store().snapshot();
    let before_disk = std::fs::read(&state.config_path).expect("the config file");

    let (status, body) = post(router, deploy_body(&provider_token())).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "forbidden");
    assert!(
        !body.to_string().contains(&provider_token()),
        "the provider token is not returned"
    );

    assert_eq!(
        state.store().snapshot(),
        before,
        "memory is unchanged after a failed deploy"
    );
    assert_eq!(
        std::fs::read(&state.config_path).expect("the config file"),
        before_disk,
        "disk is unchanged after a failed deploy"
    );
}

#[tokio::test]
async fn a_failed_registration_save_is_a_500_and_keeps_the_config() {
    let deployer = RecordingDeployer::success();
    let (_dir, state, router) = test_app(deployer);
    // The atomic save writes `<config>.tmp` first; a directory there makes the
    // write fail after the deployment has already succeeded.
    let tmp = format!("{}.tmp", state.config_path.display());
    std::fs::create_dir(&tmp).expect("the temp path is a directory");
    let before = state.store().snapshot();
    let before_disk = std::fs::read(&state.config_path).expect("the config file");

    let (status, body) = post(router, deploy_body(&provider_token())).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["error"], "internal");

    assert_eq!(
        state.store().snapshot(),
        before,
        "memory is unchanged after a failed save"
    );
    assert_eq!(
        std::fs::read(&state.config_path).expect("the config file"),
        before_disk,
        "disk is unchanged after a failed save"
    );
}

#[tokio::test]
async fn invalid_origins_are_400_before_any_provider_use() {
    let deployer = RecordingDeployer::success();
    let (_dir, state, router) = test_app(deployer.clone());

    let (status, body) = post(
        router,
        json!({
            "project": "demo",
            "origins": ["http://api.example"],
            "endpoint_name": null,
            "token": provider_token(),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "bad_request");
    assert!(
        deployer.records().is_empty(),
        "the provider is never called for invalid local intent"
    );
    assert!(
        state.store().snapshot().endpoints.is_empty(),
        "nothing is registered"
    );
}

#[tokio::test]
async fn a_pasted_token_is_trimmed_before_use() {
    let token = provider_token();
    let deployer = RecordingDeployer::success();
    let (_dir, _state, router) = test_app(deployer.clone());

    let (status, body) = post(router, deploy_body(&format!("  {token}\n"))).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the padded token is accepted: {body}"
    );
    let records = deployer.records();
    assert!(!records.is_empty(), "the provider was called");
    assert!(
        records.iter().all(|record| record.token == token),
        "the token is used trimmed, exactly like the CLI"
    );
}

#[tokio::test]
async fn deploy_requires_session() {
    let deployer = RecordingDeployer::success();
    let mut config = common::test_config();
    config.web.password_hash =
        Some(hash_password("dummy-web-password").expect("the test password hashes"));
    let (_dir, state) = common::test_state(config);
    let router = app_with_deploy(state, deployer.clone());

    let (status, body) = post(router, deploy_body(&provider_token())).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"], "unauthorized");
    assert_eq!(
        deployer.runs(),
        0,
        "an unauthenticated request never reaches the deploy backend"
    );

    // With a session the route exists and validates before any provider use.
    let (_dir, client) =
        common::Client::with_login(common::test_config(), "dummy-web-password").await;
    let (status, body) = client
        .call_json(
            "POST",
            "/api/deploy/vercel",
            Some(json!({
                "project": "demo",
                "origins": ["https://api.example"],
                "endpoint_name": null,
                "token": "",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "bad_request");
}
