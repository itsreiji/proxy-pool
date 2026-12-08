//! Mock-tested `proxy-pool deploy cf` provider client and orchestration.
//!
//! Every provider and health interaction is an in-process fake. No test reads
//! ambient credentials, contacts a provider, or prints a credential.

use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    time::Duration,
};

use proxy_pool_core::config::{Capability, Config, EndpointAuth, EndpointKind};
use proxy_pool_deploy::{
    DeployError, HealthProbe, Method, ProviderRequest, ProviderResponse, Secret, Transport,
    cloudflare::{CloudflareApi, CloudflareRequest, RelayKind, deploy_cloudflare, template},
};

const PROVIDER_TOKEN: &str = "cloudflare-provider-token-synthetic";
const RELAY_TOKEN: &str = "relay-endpoint-credential-synthetic-0123456789";
const SECOND_RELAY_TOKEN: &str = "second-run-request-credential-synthetic-value";
const ORIGIN: &str = "https://api.example";
const ACCOUNT: &str = "0123456789abcdef0123456789abcdef";
const WORKER: &str = "relay";

fn temp_config(dir: &tempfile::TempDir) -> PathBuf {
    let path = dir.path().join("config.toml");
    Config::default().save(&path).expect("config saves");
    path
}

fn request(kind: RelayKind) -> CloudflareRequest {
    CloudflareRequest {
        account_id: ACCOUNT.into(),
        worker_name: WORKER.into(),
        kind,
        origins: match kind {
            RelayKind::Tunnel => Vec::new(),
            RelayKind::Fetch => vec![ORIGIN.into()],
        },
        endpoint_name: None,
        relay_token: RELAY_TOKEN.into(),
        readiness_timeout: Duration::from_millis(200),
        poll_interval: Duration::from_millis(5),
    }
}

fn response(status: u16, body: &str) -> ProviderResponse {
    ProviderResponse {
        status,
        body: body.as_bytes().to_vec(),
    }
}

fn subdomain_response() -> ProviderResponse {
    response(200, r#"{"result":{"subdomain":"team-name"}}"#)
}

struct Recorded {
    provider_token: String,
    method: Method,
    path: String,
    content_type: Option<String>,
    body: Option<Vec<u8>>,
}

struct FakeTransport {
    requests: Vec<Recorded>,
    responses: VecDeque<ProviderResponse>,
}

impl FakeTransport {
    fn with(responses: impl IntoIterator<Item = ProviderResponse>) -> Self {
        Self {
            requests: Vec::new(),
            responses: responses.into_iter().collect(),
        }
    }
}

impl Transport for FakeTransport {
    async fn execute(
        &mut self,
        token: &Secret,
        request: ProviderRequest,
    ) -> Result<ProviderResponse, DeployError> {
        self.requests.push(Recorded {
            provider_token: token.expose().to_string(),
            method: request.method,
            path: request.path,
            content_type: request.content_type,
            body: request.body,
        });
        self.responses.pop_front().ok_or(DeployError::Provider)
    }
}

struct FakeHealth {
    calls: Vec<(String, EndpointAuth)>,
    responses: VecDeque<Result<u16, DeployError>>,
    fallback: u16,
}

impl FakeHealth {
    fn new(status: u16) -> Self {
        Self {
            calls: Vec::new(),
            responses: VecDeque::new(),
            fallback: status,
        }
    }
}

impl HealthProbe for FakeHealth {
    async fn probe(&mut self, origin: &str, auth: &EndpointAuth) -> Result<u16, DeployError> {
        self.calls.push((origin.into(), auth.clone()));
        self.responses.pop_front().unwrap_or(Ok(self.fallback))
    }
}

struct Part {
    name: String,
    filename: Option<String>,
    content_type: String,
    contents: String,
}

fn multipart_parts(request: &Recorded) -> Vec<Part> {
    let content_type = request
        .content_type
        .as_deref()
        .expect("the upload declares a content type");
    assert!(
        content_type.starts_with("multipart/form-data; boundary="),
        "the upload is multipart form data"
    );
    let body = request.body.as_deref().expect("the upload has a body");
    let text = std::str::from_utf8(body).expect("the bundle is UTF-8");
    let boundary = content_type
        .split("boundary=")
        .nth(1)
        .expect("a multipart boundary");
    let marker = format!("--{boundary}");
    let mut parts = Vec::new();
    for chunk in text.split(&marker) {
        let chunk = chunk.strip_prefix("\r\n").unwrap_or(chunk);
        if chunk.is_empty() || chunk.starts_with("--") {
            continue;
        }
        let (head, contents) = chunk.split_once("\r\n\r\n").expect("part headers");
        let contents = contents.strip_suffix("\r\n").unwrap_or(contents);
        let name = head
            .split("name=\"")
            .nth(1)
            .and_then(|value| value.split('"').next())
            .expect("a part name");
        let filename = head
            .split("filename=\"")
            .nth(1)
            .and_then(|value| value.split('"').next())
            .map(str::to_string);
        let content_type = head
            .lines()
            .find_map(|line| line.strip_prefix("Content-Type: "))
            .expect("a part content type");
        parts.push(Part {
            name: name.into(),
            filename,
            content_type: content_type.into(),
            contents: contents.into(),
        });
    }
    parts
}

fn part<'a>(parts: &'a [Part], name: &str) -> &'a Part {
    parts
        .iter()
        .find(|part| part.name == name)
        .unwrap_or_else(|| panic!("missing part {name}"))
}

