//! `POST /api/deploy/vercel`: deploy the fetch relay, verify it, and register
//! the resulting fetch-only endpoint.
//!
//! The provider token is used once for this request and never stored in the
//! config or returned in a response. The deploy library registers into a
//! private scratch copy of the config, so the running config is only written by
//! [`ConfigStore::mutate_async`](crate::ConfigStore::mutate_async) after the
//! deployment succeeded.

use std::{
    fmt,
    future::Future,
    path::{Path, PathBuf},
    time::Duration,
};

use axum::{Json, Router, extract::State, routing::post};
use proxy_pool_core::config::{Capability, Config, EndpointAuth, EndpointKind};
use proxy_pool_deploy::{
    DeployError, DeployReport, DeployRequest, HealthProbe, Secret, VercelApi, deploy_vercel,
    vercel::transport::HttpsTransport,
};
use serde::{Deserialize, Serialize};
use tempfile::TempDir;

use crate::{ApiError, AppState, extract::ApiJson};

/// How long one provider request may take (the CLI's value).
const PROVIDER_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the deployment and its health check may take to become ready.
const READINESS_TIMEOUT: Duration = Duration::from_secs(120);
const POLL_INTERVAL: Duration = Duration::from_secs(2);
const HEALTH_TIMEOUT: Duration = Duration::from_secs(10);

/// Runs one Vercel deployment against a config copy.
///
/// The production implementation talks to the real provider over HTTPS;
/// tests substitute a recording provider and health probe so no test contacts
/// a provider. The trait is the route's only injection point.
pub trait VercelDeployer: Clone + Send + Sync + 'static {
    /// The future is `Send` so the route handler stays `Send`.
    fn deploy(
        &self,
        config_path: &Path,
        request: &DeployRequest,
        token: Secret,
    ) -> impl Future<Output = Result<DeployReport, DeployError>> + Send;
}

/// The production backend: the HTTPS provider transport and the transport
/// crate's authenticated health probe.
#[derive(Clone, Copy)]
struct ProductionDeploy;

impl VercelDeployer for ProductionDeploy {
    async fn deploy(
        &self,
        config_path: &Path,
        request: &DeployRequest,
        token: Secret,
    ) -> Result<DeployReport, DeployError> {
        let mut provider = VercelApi::new(HttpsTransport::new(PROVIDER_TIMEOUT), token);
        let mut health = RelayProbe {
            timeout: HEALTH_TIMEOUT,
        };
        deploy_vercel(&mut provider, &mut health, config_path, request).await
    }
}

/// A [`HealthProbe`] over [`proxy_pool_transport::health::probe_health`].
struct RelayProbe {
    timeout: Duration,
}

impl HealthProbe for RelayProbe {
    async fn probe(&mut self, origin: &str, auth: &EndpointAuth) -> Result<u16, DeployError> {
        // The endpoint credential must never be sent over cleartext; the
        // deployment URL is already validated as HTTPS, and this keeps the
        // probe safe even if that ever changes.
        let url = url::Url::parse(origin).map_err(|_| DeployError::Provider)?;
        if url.scheme() != "https" {
            return Err(DeployError::Provider);
        }
        proxy_pool_transport::health::probe_health(origin, auth, self.timeout)
            .await
            .map_err(|_| DeployError::Provider)
    }
}

/// The deploy routes with the production backend.
pub(crate) fn router() -> Router<AppState> {
    router_with(ProductionDeploy)
}

pub(crate) fn router_with<V: VercelDeployer>(deployer: V) -> Router<AppState> {
    Router::new().route(
        "/api/deploy/vercel",
        post(
            move |state: State<AppState>, body: ApiJson<DeployVercelRequest>| {
                let deployer = deployer.clone();
                async move { handle(state, deployer, body).await }
            },
        ),
    )
}

/// The body of `POST /api/deploy/vercel`.
///
/// The provider token is a write-only secret: [`fmt::Debug`] redacts it.
#[derive(Deserialize)]
struct DeployVercelRequest {
    project: String,
    origins: Vec<String>,
    endpoint_name: Option<String>,
    token: String,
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

/// The response of `POST /api/deploy/vercel`: the registered endpoint. It never
/// carries either credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct DeployVercelResponse {
    endpoint_id: String,
    endpoint_name: String,
    endpoint_url: String,
    updated: bool,
}

