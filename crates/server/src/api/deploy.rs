//! `POST /api/deploy/vercel` and `POST /api/deploy/cloudflare`: deploy a
//! relay, verify it, and register the resulting endpoint.
//!
//! The provider token is used once for this request and never stored in the
//! config or returned in a response. The deploy library registers into a
//! private scratch copy of the config, so the running config is only written by
//! [`ConfigStore::mutate_async`](crate::ConfigStore::mutate_async) after the
//! deployment succeeded.

use std::{
    future::Future,
    path::{Path, PathBuf},
    time::Duration,
};

use axum::{Json, Router, extract::State, routing::post};
use proxy_pool_core::{
    api::{DeployCloudflareRequest, DeployVercelRequest, DeployVercelResponse},
    config::{Capability, Config, EndpointConfig, EndpointKind},
};
use proxy_pool_deploy::{
    DeployError, DeployReport, DeployRequest, RelayHealthProbe, Secret, VercelApi,
    cloudflare::{
        CloudflareApi, CloudflareRequest, RelayKind, deploy_cloudflare,
        transport::HttpsTransport as CloudflareHttpsTransport,
    },
    deploy_vercel,
    registration::{CLOUDFLARE_NAME_PREFIX, VERCEL_NAME_PREFIX, default_endpoint_name},
    vercel::transport::HttpsTransport,
};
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

/// Runs one Cloudflare deployment against a config copy.
///
/// The trait mirrors [`VercelDeployer`]: production talks to the real provider
/// over HTTPS, tests substitute a recording provider and health probe, and the
/// route only depends on this injection point.
pub trait CloudflareDeployer: Clone + Send + Sync + 'static {
    /// The future is `Send` so the route handler stays `Send`.
    fn deploy(
        &self,
        config_path: &Path,
        request: &CloudflareRequest,
        token: Secret,
    ) -> impl Future<Output = Result<DeployReport, DeployError>> + Send;
}

/// The production Vercel backend: the HTTPS provider transport and the
/// transport crate's authenticated health probe.
#[derive(Clone, Copy)]
pub(crate) struct ProductionVercelDeploy;

impl VercelDeployer for ProductionVercelDeploy {
    async fn deploy(
        &self,
        config_path: &Path,
        request: &DeployRequest,
        token: Secret,
    ) -> Result<DeployReport, DeployError> {
        let mut provider = VercelApi::new(
            HttpsTransport::new(
                proxy_pool_deploy::vercel::transport::API_HOST,
                PROVIDER_TIMEOUT,
            ),
            token,
        );
        let mut health = RelayHealthProbe {
            timeout: HEALTH_TIMEOUT,
        };
        deploy_vercel(&mut provider, &mut health, config_path, request).await
    }
}

/// The production Cloudflare backend: the fixed-host HTTPS transport and the
/// same authenticated health probe.
#[derive(Clone, Copy)]
pub(crate) struct ProductionCloudflareDeploy;

impl CloudflareDeployer for ProductionCloudflareDeploy {
    async fn deploy(
        &self,
        config_path: &Path,
        request: &CloudflareRequest,
        token: Secret,
    ) -> Result<DeployReport, DeployError> {
        let mut provider =
            CloudflareApi::new(CloudflareHttpsTransport::new(PROVIDER_TIMEOUT), token);
        let mut health = RelayHealthProbe {
            timeout: HEALTH_TIMEOUT,
        };
        deploy_cloudflare(&mut provider, &mut health, config_path, request).await
    }
}

/// The deploy routes with the production backends.
pub(crate) fn router() -> Router<AppState> {
    router_with(ProductionVercelDeploy, ProductionCloudflareDeploy)
}