fn metadata(parts: &[Part]) -> serde_json::Value {
    let metadata = part(parts, "metadata");
    assert_eq!(metadata.content_type, "application/json");
    assert_eq!(metadata.filename, None, "the metadata part has no filename");
    serde_json::from_str(&metadata.contents).expect("the metadata is JSON")
}

fn binding<'a>(metadata: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
    metadata["bindings"]
        .as_array()
        .expect("bindings")
        .iter()
        .find(|binding| binding["name"] == name)
        .unwrap_or_else(|| panic!("missing binding {name}"))
}

/// Counts the credential across the whole bundle and requires that its only
/// occurrence is the metadata secret binding. The token is never formatted.
fn assert_token_only_in_metadata(parts: &[Part], token: &str) {
    let occurrences: usize = parts
        .iter()
        .map(|part| part.contents.matches(token).count())
        .sum();
    assert_eq!(
        occurrences, 1,
        "the relay credential must appear exactly once in the bundle"
    );
    assert!(
        part(parts, "metadata").contents.contains(token),
        "the only occurrence is the metadata binding"
    );
}

fn endpoint_count(path: &Path) -> usize {
    Config::load(path).expect("config loads").endpoints.len()
}

fn assert_no_credentials(text: &str) {
    assert!(!text.contains(RELAY_TOKEN), "the relay credential leaked");
    assert!(!text.contains(PROVIDER_TOKEN), "the provider token leaked");
}

// --- Upload contract over a recording transport ---

#[tokio::test]
async fn the_tunnel_upload_puts_a_module_bundle_with_the_secret_only_in_metadata() {
    let transport = FakeTransport::with([response(200, "{}")]);
    let mut api = CloudflareApi::new(transport, Secret::new(PROVIDER_TOKEN.into()));

    api.upload(ACCOUNT, WORKER, RelayKind::Tunnel, &[], RELAY_TOKEN)
        .await
        .expect("the upload succeeds");

    let request = &api.transport().requests[0];
    assert_eq!(request.method, Method::Put);
    assert_eq!(
        request.path,
        format!("/client/v4/accounts/{ACCOUNT}/workers/scripts/{WORKER}")
    );
    assert!(request.provider_token == PROVIDER_TOKEN);

    let parts = multipart_parts(request);
    assert_token_only_in_metadata(&parts, RELAY_TOKEN);

    let metadata = metadata(&parts);
    assert_eq!(metadata["main_module"], template::main_module());
    assert!(
        metadata["compatibility_date"]
            .as_str()
            .is_some_and(|date| date.len() == 10 && date.as_bytes()[4] == b'-'),
        "a compatibility date is declared"
    );
    let secret = binding(&metadata, "MAGPIE_RELAY_TOKEN");
    assert_eq!(secret["type"], "secret_text");
    assert!(secret["text"].as_str() == Some(RELAY_TOKEN));
    assert!(
        metadata["bindings"]
            .as_array()
            .expect("bindings")
            .iter()
            .all(|binding| binding["name"] != "MAGPIE_RELAY_ALLOWED_ORIGINS"),
        "a tunnel declares no origins binding"
    );

    for name in [
        "index.js",
        "fetch-relay/index.js",
        "fetch-relay/policy.js",
        "fetch-relay/egress.js",
    ] {
        let module = part(&parts, name);
        assert_eq!(module.content_type, "application/javascript+module");
        assert_eq!(
            module.filename.as_deref(),
            Some(name),
            "Cloudflare resolves the module path from the filename"
        );
    }
    let index = &part(&parts, "index.js").contents;
    assert!(index.contains("./fetch-relay/index.js"));
    assert!(!index.contains("../../fetch-relay/src"));
    assert!(index.contains("cloudflare:sockets"));
}

