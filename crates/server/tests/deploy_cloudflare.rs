//! The Cloudflare deploy API: one request deploys, verifies and registers a
//! Cloudflare endpoint through the config store.
//!
//! Every provider and health interaction is an in-process fake. No test reads
//! ambient credentials, contacts a provider or prints a credential; every
//! listener stays loopback.

mod common;

use std::{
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
use proxy_pool_core::config::{Capability, Config, EndpointAuth, EndpointKind};
use proxy_pool_deploy::{
    DeployError, DeployReport, HealthProbe, Secret,
    cloudflare::{CloudflareProvider, CloudflareRequest, RelayKind, deploy_cloudflare},
};
use proxy_pool_server::{AppState, api::deploy::CloudflareDeployer, app_with_cloudflare_deploy};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;
use tracing_subscriber::prelude::*;

const ACCOUNT: &str = "0123456789abcdef0123456789abcdef";
const SUBDOMAIN: &str = "team-name";
const ENDPOINT_URL: &str = "https://relay.team-name.workers.dev";

/// A dummy provider token: no real credential lives in the test source.
fn provider_token() -> String {
    ["dummy", "cloudflare", "access", "token"].join("-")
}

/// A second dummy provider token, to prove nothing is cached between requests.
fn second_provider_token() -> String {
    ["dummy", "cloudflare", "second", "token"].join("-")
}

fn deploy_body(token: &str) -> Value {
    json!({
        "account_id": ACCOUNT,
        "worker_name": "relay",
        "kind": "fetch",
        "origins": ["https://api.example"],
        "endpoint_name": "relay-primary",
        "token": token,
    })
}

/// One recorded Worker upload.
struct Upload {
    account_id: String,
    worker_name: String,
    kind: RelayKind,
    origins: Vec<String>,
    relay_token: String,
}

/// A provider that records each upload and answers with a fixed subdomain.
struct FakeProvider {
    uploads: Arc<Mutex<Vec<Upload>>>,
    fail_upload: bool,
}

impl CloudflareProvider for FakeProvider {
    async fn upload(
        &mut self,
        account_id: &str,
        worker_name: &str,
        kind: RelayKind,
        origins: &[String],
        relay_token: &str,
    ) -> Result<(), DeployError> {
        self.uploads.lock().expect("the uploads lock").push(Upload {
            account_id: account_id.into(),
            worker_name: worker_name.into(),
            kind,
            origins: origins.to_vec(),
            relay_token: relay_token.into(),
        });
        if self.fail_upload {
            Err(DeployError::CloudflareResponse {
                status: 500,
                codes: Vec::new(),
            })
        } else {
            Ok(())
        }
    }

    async fn enable_subdomain(
        &mut self,
        _account_id: &str,
        _worker_name: &str,
    ) -> Result<(), DeployError> {
        Ok(())
    }

    async fn resolve_subdomain(&mut self, _account_id: &str) -> Result<String, DeployError> {
        Ok(SUBDOMAIN.into())
    }
}

/// A health probe that records each authenticated probe.
struct FakeHealth {
    calls: Arc<Mutex<Vec<(String, EndpointAuth)>>>,
    status: u16,
}

impl HealthProbe for FakeHealth {
    async fn probe(&mut self, origin: &str, auth: &EndpointAuth) -> Result<u16, DeployError> {
        self.calls
            .lock()
            .expect("the health lock")
            .push((origin.into(), auth.clone()));
        Ok(self.status)
    }
}

/// The deploy backend used by the route tests: the real orchestration over a
/// recording provider and health probe.
#[derive(Clone)]
struct RecordingCloudflareDeployer {
    uploads: Arc<Mutex<Vec<Upload>>>,
    health_calls: Arc<Mutex<Vec<(String, EndpointAuth)>>>,
    tokens: Arc<Mutex<Vec<String>>>,
    runs: Arc<AtomicUsize>,
    fail_upload: bool,
    health_status: u16,
}

impl RecordingCloudflareDeployer {
    fn success() -> Self {
        Self {
            uploads: Arc::default(),
            health_calls: Arc::default(),
            tokens: Arc::default(),
            runs: Arc::default(),
            fail_upload: false,
            health_status: 204,
        }
    }

    /// A provider that refuses the uploaded Worker.
    fn provider_error() -> Self {
        Self {
            fail_upload: true,
            ..Self::success()
        }
    }

    fn runs(&self) -> usize {
        self.runs.load(Ordering::SeqCst)
    }

    fn uploads(&self) -> Vec<Upload> {
        std::mem::take(&mut self.uploads.lock().expect("the uploads lock"))
    }

    fn tokens(&self) -> Vec<String> {
        std::mem::take(&mut self.tokens.lock().expect("the tokens lock"))
    }

    fn health_calls(&self) -> Vec<(String, EndpointAuth)> {
        std::mem::take(&mut self.health_calls.lock().expect("the health lock"))
    }
}

impl CloudflareDeployer for RecordingCloudflareDeployer {
    async fn deploy(
        &self,
        config_path: &Path,
        request: &CloudflareRequest,
        token: Secret,
    ) -> Result<DeployReport, DeployError> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        self.tokens
            .lock()
            .expect("the tokens lock")
            .push(token.expose().to_string());
        let mut provider = FakeProvider {
            uploads: Arc::clone(&self.uploads),
            fail_upload: self.fail_upload,
        };
        let mut health = FakeHealth {
            calls: Arc::clone(&self.health_calls),
            status: self.health_status,
        };
        deploy_cloudflare(&mut provider, &mut health, config_path, request).await
    }
}

