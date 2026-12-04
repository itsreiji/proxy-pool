//! Mock-tested `proxy-pool deploy vercel` orchestration.
//!
//! Every provider and health interaction is an in-process fake. No test reads
//! ambient credentials, contacts a provider, or prints a credential.

use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use proxy_pool_cli::deploy::{
    DeployError, DeployRequest, Deployment, DeploymentRequest, EndpointRegistration, EnvTarget,
    EnvType, HealthProbe, Method, Project, Provider, ProviderRequest, ProviderResponse, ReadyState,
    Secret, Transport, VercelApi, deploy_vercel, register_endpoint,
};
use proxy_pool_core::config::{Capability, Config, EndpointAuth, EndpointKind};

const PROVIDER_TOKEN: &str = "provider-access-token-synthetic";
const RELAY_TOKEN: &str = "relay-endpoint-credential-synthetic-0123456789";
const ORIGIN: &str = "https://api.example";

fn temp_config(dir: &tempfile::TempDir) -> PathBuf {
    let path = dir.path().join("config.toml");
    Config::default().save(&path).expect("config saves");
    path
}

fn request() -> DeployRequest {
    DeployRequest {
        project: "demo".into(),
        origins: vec![ORIGIN.into()],
        endpoint_name: None,
        relay_token: RELAY_TOKEN.into(),
        readiness_timeout: Duration::from_millis(200),
        poll_interval: Duration::from_millis(5),
    }
}

fn project() -> Project {
    Project {
        id: "prj_demo".into(),
        name: "demo".into(),
    }
}

fn deployment(url: &str, project_id: &str, ready_state: ReadyState) -> Deployment {
    Deployment {
        id: "dpl_1".into(),
        url: Some(url.into()),
        project_id: Some(project_id.into()),
        ready_state,
    }
}

fn ready(url: &str, project_id: &str) -> Deployment {
    deployment(url, project_id, ReadyState::Ready)
}

fn queued() -> Deployment {
    deployment(
        "https://demo-abc.vercel.app",
        "prj_demo",
        ReadyState::Queued,
    )
}

#[derive(Clone, Copy)]
enum Lookup {
    Found,
    Absent,
    Denied,
}

#[derive(Debug, PartialEq, Eq)]
enum Call {
    GetProject(String),
    CreateProject(String),
    UpsertEnv { key: String },
    CreateDeployment { target: String },
    GetDeployment(String),
}

struct FakeProvider {
    calls: Vec<Call>,
    lookup: Lookup,
    create: Option<Result<Project, DeployError>>,
    env: VecDeque<Result<(), DeployError>>,
    deploy: Option<Result<Deployment, DeployError>>,
    polls: VecDeque<Result<Deployment, DeployError>>,
    stalled: Deployment,
    env_writes: Vec<(String, String, EnvType, Vec<EnvTarget>)>,
    deployment_files: Vec<String>,
}

impl FakeProvider {
    fn found() -> Self {
        Self {
            calls: Vec::new(),
            lookup: Lookup::Found,
            create: None,
            env: VecDeque::from([Ok(()), Ok(())]),
            deploy: Some(Ok(queued())),
            polls: VecDeque::from([Ok(ready("https://demo-abc.vercel.app", "prj_demo"))]),
            stalled: deployment(
                "https://demo-abc.vercel.app",
                "prj_demo",
                ReadyState::Building,
            ),
            env_writes: Vec::new(),
            deployment_files: Vec::new(),
        }
    }

    fn env_write(&self, key: &str) -> &(String, String, EnvType, Vec<EnvTarget>) {
        self.env_writes
            .iter()
            .find(|(written, ..)| written == key)
            .unwrap_or_else(|| panic!("no environment write for {key}"))
    }
}

impl Provider for FakeProvider {
    async fn get_project(&mut self, name: &str) -> Result<Option<Project>, DeployError> {
        self.calls.push(Call::GetProject(name.into()));
        match self.lookup {
            Lookup::Found => Ok(Some(project())),
            Lookup::Absent => Ok(None),
            Lookup::Denied => Err(DeployError::AccessDenied),
        }
    }