#[tokio::test]
async fn the_fetch_upload_adds_the_origins_binding_and_a_routed_entry() {
    let transport = FakeTransport::with([response(200, "{}")]);
    let mut api = CloudflareApi::new(transport, Secret::new(PROVIDER_TOKEN.into()));

    api.upload(
        ACCOUNT,
        WORKER,
        RelayKind::Fetch,
        &[ORIGIN.to_string()],
        RELAY_TOKEN,
    )
    .await
    .expect("the upload succeeds");

    let parts = multipart_parts(&api.transport().requests[0]);
    assert_token_only_in_metadata(&parts, RELAY_TOKEN);

    let metadata = metadata(&parts);
    let origins = binding(&metadata, "MAGPIE_RELAY_ALLOWED_ORIGINS");
    assert_eq!(origins["type"], "plain_text");
    assert_eq!(origins["text"], format!("[\"{ORIGIN}\"]"));

    for name in [
        "index.js",
        "fetch-relay/index.js",
        "fetch-relay/policy.js",
        "fetch-relay/egress.js",
    ] {
        let module = part(&parts, name);
        assert_eq!(module.content_type, "application/javascript+module");
        assert_eq!(
            module.filename.as_deref(),
            Some(name),
            "Cloudflare resolves the module path from the filename"
        );
    }
    let index = &part(&parts, "index.js").contents;
    assert!(
        index.contains("export default"),
        "Cloudflare routes a Worker only from a default export"
    );
    assert!(index.contains("from \"./fetch-relay/index.js\""));
    let handler = &part(&parts, "fetch-relay/index.js").contents;
    assert!(handler.contains("from \"./policy.js\""));
    assert!(handler.contains("from \"./egress.js\""));
}

#[tokio::test]
async fn an_upload_error_is_not_retried_and_registers_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let config = temp_config(&dir);
    let transport = FakeTransport::with([response(
        500,
        r#"{"success":false,"errors":[{"code":10000,"message":"provider text"}]}"#,
    )]);
    let mut api = CloudflareApi::new(transport, Secret::new(PROVIDER_TOKEN.into()));
    let mut health = FakeHealth::new(204);

    let error = deploy_cloudflare(&mut api, &mut health, &config, &request(RelayKind::Tunnel))
        .await
        .expect_err("an upload failure must stop the flow");

    assert!(matches!(
        error,
        DeployError::CloudflareResponse {
            status: 500,
            ref codes
        } if codes == &[10000]
    ));
    let message = error.to_string();
    assert!(message.contains("HTTP 500") && message.contains("10000"));
    assert!(
        !message.contains("provider text"),
        "the provider message text is never surfaced"
    );
    assert_eq!(
        api.transport().requests.len(),
        1,
        "the upload is not replayed"
    );
    assert!(health.calls.is_empty());
    assert_eq!(endpoint_count(&config), 0);
    assert_no_credentials(&error.to_string());
}

// --- Orchestration over recording fakes ---