pub(crate) fn router_with<V: VercelDeployer, C: CloudflareDeployer>(
    vercel: V,
    cloudflare: C,
) -> Router<AppState> {
    Router::new()
        .route(
            "/api/deploy/vercel",
            post(
                move |state: State<AppState>, body: ApiJson<DeployVercelRequest>| {
                    let deployer = vercel.clone();
                    async move { handle(state, deployer, body).await }
                },
            ),
        )
        .route(
            "/api/deploy/cloudflare",
            post(
                move |state: State<AppState>, body: ApiJson<DeployCloudflareRequest>| {
                    let deployer = cloudflare.clone();
                    async move { handle_cloudflare(state, deployer, body).await }
                },
            ),
        )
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
    // The CLI trims a pasted token too; the trimmed value is what is used.
    let token = token.trim().to_owned();
    if token.is_empty() {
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

    // The config is snapshotted before the deployment, which can take a
    // while. A concurrent mutation in that window is not merged into the
    // scratch copy; the final registration below is applied under the store
    // lock, so the live config is never lost. Accepted for a single-operator
    // console.
    let name = request
        .endpoint_name
        .clone()
        .unwrap_or_else(|| default_endpoint_name(VERCEL_NAME_PREFIX, &request.project));
    let scratch = ScratchConfig::new(&state.store().snapshot(), &name)?;
    let report = deployer
        .deploy(scratch.path(), &request, Secret::new(token))
        .await
        .map_err(deploy_error)?;

    let registered = registered_endpoint(&scratch, &report.endpoint_id)?;
    if registered.kind != EndpointKind::Vercel || registered.capabilities != vec![Capability::Fetch]
    {
        return Err(ApiError::internal(
            "the deployment registration is not a fetch-only Vercel endpoint",
        ));
    }

    Ok(Json(apply_registration(&state, registered).await?))
}

async fn handle_cloudflare<C: CloudflareDeployer>(
    State(state): State<AppState>,
    deployer: C,
    ApiJson(body): ApiJson<DeployCloudflareRequest>,
) -> Result<Json<DeployVercelResponse>, ApiError> {
    let DeployCloudflareRequest {
        account_id,
        worker_name,
        kind,
        origins,
        endpoint_name,
        token,
    } = body;
    // The CLI trims a pasted token too; the trimmed value is what is used.
    let token = token.trim().to_owned();
    if token.is_empty() {
        return Err(ApiError::bad_request("a provider token is required"));
    }
    if endpoint_name
        .as_deref()
        .is_some_and(|name| name.trim().is_empty())
    {
        return Err(ApiError::bad_request("the endpoint name must not be blank"));
    }
    let kind = match kind.as_str() {
        "tunnel" => RelayKind::Tunnel,
        "fetch" => RelayKind::Fetch,
        _ => {
            return Err(ApiError::bad_request(
                "the relay kind must be tunnel or fetch",
            ));
        }
    };
    let request = CloudflareRequest {
        account_id,
        worker_name,
        kind,
        origins,
        endpoint_name,
        relay_token: CloudflareRequest::new_relay_token(),
        readiness_timeout: READINESS_TIMEOUT,
        poll_interval: POLL_INTERVAL,
    };

    // Same snapshot-and-apply contract as the Vercel route.
    let name = request
        .endpoint_name
        .clone()
        .unwrap_or_else(|| default_endpoint_name(CLOUDFLARE_NAME_PREFIX, &request.worker_name));
    let scratch = ScratchConfig::new(&state.store().snapshot(), &name)?;
    let report = deployer
        .deploy(scratch.path(), &request, Secret::new(token))
        .await
        .map_err(deploy_error)?;

    let registered = registered_endpoint(&scratch, &report.endpoint_id)?;
    if registered.kind != EndpointKind::Cloudflare
        || registered.capabilities != vec![kind.capability()]
    {
        return Err(ApiError::internal(
            "the deployment registration is not a Cloudflare endpoint with the requested capability",
        ));
    }

    Ok(Json(apply_registration(&state, registered).await?))
}

/// Reloads the endpoint the deploy library registered in the scratch config.
fn registered_endpoint(
    scratch: &ScratchConfig,
    endpoint_id: &str,
) -> Result<EndpointConfig, ApiError> {
    Config::load(scratch.path())
        .map_err(|_| ApiError::internal("the deployment registration is not readable"))?
        .endpoints
        .into_iter()
        .find(|endpoint| endpoint.id == endpoint_id)
        .ok_or_else(|| ApiError::internal("the deployment registration is missing"))
}

/// Applies a verified registration to the running config under the store lock.
async fn apply_registration(
    state: &AppState,
    registered: EndpointConfig,
) -> Result<DeployVercelResponse, ApiError> {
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

    Ok(DeployVercelResponse {
        endpoint_id,
        endpoint_name,
        endpoint_url,
        updated,
    })
}

/// A private scratch copy of the running config.
///
/// The deploy library reads and registers into this copy; the real config file
/// is never touched by it. Dropping the value removes the copy on every path,
/// including a failed deployment.
struct ScratchConfig {
    _dir: TempDir,
    path: PathBuf,
}

impl ScratchConfig {
    fn new(config: &Config, name: &str) -> Result<Self, ApiError> {
        // tempfile's default directory mode follows the umask (0755 here);
        // the scratch file holds an endpoint credential, so the directory is
        // forced to owner-only.
        let mut builder = tempfile::Builder::new();
        builder.prefix("proxy-pool-deploy-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let dir = builder.tempdir().map_err(|error| {
            ApiError::internal(format!("could not create a scratch directory: {error}"))
        })?;
        let path = dir.path().join("config.toml");
        // Only the endpoint the deploy can reuse or collide with is copied:
        // the library looks it up by the requested name. No other endpoint
        // credential, and no web or relay secret, reaches the scratch file.
        let endpoints = config
            .endpoints
            .iter()
            .filter(|endpoint| endpoint.name.eq_ignore_ascii_case(name))
            .cloned()
            .collect();
        Config {
            endpoints,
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
        | DeployError::InvalidAccountId
        | DeployError::InvalidWorkerName
        | DeployError::InvalidRelayToken
        | DeployError::MissingProviderToken => ApiError::bad_request(message),
        DeployError::AccessDenied => ApiError::forbidden(message),
        DeployError::EndpointNameConflict { .. }
        | DeployError::EndpointCredentialConflict { .. } => ApiError::conflict(message),
        other => {
            tracing::warn!(error = %other, "deploy failed");
            ApiError::internal("the deployment failed")
        }
    }
}

#[cfg(test)]
mod tests {
    use proxy_pool_core::config::{Capability, Config, EndpointAuth, EndpointConfig};

    use super::ScratchConfig;

    fn endpoint(id: &str, name: &str, token: &str) -> EndpointConfig {
        EndpointConfig {
            id: id.into(),
            name: name.into(),
            endpoint: "https://relay.example".into(),
            capabilities: vec![Capability::Fetch],
            auth: EndpointAuth::Token {
                token: token.into(),
            },
            ..EndpointConfig::default()
        }
    }

    #[test]
    fn the_scratch_copy_is_private_single_endpoint_and_cleaned_up() {
        let mut config = Config::default();
        config
            .endpoints
            .push(endpoint("ep_a", "wanted", "dummy-token-a"));
        config
            .endpoints
            .push(endpoint("ep_b", "unrelated", "dummy-token-b"));

        let scratch = ScratchConfig::new(&config, "wanted").expect("the scratch");
        let path = scratch.path().to_path_buf();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = path.parent().expect("the scratch directory");
            let mode = std::fs::metadata(dir)
                .expect("the scratch directory exists")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700, "the scratch directory is owner-only");
        }

        let saved = Config::load(&path).expect("the scratch config is valid");
        assert_eq!(saved.endpoints.len(), 1, "only the matching endpoint");
        assert_eq!(saved.endpoints[0].name, "wanted");
        let text = std::fs::read_to_string(&path).expect("the scratch file");
        assert!(
            !text.contains("dummy-token-b"),
            "no unrelated endpoint credential is copied"
        );

        drop(scratch);
        assert!(!path.exists(), "the scratch copy is removed on drop");
    }
}
