//! The Cloudflare deployment flow: upload the packaged Worker, resolve its
//! public endpoint, verify an authenticated health answer, and only then
//! register the endpoint locally.

use std::{path::Path, time::Duration};

use proxy_pool_core::{
    config::{Capability, EndpointAuth, EndpointKind},
    fetch::OriginPolicy,
};
use rand::{RngExt, distr::Alphanumeric};

use crate::{
    DeployError, EndpointRegistration, register_endpoint,
    registration::{CLOUDFLARE_NAME_PREFIX, default_endpoint_name, existing_endpoint},
    vercel::orchestrate::{DeployReport, HealthProbe, probe_until_healthy},
};

use super::{
    api::{CloudflareApi, endpoint_url},
    transport::Transport,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayKind {
    Tunnel,
    Fetch,
}

impl RelayKind {
    pub fn capability(self) -> Capability {
        match self {
            Self::Tunnel => Capability::Tunnel,
            Self::Fetch => Capability::Fetch,
        }
    }
}

pub struct CloudflareRequest {
    pub account_id: String,
    pub worker_name: String,
    pub kind: RelayKind,
    pub origins: Vec<String>,
    pub endpoint_name: Option<String>,
    /// The endpoint credential. Reused from an existing endpoint by the CLI.
    pub relay_token: String,
    pub readiness_timeout: Duration,
    pub poll_interval: Duration,
}

impl CloudflareRequest {
    /// A 64-character relay token, comparable in strength to a 32-byte secret.
    pub fn new_relay_token() -> String {
        rand::rng()
            .sample_iter(Alphanumeric)
            .take(64)
            .map(char::from)
            .collect()
    }

    pub(crate) fn validate(&self) -> Result<(), DeployError> {
        if !valid_account_id(&self.account_id) {
            return Err(DeployError::InvalidAccountId);
        }
        if !valid_worker_name(&self.worker_name) {
            return Err(DeployError::InvalidWorkerName);
        }
        match self.kind {
            RelayKind::Fetch => {
                if self.origins.is_empty() {
                    return Err(DeployError::InvalidOrigin);
                }
                OriginPolicy::new(&self.origins).map_err(|_| DeployError::InvalidOrigin)?;
            }
            RelayKind::Tunnel => {
                if !self.origins.is_empty() {
                    return Err(DeployError::InvalidOrigin);
                }
            }
        }
        if self.relay_token.len() < 32 {
            return Err(DeployError::InvalidRelayToken);
        }
        Ok(())
    }
}

impl std::fmt::Debug for CloudflareRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloudflareRequest")
            .field("account_id", &self.account_id)
            .field("worker_name", &self.worker_name)
            .field("kind", &self.kind)
            .field("origins", &self.origins)
            .field("endpoint_name", &self.endpoint_name)
            .field("relay_token", &"<redacted>")
            .field("readiness_timeout", &self.readiness_timeout)
            .field("poll_interval", &self.poll_interval)
            .finish()
    }
}
/// A Cloudflare account id: 32 hexadecimal characters.
fn valid_account_id(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}
/// A Worker name, which is also a DNS label: lowercase alphanumeric and `-`,
/// no edge dashes, at most 63 characters.
fn valid_worker_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 63
        && !value.starts_with('-')
        && !value.ends_with('-')
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

/// Provider operations used by the Cloudflare deployment flow.
///
/// The trait is injectable so tests record interactions without a provider.
#[allow(async_fn_in_trait)]
pub trait CloudflareProvider {
    async fn upload(
        &mut self,
        account_id: &str,
        worker_name: &str,
        kind: RelayKind,
        origins: &[String],
        relay_token: &str,
    ) -> Result<(), DeployError>;
    async fn enable_subdomain(
        &mut self,
        account_id: &str,
        worker_name: &str,
    ) -> Result<(), DeployError>;
    async fn resolve_subdomain(&mut self, account_id: &str) -> Result<String, DeployError>;
}

impl<T: Transport> CloudflareProvider for CloudflareApi<T> {
    async fn upload(
        &mut self,
        account_id: &str,
        worker_name: &str,
        kind: RelayKind,
        origins: &[String],
        relay_token: &str,
    ) -> Result<(), DeployError> {
        CloudflareApi::upload(self, account_id, worker_name, kind, origins, relay_token).await
    }

    async fn enable_subdomain(
        &mut self,
        account_id: &str,
        worker_name: &str,
    ) -> Result<(), DeployError> {
        CloudflareApi::enable_subdomain(self, account_id, worker_name).await
    }

    async fn resolve_subdomain(&mut self, account_id: &str) -> Result<String, DeployError> {
        CloudflareApi::resolve_subdomain(self, account_id).await
    }
}