#[tokio::test]
async fn the_flow_uploads_enables_resolves_probes_and_registers_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let config = temp_config(&dir);
    let transport = FakeTransport::with([
        response(200, "{}"),
        response(200, "{}"),
        subdomain_response(),
    ]);
    let mut api = CloudflareApi::new(transport, Secret::new(PROVIDER_TOKEN.into()));
    let mut health = FakeHealth::new(204);

    let report = deploy_cloudflare(&mut api, &mut health, &config, &request(RelayKind::Tunnel))
        .await
        .expect("deploy succeeds");

    let requests = &api.transport().requests;
    let methods: Vec<Method> = requests.iter().map(|request| request.method).collect();
    assert_eq!(methods, [Method::Put, Method::Post, Method::Get]);
    assert_eq!(
        requests[1].path,
        format!("/client/v4/accounts/{ACCOUNT}/workers/scripts/{WORKER}/subdomain")
    );
    assert_eq!(
        requests[2].path,
        format!("/client/v4/accounts/{ACCOUNT}/workers/subdomain")
    );
    assert!(
        requests
            .iter()
            .all(|request| request.provider_token == PROVIDER_TOKEN),
        "every provider request carries the provider token"
    );
    assert!(
        requests[1].body.as_deref() == Some(br#"{"enabled":true}"#),
        "the subdomain route is enabled explicitly"
    );

    assert_eq!(health.calls.len(), 1, "exactly one authenticated probe");
    let (origin, auth) = &health.calls[0];
    assert_eq!(origin, "https://relay.team-name.workers.dev");
    assert!(
        matches!(auth, EndpointAuth::Token { token } if token == RELAY_TOKEN),
        "the probe uses the endpoint credential"
    );
    assert_eq!(report.endpoint_url, "https://relay.team-name.workers.dev");
    assert_eq!(report.endpoint_name, format!("cloudflare-{WORKER}"));
    assert_eq!(report.capability, Capability::Tunnel);
    assert!(!report.updated);
    assert_no_credentials(&report.to_string());
}

#[tokio::test]
async fn a_subdomain_enable_failure_is_best_effort() {
    let dir = tempfile::tempdir().unwrap();
    let config = temp_config(&dir);
    let transport = FakeTransport::with([
        response(200, "{}"),
        response(500, "{}"),
        subdomain_response(),
    ]);
    let mut api = CloudflareApi::new(transport, Secret::new(PROVIDER_TOKEN.into()));
    let mut health = FakeHealth::new(204);

    deploy_cloudflare(&mut api, &mut health, &config, &request(RelayKind::Tunnel))
        .await
        .expect("the resolved subdomain is what matters");

    assert_eq!(endpoint_count(&config), 1);
}

#[tokio::test]
async fn a_subdomain_resolution_failure_registers_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let config = temp_config(&dir);
    let transport = FakeTransport::with([
        response(200, "{}"),
        response(200, "{}"),
        response(200, r#"{"result":{}}"#),
    ]);
    let mut api = CloudflareApi::new(transport, Secret::new(PROVIDER_TOKEN.into()));
    let mut health = FakeHealth::new(204);

    let error = deploy_cloudflare(&mut api, &mut health, &config, &request(RelayKind::Tunnel))
        .await
        .expect_err("an unresolved subdomain must stop the flow");

    assert!(matches!(error, DeployError::CloudflareSubdomain));
    assert!(health.calls.is_empty(), "no credential may be sent");
    assert_eq!(endpoint_count(&config), 0);
    assert_no_credentials(&error.to_string());
}

#[tokio::test]
async fn a_subdomain_access_denial_registers_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let config = temp_config(&dir);
    let transport = FakeTransport::with([
        response(200, "{}"),
        response(200, "{}"),
        response(403, "{}"),
    ]);
    let mut api = CloudflareApi::new(transport, Secret::new(PROVIDER_TOKEN.into()));
    let mut health = FakeHealth::new(204);

    let error = deploy_cloudflare(&mut api, &mut health, &config, &request(RelayKind::Tunnel))
        .await
        .expect_err("a denied subdomain lookup must stop the flow");

    assert!(matches!(error, DeployError::AccessDenied));
    assert!(health.calls.is_empty());
    assert_eq!(endpoint_count(&config), 0);
}

#[tokio::test]
async fn a_health_failure_registers_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let config = temp_config(&dir);
    let transport = FakeTransport::with([
        response(200, "{}"),
        response(200, "{}"),
        subdomain_response(),
    ]);
    let mut api = CloudflareApi::new(transport, Secret::new(PROVIDER_TOKEN.into()));
    let mut health = FakeHealth::new(500);
    let mut request = request(RelayKind::Tunnel);
    request.readiness_timeout = Duration::from_millis(30);

    let error = deploy_cloudflare(&mut api, &mut health, &config, &request)
        .await
        .expect_err("a permanently failing health check must time out");

    assert!(matches!(error, DeployError::HealthFailed { .. }));
    assert!(health.calls.len() > 1, "500 is retried");
    assert!(health.calls.len() < 20, "retries are bounded");
    assert_eq!(endpoint_count(&config), 0);
    assert_no_credentials(&error.to_string());
}