    async fn create_project(&mut self, name: &str) -> Result<Project, DeployError> {
        self.calls.push(Call::CreateProject(name.into()));
        self.create.take().expect("unexpected create_project call")
    }

    async fn upsert_env(
        &mut self,
        _project: &str,
        key: &str,
        value: &str,
        kind: EnvType,
        targets: &[EnvTarget],
    ) -> Result<(), DeployError> {
        self.calls.push(Call::UpsertEnv { key: key.into() });
        self.env_writes
            .push((key.into(), value.into(), kind, targets.to_vec()));
        self.env.pop_front().expect("unexpected upsert_env call")
    }

    async fn create_deployment(
        &mut self,
        request: DeploymentRequest,
    ) -> Result<Deployment, DeployError> {
        self.calls.push(Call::CreateDeployment {
            target: request.target.as_str().into(),
        });
        self.deployment_files = request
            .files
            .iter()
            .map(|file| file.path.to_string())
            .collect();
        self.deploy
            .take()
            .expect("unexpected create_deployment call")
    }

    async fn get_deployment(&mut self, id: &str) -> Result<Deployment, DeployError> {
        self.calls.push(Call::GetDeployment(id.into()));
        self.polls
            .pop_front()
            .unwrap_or_else(|| Ok(self.stalled.clone()))
    }
}

struct FakeHealth {
    calls: Vec<(String, EndpointAuth)>,
    status: u16,
}

impl FakeHealth {
    fn new(status: u16) -> Self {
        Self {
            calls: Vec::new(),
            status,
        }
    }
}

impl HealthProbe for FakeHealth {
    async fn probe(&mut self, origin: &str, auth: &EndpointAuth) -> Result<u16, DeployError> {
        self.calls.push((origin.into(), auth.clone()));
        Ok(self.status)
    }
}

fn endpoint_count(path: &Path) -> usize {
    Config::load(path).expect("config loads").endpoints.len()
}

fn assert_no_credentials(text: &str) {
    assert!(!text.contains(RELAY_TOKEN), "the relay credential leaked");
    assert!(!text.contains(PROVIDER_TOKEN), "the provider token leaked");
}

#[tokio::test]
async fn reuses_an_existing_project_and_registers_a_verified_endpoint() {
    let dir = tempfile::tempdir().unwrap();
    let config = temp_config(&dir);
    let mut provider = FakeProvider::found();
    let mut health = FakeHealth::new(204);

    let report = deploy_vercel(&mut provider, &mut health, &config, &request())
        .await
        .expect("deploy succeeds");

    assert_eq!(
        provider.calls,
        vec![
            Call::GetProject("demo".into()),
            Call::UpsertEnv {
                key: "MAGPIE_RELAY_TOKEN".into()
            },
            Call::UpsertEnv {
                key: "MAGPIE_RELAY_ALLOWED_ORIGINS".into()
            },
            Call::CreateDeployment {
                target: "production".into()
            },
            Call::GetDeployment("dpl_1".into()),
        ],
        "project lookup, env upserts, deployment and readiness poll must be ordered"
    );

    let token = provider.env_write("MAGPIE_RELAY_TOKEN");
    assert!(
        token.1 == RELAY_TOKEN,
        "the relay credential was not upserted"
    );
    assert_eq!(token.2, EnvType::Encrypted);
    assert_eq!(token.3, vec![EnvTarget::Production]);

    let origins = provider.env_write("MAGPIE_RELAY_ALLOWED_ORIGINS");
    assert_eq!(origins.1, format!("[\"{ORIGIN}\"]"));
    assert_eq!(origins.2, EnvType::Plain);

    assert_eq!(
        health.calls.len(),
        1,
        "exactly one authenticated health probe"
    );
    let (origin, auth) = &health.calls[0];
    assert_eq!(origin, "https://demo-abc.vercel.app");
    assert!(
        matches!(auth, EndpointAuth::Token { token } if token == RELAY_TOKEN),
        "the health probe must use the endpoint credential"
    );
    for path in ["api/relay.js", "lib/fetch-relay/egress.js", "vercel.json"] {
        assert!(
            provider.deployment_files.iter().any(|file| file == path),
            "the packaged template must include {path}"
        );
    }

    let saved = Config::load(&config).unwrap();
    assert_eq!(saved.endpoints.len(), 1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&config).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the config stays private");
    }
    let endpoint = &saved.endpoints[0];
    assert_eq!(endpoint.id, report.endpoint_id);
    assert_eq!(endpoint.kind, EndpointKind::Vercel);
    assert_eq!(endpoint.capabilities, vec![Capability::Fetch]);
    assert_eq!(endpoint.allowed_origins, vec![ORIGIN.to_string()]);
    assert_eq!(endpoint.endpoint, "https://demo-abc.vercel.app");
    assert!(
        matches!(&endpoint.auth, EndpointAuth::Token { token } if token == RELAY_TOKEN),
        "the endpoint credential was not stored"
    );
    assert!(saved.pools.is_empty(), "deploy must not create a pool");
    assert!(
        saved.bindings.is_empty(),
        "deploy must not create a pool binding"
    );

    let report_text = report.to_string();
    assert!(report_text.contains("fetch only"));
    assert!(report_text.contains("https://demo-abc.vercel.app"));
    assert_no_credentials(&report_text);
    assert_no_credentials(&format!("{saved:?}"));
}