async fn handle<V: VercelDeployer>(
    State(state): State<AppState>,
    deployer: V,
    ApiJson(body): ApiJson<DeployVercelRequest>,
) -> Result<Json<DeployVercelResponse>, ApiError> {
    let DeployVercelRequest {
        project,
        origins,
        endpoint_name,
        token,
    } = body;
    if token.trim().is_empty() {
        return Err(ApiError::bad_request("a provider token is required"));
    }
    if endpoint_name
        .as_deref()
        .is_some_and(|name| name.trim().is_empty())
    {
        return Err(ApiError::bad_request("the endpoint name must not be blank"));
    }
    let request = DeployRequest {
        project,
        origins,
        endpoint_name,
        relay_token: DeployRequest::new_relay_token(),
        readiness_timeout: READINESS_TIMEOUT,
        poll_interval: POLL_INTERVAL,
    };

    let scratch = ScratchConfig::new(&state.store().snapshot())?;
    let report = deployer
        .deploy(scratch.path(), &request, Secret::new(token))
        .await
        .map_err(deploy_error)?;

    let registered = Config::load(scratch.path())
        .map_err(|_| ApiError::internal("the deployment registration is not readable"))?
        .endpoints
        .into_iter()
        .find(|endpoint| endpoint.id == report.endpoint_id)
        .ok_or_else(|| ApiError::internal("the deployment registration is missing"))?;
    if registered.kind != EndpointKind::Vercel || registered.capabilities != vec![Capability::Fetch]
    {
        return Err(ApiError::internal(
            "the deployment registration is not a fetch-only Vercel endpoint",
        ));
    }
    let endpoint_id = registered.id.clone();
    let endpoint_name = registered.name.clone();
    let endpoint_url = registered.endpoint.clone();

    let updated = state
        .store()
        .mutate_async(move |config| {
            match config
                .endpoints
                .iter_mut()
                .find(|existing| existing.id == registered.id)
            {
                Some(existing) => {
                    *existing = registered;
                    Ok(true)
                }
                None => {
                    config.endpoints.push(registered);
                    Ok(false)
                }
            }
        })
        .await?;

    Ok(Json(DeployVercelResponse {
        endpoint_id,
        endpoint_name,
        endpoint_url,
        updated,
    }))
}

/// A private scratch copy of the running config.
///
/// The deploy library reads and registers into this copy; the real config file
/// is never touched by it. Dropping the value removes the copy.
struct ScratchConfig {
    _dir: TempDir,
    path: PathBuf,
}

impl ScratchConfig {
    fn new(config: &Config) -> Result<Self, ApiError> {
        let dir = tempfile::tempdir().map_err(|error| {
            ApiError::internal(format!("could not create a scratch directory: {error}"))
        })?;
        let path = dir.path().join("config.toml");
        // Only the endpoint registry is copied: the deploy library reads it
        // for credential reuse and name conflicts, and web or relay secrets
        // have no reason to reach the scratch file.
        Config {
            endpoints: config.endpoints.clone(),
            ..Config::default()
        }
        .save(&path)
        .map_err(|_| ApiError::internal("could not write the scratch config"))?;
        Ok(Self { _dir: dir, path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

/// Maps a deployment failure to the API envelope.
///
/// The provider token is never part of a [`DeployError`]; the unexpected
/// failures keep a generic message and are logged in full.
fn deploy_error(error: DeployError) -> ApiError {
    let message = error.to_string();
    match error {
        DeployError::InvalidProject
        | DeployError::InvalidOrigin
        | DeployError::InvalidEndpointName
        | DeployError::MissingProviderToken => ApiError::bad_request(message),
        DeployError::AccessDenied => ApiError::forbidden(message),
        DeployError::EndpointNameConflict { .. }
        | DeployError::EndpointCredentialConflict { .. } => ApiError::conflict(message),
        other => {
            tracing::warn!(error = %other, "vercel deploy failed");
            ApiError::internal("the deployment failed")
        }
    }
}