#[tokio::test]
async fn an_unexpected_health_status_registers_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let config = temp_config(&dir);
    let transport = FakeTransport::with([
        response(200, "{}"),
        response(200, "{}"),
        subdomain_response(),
    ]);
    let mut api = CloudflareApi::new(transport, Secret::new(PROVIDER_TOKEN.into()));
    let mut health = FakeHealth::new(401);

    let error = deploy_cloudflare(&mut api, &mut health, &config, &request(RelayKind::Tunnel))
        .await
        .expect_err("a non-204 health answer must fail");

    assert!(matches!(error, DeployError::Health { status: 401, .. }));
    assert_eq!(health.calls.len(), 1, "the wrong answer is terminal");
    assert_eq!(endpoint_count(&config), 0);
}

#[tokio::test]
async fn a_successful_tunnel_deploy_registers_a_tunnel_endpoint() {
    let dir = tempfile::tempdir().unwrap();
    let config = temp_config(&dir);
    let transport = FakeTransport::with([
        response(200, "{}"),
        response(200, "{}"),
        subdomain_response(),
    ]);
    let mut api = CloudflareApi::new(transport, Secret::new(PROVIDER_TOKEN.into()));
    let mut health = FakeHealth::new(204);

    let report = deploy_cloudflare(&mut api, &mut health, &config, &request(RelayKind::Tunnel))
        .await
        .expect("deploy succeeds");

    let saved = Config::load(&config).unwrap();
    assert_eq!(saved.endpoints.len(), 1);
    assert!(saved.pools.is_empty(), "deploy must not create a pool");
    assert!(
        saved.bindings.is_empty(),
        "deploy must not create a pool binding"
    );
    let endpoint = &saved.endpoints[0];
    assert_eq!(endpoint.id, report.endpoint_id);
    assert_eq!(endpoint.name, format!("cloudflare-{WORKER}"));
    assert_eq!(endpoint.kind, EndpointKind::Cloudflare);
    assert_eq!(endpoint.capabilities, vec![Capability::Tunnel]);
    assert!(endpoint.allowed_origins.is_empty());
    assert_eq!(endpoint.endpoint, "https://relay.team-name.workers.dev");
    assert!(
        matches!(&endpoint.auth, EndpointAuth::Token { token } if token == RELAY_TOKEN),
        "the endpoint credential was not stored"
    );
    assert!(report.to_string().contains("tunnel only"));
    assert_no_credentials(&format!("{saved:?}"));
}

#[tokio::test]
async fn a_successful_fetch_deploy_registers_a_fetch_endpoint_with_origins() {
    let dir = tempfile::tempdir().unwrap();
    let config = temp_config(&dir);
    let transport = FakeTransport::with([
        response(200, "{}"),
        response(200, "{}"),
        subdomain_response(),
    ]);
    let mut api = CloudflareApi::new(transport, Secret::new(PROVIDER_TOKEN.into()));
    let mut health = FakeHealth::new(204);

    let report = deploy_cloudflare(&mut api, &mut health, &config, &request(RelayKind::Fetch))
        .await
        .expect("deploy succeeds");

    let saved = Config::load(&config).unwrap();
    let endpoint = &saved.endpoints[0];
    assert_eq!(endpoint.kind, EndpointKind::Cloudflare);
    assert_eq!(endpoint.capabilities, vec![Capability::Fetch]);
    assert_eq!(endpoint.allowed_origins, vec![ORIGIN.to_string()]);
    assert_eq!(report.capability, Capability::Fetch);
    assert!(report.to_string().contains("fetch only"));

    let parts = multipart_parts(&api.transport().requests[0]);
    let metadata = metadata(&parts);
    assert_eq!(
        binding(&metadata, "MAGPIE_RELAY_ALLOWED_ORIGINS")["text"],
        format!("[\"{ORIGIN}\"]")
    );
}