#[tokio::test]
async fn creates_a_project_only_after_a_confirmed_absence() {
    let dir = tempfile::tempdir().unwrap();
    let config = temp_config(&dir);
    let mut provider = FakeProvider::found();
    provider.lookup = Lookup::Absent;
    provider.create = Some(Ok(project()));
    let mut health = FakeHealth::new(204);

    deploy_vercel(&mut provider, &mut health, &config, &request())
        .await
        .expect("deploy succeeds");

    assert_eq!(
        provider.calls[..2],
        [
            Call::GetProject("demo".into()),
            Call::CreateProject("demo".into())
        ],
        "a project is created only after the lookup confirms it is absent"
    );
    assert_eq!(endpoint_count(&config), 1);
}

#[tokio::test]
async fn access_denied_stops_before_any_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let config = temp_config(&dir);
    let mut provider = FakeProvider::found();
    provider.lookup = Lookup::Denied;
    let mut health = FakeHealth::new(204);

    let error = deploy_vercel(&mut provider, &mut health, &config, &request())
        .await
        .expect_err("access denied must fail");

    assert!(matches!(error, DeployError::AccessDenied));
    assert_eq!(provider.calls, vec![Call::GetProject("demo".into())]);
    assert!(provider.env_writes.is_empty());
    assert!(health.calls.is_empty());
    assert_eq!(endpoint_count(&config), 0);
    assert_no_credentials(&error.to_string());
}

#[tokio::test]
async fn ambiguous_create_is_not_replayed() {
    let dir = tempfile::tempdir().unwrap();
    let config = temp_config(&dir);
    let mut provider = FakeProvider::found();
    provider.lookup = Lookup::Absent;
    provider.create = Some(Err(DeployError::AmbiguousProvider));
    let mut health = FakeHealth::new(204);

    let error = deploy_vercel(&mut provider, &mut health, &config, &request())
        .await
        .expect_err("an ambiguous create must fail");

    assert!(matches!(error, DeployError::AmbiguousProvider));
    assert_eq!(
        provider.calls,
        vec![
            Call::GetProject("demo".into()),
            Call::CreateProject("demo".into())
        ],
        "the create must run exactly once, never replayed"
    );
    assert!(provider.env_writes.is_empty());
    assert!(health.calls.is_empty());
    assert_eq!(endpoint_count(&config), 0);
}