/// The full router over a temporary config, with the recording deploy backend.
fn test_app(deployer: RecordingCloudflareDeployer) -> (TempDir, AppState, Router) {
    let (dir, state) = common::test_state(common::test_config());
    let router = app_with_cloudflare_deploy(state.clone(), deployer);
    (dir, state, router)
}

async fn post(router: Router, body: Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("POST")
        .uri("/api/deploy/cloudflare")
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
async fn deploy_registers_a_fetch_endpoint_with_origins() {
    let token = provider_token();
    let deployer = RecordingCloudflareDeployer::success();
    let (_dir, state, router) = test_app(deployer.clone());

    let (status, body) = post(router, deploy_body(&token)).await;
    assert_eq!(status, StatusCode::OK, "the deployment succeeds: {body}");

    let saved = Config::load(&state.config_path).expect("the saved config is valid");
    assert_eq!(
        saved.endpoints.len(),
        1,
        "exactly one endpoint is registered"
    );
    let endpoint = &saved.endpoints[0];
    assert_eq!(endpoint.kind, EndpointKind::Cloudflare);
    assert_eq!(endpoint.capabilities, vec![Capability::Fetch]);
    assert_eq!(endpoint.name, "relay-primary");
    assert_eq!(endpoint.endpoint, ENDPOINT_URL);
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

    let uploads = deployer.uploads();
    assert_eq!(uploads.len(), 1, "exactly one Worker upload");
    assert_eq!(uploads[0].account_id, ACCOUNT);
    assert_eq!(uploads[0].worker_name, "relay");
    assert_eq!(uploads[0].kind, RelayKind::Fetch);
    assert_eq!(uploads[0].origins, vec!["https://api.example".to_string()]);

    let calls = deployer.health_calls();
    assert_eq!(calls.len(), 1, "exactly one authenticated health probe");
    assert_eq!(calls[0].0, ENDPOINT_URL);
    assert_eq!(
        calls[0].1, endpoint.auth,
        "the probe uses the stored endpoint credential"
    );

    let tokens = deployer.tokens();
    assert_eq!(tokens.len(), 1, "the token is used for exactly one deploy");
    assert!(
        tokens.iter().all(|submitted| *submitted == token),
        "the deploy receives the submitted token"
    );
    assert_eq!(deployer.runs(), 1);
}

#[tokio::test]
async fn deploy_registers_a_tunnel_endpoint_under_the_default_name() {
    let deployer = RecordingCloudflareDeployer::success();
    let (_dir, state, router) = test_app(deployer.clone());
    let mut body = deploy_body(&provider_token());
    body["kind"] = json!("tunnel");
    body["origins"] = json!([]);
    body["endpoint_name"] = Value::Null;

    let (status, response) = post(router, body).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the deployment succeeds: {response}"
    );

    let saved = Config::load(&state.config_path).expect("the saved config is valid");
    assert_eq!(saved.endpoints.len(), 1);
    let endpoint = &saved.endpoints[0];
    assert_eq!(endpoint.kind, EndpointKind::Cloudflare);
    assert_eq!(
        endpoint.capabilities,
        vec![Capability::Tunnel],
        "a tunnel relay registers a tunnel endpoint"
    );
    assert_eq!(endpoint.name, "cloudflare-relay", "the default name");
    assert!(
        endpoint.allowed_origins.is_empty(),
        "a tunnel endpoint authorizes no origin"
    );

    let uploads = deployer.uploads();
    assert_eq!(uploads.len(), 1);
    assert_eq!(uploads[0].kind, RelayKind::Tunnel);
    assert!(uploads[0].origins.is_empty());
    assert_eq!(response["endpoint_name"], "cloudflare-relay");
    assert_eq!(response["updated"], false);
}