#[tokio::test]
async fn a_repeat_deploy_updates_the_same_endpoint_and_reuses_the_stored_credential() {
    let dir = tempfile::tempdir().unwrap();
    let config = temp_config(&dir);

    let mut first_api = CloudflareApi::new(
        FakeTransport::with([
            response(200, "{}"),
            response(200, "{}"),
            subdomain_response(),
        ]),
        Secret::new(PROVIDER_TOKEN.into()),
    );
    let mut health = FakeHealth::new(204);
    let first = deploy_cloudflare(
        &mut first_api,
        &mut health,
        &config,
        &request(RelayKind::Tunnel),
    )
    .await
    .expect("first deploy succeeds");
    assert!(!first.updated);

    // A fresh request credential: the run must reuse the one already stored,
    // not the one supplied for this invocation.
    let mut second_request = request(RelayKind::Tunnel);
    second_request.relay_token = SECOND_RELAY_TOKEN.into();
    let mut second_api = CloudflareApi::new(
        FakeTransport::with([
            response(200, "{}"),
            response(200, "{}"),
            subdomain_response(),
        ]),
        Secret::new(PROVIDER_TOKEN.into()),
    );
    let second = deploy_cloudflare(&mut second_api, &mut health, &config, &second_request)
        .await
        .expect("second deploy succeeds");

    assert_eq!(first.endpoint_id, second.endpoint_id);
    assert!(second.updated);
    let saved = Config::load(&config).unwrap();
    assert_eq!(saved.endpoints.len(), 1, "no duplicate endpoint");
    assert_eq!(saved.endpoints[0].id, first.endpoint_id);
    assert!(
        matches!(&saved.endpoints[0].auth, EndpointAuth::Token { token } if token == RELAY_TOKEN),
        "the stored endpoint keeps the reused credential"
    );
    let parts = multipart_parts(&second_api.transport().requests[0]);
    let metadata = metadata(&parts);
    assert!(
        binding(&metadata, "MAGPIE_RELAY_TOKEN")["text"].as_str() == Some(RELAY_TOKEN),
        "the repeated upload reuses the stored credential"
    );
    assert!(
        !parts
            .iter()
            .any(|part| part.contents.contains(SECOND_RELAY_TOKEN)),
        "the fresh request credential is ignored when one is stored"
    );
}

#[tokio::test]
async fn a_same_named_endpoint_of_another_kind_is_rejected_before_any_request() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let mut config = Config::default();
    config
        .endpoints
        .push(proxy_pool_core::config::EndpointConfig {
            id: "ep_0123456789abcdef".into(),
            name: format!("cloudflare-{WORKER}"),
            kind: EndpointKind::Vercel,
            endpoint: "https://relay.example".into(),
            capabilities: vec![Capability::Fetch],
            auth: EndpointAuth::Token {
                token: "colliding-endpoint-credential-synthetic-value".into(),
            },
            ..Default::default()
        });
    config.save(&path).unwrap();

    let mut api = CloudflareApi::new(
        FakeTransport::with([response(200, "{}")]),
        Secret::new(PROVIDER_TOKEN.into()),
    );
    let mut health = FakeHealth::new(204);
    let error = deploy_cloudflare(&mut api, &mut health, &path, &request(RelayKind::Tunnel))
        .await
        .expect_err("a kind collision must be rejected");

    assert!(matches!(error, DeployError::EndpointNameConflict { .. }));
    assert!(api.transport().requests.is_empty(), "no provider request");
    assert!(health.calls.is_empty(), "no credential is probed");
    assert_eq!(endpoint_count(&path), 1);
}

// --- Redaction ---

#[test]
fn debug_never_prints_a_token() {
    let secret = Secret::new(RELAY_TOKEN.into());
    let debug = format!("{secret:?}");
    assert!(!debug.contains(RELAY_TOKEN), "the secret debug is redacted");
    assert!(debug.contains("redacted"));

    let provider_request = ProviderRequest {
        method: Method::Put,
        path: "/accounts/x/workers/scripts/y".into(),
        body: Some(RELAY_TOKEN.as_bytes().to_vec()),
        content_type: None,
    };
    let debug = format!("{provider_request:?}");
    assert!(
        !debug.contains(RELAY_TOKEN),
        "the request body debug is redacted"
    );

    let debug = format!("{:?}", request(RelayKind::Fetch));
    assert!(
        !debug.contains(RELAY_TOKEN),
        "the request debug is redacted"
    );
    assert!(debug.contains("redacted"));
}