#[tokio::test]
async fn ambiguous_env_upsert_is_not_replayed() {
    let dir = tempfile::tempdir().unwrap();
    let config = temp_config(&dir);
    let mut provider = FakeProvider::found();
    provider.env = VecDeque::from([Err(DeployError::AmbiguousProvider)]);
    let mut health = FakeHealth::new(204);

    let error = deploy_vercel(&mut provider, &mut health, &config, &request())
        .await
        .expect_err("an ambiguous upsert must fail");

    assert!(matches!(error, DeployError::AmbiguousProvider));
    assert_eq!(
        provider.calls,
        vec![
            Call::GetProject("demo".into()),
            Call::UpsertEnv {
                key: "MAGPIE_RELAY_TOKEN".into()
            }
        ],
        "the failed upsert must not be replayed, and the second key must not be sent"
    );
    assert!(health.calls.is_empty());
    assert_eq!(endpoint_count(&config), 0);
}

#[tokio::test]
async fn ambiguous_deploy_is_not_replayed() {
    let dir = tempfile::tempdir().unwrap();
    let config = temp_config(&dir);
    let mut provider = FakeProvider::found();
    provider.deploy = Some(Err(DeployError::AmbiguousProvider));
    let mut health = FakeHealth::new(204);

    let error = deploy_vercel(&mut provider, &mut health, &config, &request())
        .await
        .expect_err("an ambiguous deployment must fail");

    assert!(matches!(error, DeployError::AmbiguousProvider));
    assert_eq!(
        provider.calls.last(),
        Some(&Call::CreateDeployment {
            target: "production".into()
        }),
        "the deployment request is the last call"
    );
    assert_eq!(
        provider
            .calls
            .iter()
            .filter(|call| matches!(call, Call::CreateDeployment { .. }))
            .count(),
        1,
        "the deployment must run exactly once, never replayed"
    );
    assert!(health.calls.is_empty());
    assert_eq!(endpoint_count(&config), 0);
}

#[tokio::test]
async fn an_invalid_deployment_url_receives_no_credential() {
    for url in [
        "http://demo-abc.vercel.app",
        "https://demo-abc.vercel.app.evil.example",
        "https://user@demo-abc.vercel.app",
        "https://demo-abc.vercel.app/path",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let config = temp_config(&dir);
        let mut provider = FakeProvider::found();
        provider.polls = VecDeque::from([Ok(ready(url, "prj_demo"))]);
        let mut health = FakeHealth::new(204);

        let error = deploy_vercel(&mut provider, &mut health, &config, &request())
            .await
            .expect_err("an unsafe deployment URL must fail");

        assert!(
            matches!(error, DeployError::InvalidDeploymentUrl { .. }),
            "{url}: unexpected error {error}"
        );
        assert!(health.calls.is_empty(), "{url}: no credential may be sent");
        assert_eq!(endpoint_count(&config), 0, "{url}: no registration");
        assert_no_credentials(&error.to_string());
    }
}

#[tokio::test]
async fn a_protected_deployment_redirect_is_not_trusted() {
    let dir = tempfile::tempdir().unwrap();
    let config = temp_config(&dir);
    let mut provider = FakeProvider::found();
    let mut health = FakeHealth::new(302);

    let error = deploy_vercel(&mut provider, &mut health, &config, &request())
        .await
        .expect_err("a protected deployment must fail");

    assert!(matches!(error, DeployError::Protected { .. }));
    assert_eq!(health.calls.len(), 1, "the probe is bounded to one request");
    assert_eq!(endpoint_count(&config), 0);
    assert_no_credentials(&error.to_string());
}

#[tokio::test]
async fn an_unexpected_health_status_blocks_registration() {
    let dir = tempfile::tempdir().unwrap();
    let config = temp_config(&dir);
    let mut provider = FakeProvider::found();
    let mut health = FakeHealth::new(200);

    let error = deploy_vercel(&mut provider, &mut health, &config, &request())
        .await
        .expect_err("a non-204 health answer must fail");

    assert!(matches!(error, DeployError::Health { status: 200, .. }));
    assert_eq!(endpoint_count(&config), 0);
}

