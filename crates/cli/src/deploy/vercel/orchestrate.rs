//! The deployment flow: verify before sending any endpoint credential to the
//! deployment, and register locally only after an authenticated 204.

use std::{
    path::Path,
    time::{Duration, Instant},
};

use proxy_pool_core::{
    config::{Config, EndpointAuth, EndpointKind},
    fetch::OriginPolicy,
};
use rand::{RngExt, distr::Alphanumeric};
use url::Url;

use crate::deploy::{
    ALLOWED_ORIGINS_ENV, DeployError, EndpointRegistration, RELAY_TOKEN_ENV, register_endpoint,
};

use super::{
    api::{Deployment, DeploymentRequest, EnvTarget, EnvType, Provider, ReadyState},
    template,
};

pub struct DeployRequest {
    pub project: String,
    pub origins: Vec<String>,
    pub endpoint_name: Option<String>,
    /// The endpoint credential. Reused from an existing endpoint by the CLI.
    pub relay_token: String,
    pub readiness_timeout: Duration,
    pub poll_interval: Duration,
}

impl DeployRequest {
    /// A 64-character relay token, comparable in strength to a 32-byte secret.
    pub fn new_relay_token() -> String {
        rand::rng()
            .sample_iter(Alphanumeric)
            .take(64)
            .map(char::from)
            .collect()
    }