/// Runs the deployment against injected provider and health implementations.
///
/// The remote mutation order is fixed: upload, best-effort subdomain enable,
/// subdomain resolution, bounded authenticated health wait. The endpoint is
/// registered locally only after a 204 from the resolved workers.dev host.
pub async fn deploy_cloudflare<A, H>(
    api: &mut A,
    health: &mut H,
    config_path: &Path,
    request: &CloudflareRequest,
) -> Result<DeployReport, DeployError>
where
    A: CloudflareProvider,
    H: HealthProbe,
{
    request.validate()?;

    // Read-only: an existing endpoint with this name keeps its id and token,
    // so a repeated run reuses the stored credential. A collision that cannot
    // be reused is rejected before any provider mutation or probe.
    let name = request
        .endpoint_name
        .clone()
        .unwrap_or_else(|| default_endpoint_name(CLOUDFLARE_NAME_PREFIX, &request.worker_name));
    let existing = existing_endpoint(config_path, &name, EndpointKind::Cloudflare)?;
    let relay_token = existing
        .and_then(|endpoint| endpoint.relay_token)
        .unwrap_or_else(|| request.relay_token.clone());

    api.upload(
        &request.account_id,
        &request.worker_name,
        request.kind,
        &request.origins,
        &relay_token,
    )
    .await?;

    // The subdomain route is only a convenience; the resolved endpoint below
    // is what the health check and the registration trust.
    let _ = api
        .enable_subdomain(&request.account_id, &request.worker_name)
        .await;

    let subdomain = api.resolve_subdomain(&request.account_id).await?;
    let endpoint_url = endpoint_url(&request.worker_name, &subdomain);
    let auth = EndpointAuth::Token {
        token: relay_token.clone(),
    };
    probe_until_healthy(
        health,
        &request.worker_name,
        &endpoint_url,
        &auth,
        request.readiness_timeout,
        request.poll_interval,
    )
    .await?;

    let registered = register_endpoint(
        config_path,
        &EndpointRegistration {
            kind: EndpointKind::Cloudflare,
            capability: request.kind.capability(),
            name_prefix: CLOUDFLARE_NAME_PREFIX,
            deployment: request.worker_name.clone(),
            endpoint_name: request.endpoint_name.clone(),
            endpoint_url: endpoint_url.clone(),
            relay_token,
            allowed_origins: request.origins.clone(),
        },
    )
    .map_err(|error| DeployError::RegistrationFailed {
        deployment_id: request.worker_name.clone(),
        reason: error.to_string(),
    })?;

    Ok(DeployReport {
        endpoint_id: registered.id,
        endpoint_name: registered.name,
        endpoint_url,
        capability: request.kind.capability(),
        updated: registered.updated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> CloudflareRequest {
        CloudflareRequest {
            account_id: "0123456789abcdef0123456789abcdef".into(),
            worker_name: "relay".into(),
            kind: RelayKind::Fetch,
            origins: vec!["https://api.example".into()],
            endpoint_name: None,
            relay_token: "relay-endpoint-credential-synthetic-0123456789".into(),
            readiness_timeout: Duration::from_millis(50),
            poll_interval: Duration::from_millis(5),
        }
    }

    #[test]
    fn account_ids_and_worker_names_are_validated() {
        assert!(request().validate().is_ok());
        for account_id in ["", "0123456789abcde", "xyz", "a/b", &"a".repeat(33)] {
            let mut request = request();
            request.account_id = account_id.into();
            assert!(
                matches!(request.validate(), Err(DeployError::InvalidAccountId)),
                "{account_id:?}"
            );
        }
        for worker_name in ["", "Relay", "relay_1", "-relay", "relay-", &"a".repeat(64)] {
            let mut request = request();
            request.worker_name = worker_name.into();
            assert!(
                matches!(request.validate(), Err(DeployError::InvalidWorkerName)),
                "{worker_name:?}"
            );
        }
    }

    #[test]
    fn tunnel_origins_must_be_empty_and_fetch_origins_valid() {
        let mut tunnel = request();
        tunnel.kind = RelayKind::Tunnel;
        tunnel.origins = Vec::new();
        assert!(tunnel.validate().is_ok());
        tunnel.origins = vec!["https://api.example".into()];
        assert!(matches!(tunnel.validate(), Err(DeployError::InvalidOrigin)));

        let mut invalid = request();
        invalid.origins = vec!["http://api.example".into()];
        assert!(matches!(
            invalid.validate(),
            Err(DeployError::InvalidOrigin)
        ));
    }

    #[test]
    fn a_short_relay_token_is_rejected() {
        let mut request = request();
        request.relay_token = "short".into();
        assert!(matches!(
            request.validate(),
            Err(DeployError::InvalidRelayToken)
        ));
    }

    #[test]
    fn debug_redacts_the_relay_token() {
        let request = request();
        let debug = format!("{request:?}");
        assert!(!debug.contains(&request.relay_token));
        assert!(debug.contains("redacted"));
    }
}