#[tokio::test]
async fn readiness_wait_is_bounded_by_the_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let config = temp_config(&dir);
    let mut provider = FakeProvider::found();
    provider.polls.clear();
    let mut health = FakeHealth::new(204);
    let mut request = request();
    request.readiness_timeout = Duration::from_millis(40);
    request.poll_interval = Duration::from_millis(5);

    let started = Instant::now();
    let error = deploy_vercel(&mut provider, &mut health, &config, &request)
        .await
        .expect_err("a stalled deployment must time out");

    assert!(matches!(error, DeployError::ReadinessTimeout { .. }));
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "the wait is bounded"
    );
    let polls = provider
        .calls
        .iter()
        .filter(|call| matches!(call, Call::GetDeployment(_)))
        .count();
    assert!(polls > 0 && polls < 20, "polling is bounded: {polls}");
    assert!(health.calls.is_empty());
    assert_eq!(endpoint_count(&config), 0);
}

#[tokio::test]
async fn a_failed_config_save_leaves_no_partial_registration() {
    let dir = tempfile::tempdir().unwrap();
    let config = temp_config(&dir);
    let before = std::fs::read(&config).unwrap();
    // Config::save writes `<path>.tmp` before renaming; a directory there makes
    // the write fail after the remote endpoint has already been verified.
    std::fs::create_dir(config.with_extension("toml.tmp")).unwrap();
    let mut provider = FakeProvider::found();
    let mut health = FakeHealth::new(204);

    let error = deploy_vercel(&mut provider, &mut health, &config, &request())
        .await
        .expect_err("a failed save must fail");

    assert!(matches!(error, DeployError::RegistrationFailed { .. }));
    assert_eq!(
        std::fs::read(&config).unwrap(),
        before,
        "config is untouched"
    );
    assert_eq!(endpoint_count(&config), 0);
    assert_no_credentials(&error.to_string());
}

#[tokio::test]
async fn repeated_deploy_reuses_the_endpoint_id() {
    let dir = tempfile::tempdir().unwrap();
    let config = temp_config(&dir);

    let mut first = FakeProvider::found();
    let mut health = FakeHealth::new(204);
    let first_report = deploy_vercel(&mut first, &mut health, &config, &request())
        .await
        .expect("first deploy succeeds");

    let mut second = FakeProvider::found();
    second.polls = VecDeque::from([Ok(ready("https://demo-def.vercel.app", "prj_demo"))]);
    let second_report = deploy_vercel(&mut second, &mut health, &config, &request())
        .await
        .expect("second deploy succeeds");

    assert_eq!(first_report.endpoint_id, second_report.endpoint_id);
    assert!(!first_report.updated);
    assert!(second_report.updated);
    assert!(
        first.env_write("MAGPIE_RELAY_TOKEN").1 == second.env_write("MAGPIE_RELAY_TOKEN").1,
        "the repeated upsert must carry the same credential"
    );
    let saved = Config::load(&config).unwrap();
    assert_eq!(saved.endpoints.len(), 1, "no duplicate endpoint");
    assert_eq!(saved.endpoints[0].id, first_report.endpoint_id);
    assert_eq!(saved.endpoints[0].capabilities, vec![Capability::Fetch]);
    assert_eq!(saved.endpoints[0].endpoint, "https://demo-def.vercel.app");
}

#[tokio::test]
async fn a_tls_valid_deployment_url_for_the_wrong_project_gets_no_relay_credential() {
    let dir = tempfile::tempdir().unwrap();
    let config = temp_config(&dir);
    let mut provider = FakeProvider::found();
    provider.polls = VecDeque::from([Ok(ready("https://other-project.vercel.app", "prj_other"))]);
    let mut health = FakeHealth::new(204);

    let error = deploy_vercel(&mut provider, &mut health, &config, &request())
        .await
        .expect_err("a deployment from another project must fail");

    assert!(matches!(error, DeployError::ProjectMismatch { .. }));
    assert!(
        health.calls.is_empty(),
        "ZERO relay credentials may be sent to a deployment of the wrong project"
    );
    assert_eq!(endpoint_count(&config), 0, "no local registration");
    assert_no_credentials(&error.to_string());
}