    pub(crate) fn validate(&self) -> Result<(), DeployError> {
        if self.project.is_empty()
            || self.project.len() > 100
            || !self
                .project
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        {
            return Err(DeployError::InvalidProject);
        }
        OriginPolicy::new(&self.origins).map_err(|_| DeployError::InvalidOrigin)?;
        if self.relay_token.len() < 32 {
            return Err(DeployError::InvalidRelayToken);
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct DeployReport {
    pub endpoint_id: String,
    pub endpoint_name: String,
    pub endpoint_url: String,
    pub updated: bool,
}

impl std::fmt::Display for DeployReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(
            f,
            "endpoint {} ({}) at {}",
            self.endpoint_id, self.endpoint_name, self.endpoint_url
        )?;
        write!(f, "fetch only")
    }
}

/// An authenticated `HEAD /health`, expecting 204.
#[allow(async_fn_in_trait)]
pub trait HealthProbe {
    async fn probe(&mut self, origin: &str, auth: &EndpointAuth) -> Result<u16, DeployError>;
}

pub struct RelayHealthProbe {
    pub timeout: Duration,
}

impl HealthProbe for RelayHealthProbe {
    async fn probe(&mut self, origin: &str, auth: &EndpointAuth) -> Result<u16, DeployError> {
        let url = Url::parse(origin).map_err(|_| DeployError::Provider)?;
        if url.scheme() != "https" {
            return Err(DeployError::Provider);
        }
        proxy_pool_transport::health::probe_health(origin, auth, self.timeout)
            .await
            .map_err(|_| DeployError::Provider)
    }
}

/// Runs the deployment against injected provider and health implementations.
///
/// The remote mutation order is fixed: project lookup, reuse or create,
/// environment upsert, template deployment, bounded readiness wait. The
/// deployment identity is validated before the first request that carries the
/// endpoint credential.
pub async fn deploy_vercel<P, H>(
    provider: &mut P,
    health: &mut H,
    config_path: &Path,
    request: &DeployRequest,
) -> Result<DeployReport, DeployError>
where
    P: Provider,
    H: HealthProbe,
{
    request.validate()?;

    // Read-only: an existing endpoint with this name keeps its id and token,
    // so a repeated run upserts the same protected values. A collision that
    // cannot be reused is rejected before any provider mutation or probe.
    let existing = existing_endpoint(config_path, request)?;
    let relay_token = existing
        .and_then(|endpoint| endpoint.relay_token)
        .unwrap_or_else(|| request.relay_token.clone());

    let project = match provider.get_project(&request.project).await? {
        Some(project) => project,
        None => provider.create_project(&request.project).await?,
    };

    let origins_json =
        serde_json::to_string(&request.origins).map_err(|_| DeployError::InvalidOrigin)?;
    provider
        .upsert_env(
            &project.id,
            RELAY_TOKEN_ENV,
            &relay_token,
            EnvType::Encrypted,
            &[EnvTarget::Production],
        )
        .await?;
    provider
        .upsert_env(
            &project.id,
            ALLOWED_ORIGINS_ENV,
            &origins_json,
            EnvType::Plain,
            &[EnvTarget::Production],
        )
        .await?;

    let deployment = provider
        .create_deployment(DeploymentRequest {
            // The documented body requires the project name; there is no
            // verified project-id field. Use the canonical name returned by
            // the lookup and validate the deployment identity afterwards.
            project: project.name.clone(),
            files: template::files(),
            target: EnvTarget::Production,
        })
        .await?;

    // Identity is checked on every polled view, before any credential reaches
    // the deployment URL. TLS validity alone does not establish the project.
    let deployment = wait_until_ready(provider, request, deployment, &project).await?;

    let endpoint_url = deployment_url(&deployment, &project.name)?;
    let auth = EndpointAuth::Token {
        token: relay_token.clone(),
    };
    probe_until_healthy(health, request, &deployment.id, &endpoint_url, &auth).await?;

    let registered = register_endpoint(
        config_path,
        &EndpointRegistration {
            project: request.project.clone(),
            endpoint_name: request.endpoint_name.clone(),
            endpoint_url: endpoint_url.clone(),
            relay_token,
            allowed_origins: request.origins.clone(),
        },
    )
    .map_err(|error| DeployError::RegistrationFailed {
        deployment_id: deployment.id.clone(),
        reason: error.to_string(),
    })?;

    Ok(DeployReport {
        endpoint_id: registered.id,
        endpoint_name: registered.name,
        endpoint_url,
        updated: registered.updated,
    })
}

struct ExistingEndpoint {
    relay_token: Option<String>,
}

fn existing_endpoint(
    config_path: &Path,
    request: &DeployRequest,
) -> Result<Option<ExistingEndpoint>, DeployError> {
    let config = Config::load(config_path).map_err(|error| DeployError::ConfigLoad {
        reason: format!("{}: {error}", config_path.display()),
    })?;
    let name = request
        .endpoint_name
        .clone()
        .unwrap_or_else(|| crate::deploy::registration::default_endpoint_name(&request.project));
    let Some(endpoint) = config
        .endpoints
        .iter()
        .find(|endpoint| endpoint.name.eq_ignore_ascii_case(&name))
    else {
        return Ok(None);
    };
    if endpoint.kind != EndpointKind::Vercel {
        return Err(DeployError::EndpointNameConflict { name });
    }
    match &endpoint.auth {
        EndpointAuth::Token { token } if !token.is_empty() => Ok(Some(ExistingEndpoint {
            relay_token: Some(token.clone()),
        })),
        _ => Err(DeployError::EndpointCredentialConflict { name }),
    }
}

async fn wait_until_ready<P>(
    provider: &mut P,
    request: &DeployRequest,
    deployment: Deployment,
    project: &crate::deploy::vercel::api::Project,
) -> Result<Deployment, DeployError>
where
    P: Provider,
{
    let started = Instant::now();
    let deadline = started + request.readiness_timeout;
    let mut deployment = deployment;
    loop {
        check_identity(&deployment, project)?;
        match deployment.ready_state {
            ReadyState::Ready => return Ok(deployment),
            state if state.is_terminal_failure() => {
                return Err(DeployError::DeploymentFailed {
                    deployment_id: deployment.id,
                    state: state.label(),
                });
            }
            _ => {}
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(DeployError::ReadinessTimeout {
                deployment_id: deployment.id,
            });
        }
        tokio::time::sleep(request.poll_interval.min(remaining)).await;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(DeployError::ReadinessTimeout {
                deployment_id: deployment.id,
            });
        }
        deployment =
            match tokio::time::timeout(remaining, provider.get_deployment(&deployment.id)).await {
                Ok(result) => result?,
                Err(_) => {
                    return Err(DeployError::ReadinessTimeout {
                        deployment_id: deployment.id,
                    });
                }
            };
    }
}