#[tokio::test]
async fn a_repeated_deploy_updates_the_same_endpoint_and_reuses_the_credential() {
    let deployer = RecordingCloudflareDeployer::success();
    let (_dir, state, router) = test_app(deployer.clone());

    let (status, first) = post(router.clone(), deploy_body(&provider_token())).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the first deployment succeeds: {first}"
    );
    let (status, second) = post(router, deploy_body(&second_provider_token())).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the second deployment succeeds: {second}"
    );

    assert_eq!(
        second["endpoint_id"], first["endpoint_id"],
        "the endpoint id is stable"
    );
    assert_eq!(second["updated"], true, "the second run updates");
    let saved = Config::load(&state.config_path).expect("the saved config is valid");
    assert_eq!(saved.endpoints.len(), 1, "no duplicate endpoint is created");

    let uploads = deployer.uploads();
    assert_eq!(uploads.len(), 2, "each run uploads once");
    assert!(
        uploads[0].relay_token == uploads[1].relay_token,
        "the stored relay credential is reused on a repeat run"
    );
    assert_eq!(deployer.runs(), 2);
    let tokens = deployer.tokens();
    assert_eq!(tokens.len(), 2);
    assert!(
        tokens[0] != tokens[1],
        "each request uses only its own provider token"
    );
}

/// Collects every tracing event message into a shared buffer.
#[derive(Clone, Default)]
struct CapturedLogs(Arc<Mutex<Vec<String>>>);

impl CapturedLogs {
    fn text(&self) -> String {
        self.0.lock().expect("the logs lock").join("\n")
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for CapturedLogs {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        let mut message = String::new();
        event.record(&mut LogVisitor(&mut message));
        self.0.lock().expect("the logs lock").push(message);
    }
}

struct LogVisitor<'a>(&'a mut String);

impl LogVisitor<'_> {
    fn append(&mut self, field: &tracing::field::Field, value: &str) {
        if !self.0.is_empty() {
            self.0.push(' ');
        }
        self.0.push_str(field.name());
        self.0.push('=');
        self.0.push_str(value);
    }
}

impl tracing::field::Visit for LogVisitor<'_> {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.append(field, value);
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.append(field, &format!("{value:?}"));
    }
}

#[tokio::test]
async fn a_provider_error_is_a_generic_envelope_without_provider_text_or_token() {
    // The only test in this binary that triggers the handler's warning, so
    // the callsite is first evaluated with this capturing subscriber.
    let logs = CapturedLogs::default();
    let subscriber = tracing_subscriber::registry().with(logs.clone());
    let _guard = tracing::subscriber::set_default(subscriber);

    let token = provider_token();
    let deployer = RecordingCloudflareDeployer::provider_error();
    let (_dir, state, router) = test_app(deployer.clone());
    let before = state.store().snapshot();
    let before_disk = std::fs::read(&state.config_path).expect("the config file");

    let (status, body) = post(router, deploy_body(&token)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["error"], "internal");
    assert_eq!(
        body["message"], "the deployment failed",
        "the provider text is not reflected"
    );
    assert!(
        !body.to_string().contains(&token),
        "the token is not returned in an error envelope"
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
    assert_eq!(deployer.uploads().len(), 1, "the provider was attempted");
    assert_eq!(deployer.health_calls().len(), 0, "no credential was probed");

    let text = logs.text();
    assert!(!text.is_empty(), "the provider failure is logged");
    assert!(
        !text.contains(&token),
        "no provider token reaches a log line"
    );
}

#[tokio::test]
async fn invalid_requests_are_400_and_change_nothing() {
    let deployer = RecordingCloudflareDeployer::success();
    let (_dir, state, router) = test_app(deployer.clone());
    let before = state.store().snapshot();
    let before_disk = std::fs::read(&state.config_path).expect("the config file");

    let mut invalid_origin = deploy_body(&provider_token());
    invalid_origin["origins"] = json!(["http://api.example"]);
    let mut empty_token = deploy_body("   ");
    empty_token["token"] = json!("   ");
    let mut blank_name = deploy_body(&provider_token());
    blank_name["endpoint_name"] = json!("   ");
    let mut unknown_kind = deploy_body(&provider_token());
    unknown_kind["kind"] = json!("socks");

    for body in [invalid_origin, empty_token, blank_name, unknown_kind] {
        let (status, response) = post(router.clone(), body.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body} -> {response}");
        assert_eq!(response["error"], "bad_request");
    }

    assert!(
        deployer.uploads().is_empty(),
        "the provider is never called for invalid local intent"
    );
    assert_eq!(
        state.store().snapshot(),
        before,
        "memory is unchanged after invalid requests"
    );
    assert_eq!(
        std::fs::read(&state.config_path).expect("the config file"),
        before_disk,
        "disk is unchanged after invalid requests"
    );
}

#[tokio::test]
async fn the_provider_token_is_never_returned_or_stored() {
    let token = provider_token();
    let (_dir, state, router) = test_app(RecordingCloudflareDeployer::success());
    let (status, body) = post(router, deploy_body(&token)).await;
    assert_eq!(status, StatusCode::OK, "the deployment succeeds");
    assert!(
        !body.to_string().contains(&token),
        "the token is not returned"
    );
    let disk = std::fs::read_to_string(&state.config_path).expect("the config file");
    assert!(!disk.contains(&token), "the token is not stored");
    assert!(
        !format!("{:?}", state.store().snapshot()).contains(&token),
        "the token is not kept in memory"
    );
}