#[tokio::test]
async fn registration_refuses_to_overwrite_a_non_vercel_endpoint() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let mut config = Config::default();
    config
        .endpoints
        .push(proxy_pool_core::config::EndpointConfig {
            id: "ep_0123456789abcdef".into(),
            name: "vercel-demo".into(),
            endpoint: "https://relay.example".into(),
            capabilities: vec![Capability::Tunnel],
            auth: EndpointAuth::Token {
                token: "existing-token".into(),
            },
            ..Default::default()
        });
    config.save(&path).unwrap();

    let error = register_endpoint(
        &path,
        &EndpointRegistration {
            project: "demo".into(),
            endpoint_name: None,
            endpoint_url: "https://demo-abc.vercel.app".into(),
            relay_token: RELAY_TOKEN.into(),
            allowed_origins: vec![ORIGIN.into()],
        },
    )
    .expect_err("a name collision must not be overwritten");

    assert!(matches!(error, DeployError::EndpointNameConflict { .. }));
    let saved = Config::load(&path).unwrap();
    assert_eq!(saved.endpoints.len(), 1);
    assert_eq!(saved.endpoints[0].capabilities, vec![Capability::Tunnel]);
}

// --- Provider request contract over a recording transport ---

struct Recorded {
    token: String,
    method: Method,
    path: String,
    body: Option<Vec<u8>>,
}

struct RecordingTransport {
    requests: Vec<Recorded>,
    responses: VecDeque<ProviderResponse>,
}

impl Transport for RecordingTransport {
    async fn execute(
        &mut self,
        token: &Secret,
        request: ProviderRequest,
    ) -> Result<ProviderResponse, DeployError> {
        self.requests.push(Recorded {
            token: token.expose().to_string(),
            method: request.method,
            path: request.path,
            body: request.body,
        });
        self.responses.pop_front().ok_or(DeployError::Provider)
    }
}

fn json_response(body: &str) -> ProviderResponse {
    ProviderResponse {
        status: 200,
        body: body.as_bytes().to_vec(),
    }
}