fn check_identity(
    deployment: &Deployment,
    project: &crate::deploy::vercel::api::Project,
) -> Result<(), DeployError> {
    if deployment.project_id.as_deref() != Some(project.id.as_str()) {
        return Err(DeployError::ProjectMismatch {
            deployment_id: deployment.id.clone(),
        });
    }
    // The provider reports the project name alongside the id in the full
    // deployment view. An inconsistent pair is rejected rather than trusted.
    if let Some(name) = &deployment.project_name
        && !name.eq_ignore_ascii_case(&project.name)
    {
        return Err(DeployError::ProjectMismatch {
            deployment_id: deployment.id.clone(),
        });
    }
    Ok(())
}

/// Normalizes the deployment URL and requires a public HTTPS host belonging to
/// the expected project.
fn deployment_url(deployment: &Deployment, project_name: &str) -> Result<String, DeployError> {
    let raw = deployment
        .url
        .as_deref()
        .ok_or_else(|| DeployError::InvalidDeploymentUrl {
            deployment_id: deployment.id.clone(),
        })?;
    let candidate = if raw.contains("://") {
        raw.to_string()
    } else {
        format!("https://{raw}")
    };
    let url = Url::parse(&candidate).map_err(|_| DeployError::InvalidDeploymentUrl {
        deployment_id: deployment.id.clone(),
    })?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.port().is_some()
        || url.path() != "/"
    {
        return Err(DeployError::InvalidDeploymentUrl {
            deployment_id: deployment.id.clone(),
        });
    }
    // The generated deployment URL is a subdomain of Vercel's own domain. The
    // apex is never a deployment, and any other host is not trusted with an
    // endpoint credential even when its TLS certificate is valid.
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    if host == "vercel.app" || !host.ends_with(".vercel.app") {
        return Err(DeployError::InvalidDeploymentUrl {
            deployment_id: deployment.id.clone(),
        });
    }
    // Project names are sanitized into hostnames by the provider, so only
    // apply the prefix rule to plain DNS labels. `<project>.vercel.app` and
    // `<project>-<hash>-<team>.vercel.app` are the documented generated forms.
    if is_dns_label(project_name) {
        let name = project_name.to_ascii_lowercase();
        if host != format!("{name}.vercel.app") && !host.starts_with(&format!("{name}-")) {
            return Err(DeployError::ProjectMismatch {
                deployment_id: deployment.id.clone(),
            });
        }
    }
    Ok(url.origin().ascii_serialization())
}

fn is_dns_label(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 63
        && value.is_ascii()
        && !value.starts_with('-')
        && !value.ends_with('-')
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

async fn probe_until_healthy<H>(
    health: &mut H,
    request: &DeployRequest,
    deployment_id: &str,
    endpoint_url: &str,
    auth: &EndpointAuth,
) -> Result<(), DeployError>
where
    H: HealthProbe,
{
    let started = Instant::now();
    let deadline = started + request.readiness_timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(DeployError::HealthFailed {
                deployment_id: deployment_id.into(),
            });
        }
        let status = match tokio::time::timeout(remaining, health.probe(endpoint_url, auth)).await {
            Ok(Ok(status)) => status,
            Ok(Err(_)) | Err(_) => {
                return Err(DeployError::HealthFailed {
                    deployment_id: deployment_id.into(),
                });
            }
        };
        match status {
            204 => return Ok(()),
            301 | 302 | 303 | 307 | 308 => {
                return Err(DeployError::Protected {
                    deployment_id: deployment_id.into(),
                });
            }
            // Retry only transient server-side answers; every other status is
            // a terminal wrong answer to an authenticated health check.
            408 | 429 | 500..=599 => {}
            _ => {
                return Err(DeployError::Health {
                    deployment_id: deployment_id.into(),
                    status,
                });
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(DeployError::HealthFailed {
                deployment_id: deployment_id.into(),
            });
        }
        tokio::time::sleep(request.poll_interval.min(remaining)).await;
    }
}
