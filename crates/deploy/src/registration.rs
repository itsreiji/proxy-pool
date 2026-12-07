//! Local endpoint registration after a deployment has been verified.
//!
//! Registration never creates a pool or a binding. It reuses the endpoint with
//! the derived name so repeated deployments keep one stable endpoint id.

use std::path::Path;

use proxy_pool_core::{
    config::{Capability, Config, EndpointAuth, EndpointConfig, EndpointKind},
    pool::Registry,
};

use crate::DeployError;

/// Environment variable holding the endpoint credential.
pub const RELAY_TOKEN_ENV: &str = "MAGPIE_RELAY_TOKEN";
/// Environment variable holding the approved origins (a JSON array).
pub const ALLOWED_ORIGINS_ENV: &str = "MAGPIE_RELAY_ALLOWED_ORIGINS";

/// Endpoint name prefix for deployments on Vercel.
pub const VERCEL_NAME_PREFIX: &str = "vercel-";
/// Endpoint name prefix for deployments on Cloudflare.
pub const CLOUDFLARE_NAME_PREFIX: &str = "cloudflare-";

pub struct EndpointRegistration {
    pub kind: EndpointKind,
    pub capability: Capability,
    /// Prefix of the derived endpoint name; the deployment identity follows.
    pub name_prefix: &'static str,
    /// The provider-side identity: a Vercel project or a Cloudflare worker.
    pub deployment: String,
    pub endpoint_name: Option<String>,
    pub endpoint_url: String,
    pub relay_token: String,
    pub allowed_origins: Vec<String>,
}

#[derive(Debug)]
pub struct RegisteredEndpoint {
    pub id: String,
    pub name: String,
    pub updated: bool,
}

/// An endpoint the deployment can reuse: same name and provider kind.
pub(crate) struct ExistingEndpoint {
    pub relay_token: Option<String>,
}

/// Looks up an endpoint by name before any provider mutation.
///
/// A same-named endpoint of another kind, or one whose credential cannot be
/// safely reused, is rejected instead of overwritten.
pub(crate) fn existing_endpoint(
    config_path: &Path,
    name: &str,
    kind: EndpointKind,
) -> Result<Option<ExistingEndpoint>, DeployError> {
    let config = Config::load(config_path).map_err(|error| DeployError::ConfigLoad {
        reason: format!("{}: {error}", config_path.display()),
    })?;
    let Some(endpoint) = config
        .endpoints
        .iter()
        .find(|endpoint| endpoint.name.eq_ignore_ascii_case(name))
    else {
        return Ok(None);
    };
    if endpoint.kind != kind {
        return Err(DeployError::EndpointNameConflict { name: name.into() });
    }
    match &endpoint.auth {
        EndpointAuth::Token { token } if !token.is_empty() => Ok(Some(ExistingEndpoint {
            relay_token: Some(token.clone()),
        })),
        _ => Err(DeployError::EndpointCredentialConflict { name: name.into() }),
    }
}

/// `<prefix><deployment>`, the stable identity used to update on repeat runs.
pub fn default_endpoint_name(prefix: &str, deployment: &str) -> String {
    format!("{prefix}{deployment}")
}

pub fn register_endpoint(
    config_path: &Path,
    registration: &EndpointRegistration,
) -> Result<RegisteredEndpoint, DeployError> {
    let mut config = Config::load(config_path)?;
    let name = registration.endpoint_name.clone().unwrap_or_else(|| {
        default_endpoint_name(registration.name_prefix, &registration.deployment)
    });
    if name.trim().is_empty() {
        return Err(DeployError::InvalidEndpointName);
    }

    let existing = config
        .endpoints
        .iter()
        .position(|endpoint| endpoint.name.eq_ignore_ascii_case(&name));
    let (id, updated) = match existing {
        Some(index) => {
            let endpoint = &mut config.endpoints[index];
            if endpoint.kind != registration.kind {
                return Err(DeployError::EndpointNameConflict { name: name.clone() });
            }
            endpoint.name = name.clone();
            endpoint.endpoint = registration.endpoint_url.clone();
            endpoint.capabilities = vec![registration.capability];
            endpoint.auth = EndpointAuth::Token {
                token: registration.relay_token.clone(),
            };
            endpoint.allowed_origins = registration.allowed_origins.clone();
            (endpoint.id.clone(), true)
        }
        None => {
            let id = Registry::new_endpoint_id();
            config.endpoints.push(EndpointConfig {
                id: id.clone(),
                name: name.clone(),
                kind: registration.kind,
                endpoint: registration.endpoint_url.clone(),
                capabilities: vec![registration.capability],
                auth: EndpointAuth::Token {
                    token: registration.relay_token.clone(),
                },
                allowed_origins: registration.allowed_origins.clone(),
                ..EndpointConfig::default()
            });
            (id, false)
        }
    };

    config.validate()?;
    config.save(config_path)?;
    Ok(RegisteredEndpoint { id, name, updated })
}