#[tokio::test]
async fn provider_requests_use_fixed_authority_paths_and_only_the_provider_token() {
    let transport = RecordingTransport {
        requests: Vec::new(),
        responses: VecDeque::from([
            ProviderResponse {
                status: 404,
                body: Vec::new(),
            },
            json_response(r#"{"id":"prj_demo","name":"demo"}"#),
            json_response("{}"),
            json_response("{}"),
            json_response(
                r#"{"id":"dpl_1","url":"https://demo-abc.vercel.app","projectId":"prj_demo","readyState":"QUEUED"}"#,
            ),
            json_response(
                r#"{"id":"dpl_1","url":"https://demo-abc.vercel.app","projectId":"prj_demo","readyState":"READY"}"#,
            ),
        ]),
    };
    let mut api = VercelApi::new(transport, Secret::new(PROVIDER_TOKEN.into()));

    assert!(api.get_project("demo").await.unwrap().is_none());
    let project = api.create_project("demo").await.unwrap();
    api.upsert_env(
        &project.id,
        "MAGPIE_RELAY_TOKEN",
        RELAY_TOKEN,
        EnvType::Encrypted,
        &[EnvTarget::Production],
    )
    .await
    .unwrap();
    api.upsert_env(
        &project.id,
        "MAGPIE_RELAY_ALLOWED_ORIGINS",
        &format!("[\"{ORIGIN}\"]"),
        EnvType::Plain,
        &[EnvTarget::Production],
    )
    .await
    .unwrap();
    let deployment = api
        .create_deployment(DeploymentRequest {
            project: "demo".into(),
            files: Vec::new(),
            target: EnvTarget::Production,
        })
        .await
        .unwrap();
    api.get_deployment(&deployment.id).await.unwrap();

    let paths: Vec<&str> = api
        .transport()
        .requests
        .iter()
        .map(|request| request.path.as_str())
        .collect();
    assert_eq!(
        paths,
        [
            "/v9/projects/demo",
            "/v11/projects",
            "/v10/projects/prj_demo/env?upsert=true",
            "/v10/projects/prj_demo/env?upsert=true",
            "/v13/deployments?skipAutoDetectionConfirmation=1",
            "/v13/deployments/dpl_1",
        ]
    );
    let methods: Vec<Method> = api
        .transport()
        .requests
        .iter()
        .map(|request| request.method)
        .collect();
    assert_eq!(
        methods,
        [
            Method::Get,
            Method::Post,
            Method::Post,
            Method::Post,
            Method::Post,
            Method::Get,
        ]
    );
    assert!(
        api.transport()
            .requests
            .iter()
            .all(|request| request.token == PROVIDER_TOKEN),
        "every provider request carries the provider token"
    );
    assert!(
        api.transport()
            .requests
            .iter()
            .all(|request| !request.path.contains(RELAY_TOKEN)),
        "the endpoint credential never appears in a provider path"
    );
    assert!(
        api.transport().requests.iter().all(|request| {
            !request
                .body
                .as_ref()
                .is_some_and(|body| String::from_utf8_lossy(body).contains(PROVIDER_TOKEN))
        }),
        "the provider token is never copied into a request body"
    );
}

#[tokio::test]
async fn provider_redirects_are_a_failure_and_never_followed() {
    let transport = RecordingTransport {
        requests: Vec::new(),
        responses: VecDeque::from([ProviderResponse {
            status: 302,
            body: Vec::new(),
        }]),
    };
    let mut api = VercelApi::new(transport, Secret::new(PROVIDER_TOKEN.into()));

    let error = api
        .get_project("demo")
        .await
        .expect_err("a redirect must not be followed");

    assert!(matches!(error, DeployError::ProviderResponse));
    assert_eq!(api.transport().requests.len(), 1, "exactly one request");
}

// --- Packaged template ---

#[test]
fn packaging_routes_fetch_and_health_and_keeps_egress_disabled() {
    let files = proxy_pool_cli::deploy::vercel::template::files();
    let read = |path: &str| {
        files
            .iter()
            .find(|file| file.path == path)
            .unwrap_or_else(|| panic!("missing {path}"))
            .contents
            .clone()
    };

    let adapter = read("api/relay.js");
    assert!(adapter.contains("../lib/fetch-relay/index.js"));
    assert!(!adapter.contains("../../fetch-relay/src"));
    assert!(!adapter.contains("/tunnel"));

    let egress = read("lib/fetch-relay/egress.js");
    assert!(
        egress.contains("supported: false"),
        "the unreviewed egress adapter stays disabled"
    );
    assert!(
        !egress.contains("process.env"),
        "no environment binding can enable egress"
    );
    assert!(
        !egress.contains("fetch(") && !egress.contains("connect("),
        "the packaged egress has no network primitive"
    );

    let vercel: serde_json::Value = serde_json::from_str(&read("vercel.json")).unwrap();
    let routes = vercel["routes"].as_array().expect("routes");
    for path in ["/fetch", "/health"] {
        let route = routes
            .iter()
            .find(|route| route["src"] == path)
            .unwrap_or_else(|| panic!("missing route {path}"));
        assert_eq!(route["dest"], "/api/relay");
        assert_eq!(route["transforms"][0]["type"], "request.path");
        assert_eq!(route["transforms"][0]["op"], "set");
        assert_eq!(route["transforms"][0]["args"], path);
    }

    let package: serde_json::Value = serde_json::from_str(&read("package.json")).unwrap();
    assert_eq!(package["type"], "module");
}
