//! Local endpoint registration after a deployment has been verified.
//!
//! Registration never creates a pool or a binding. It reuses the endpoint with
//! the derived name so repeated deployments keep one stable endpoint id.

use std::path::Path;

use proxy_pool_core::{
    config::{Capability, Config, EndpointAuth, EndpointConfig, EndpointKind},
    pool::Registry,
};

use crate::deploy::DeployError;

/// Environment variable holding the endpoint credential.
pub const RELAY_TOKEN_ENV: &str = "MAGPIE_RELAY_TOKEN";
/// Environment variable holding the approved origins (a JSON array).
pub const ALLOWED_ORIGINS_ENV: &str = "MAGPIE_RELAY_ALLOWED_ORIGINS";

pub struct EndpointRegistration {
    pub project: String,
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

/// `vercel-<project>`, the stable identity used to update on repeat runs.
pub fn default_endpoint_name(project: &str) -> String {
    format!("vercel-{project}")
}

pub fn register_endpoint(
    config_path: &Path,
    registration: &EndpointRegistration,
) -> Result<RegisteredEndpoint, DeployError> {
    let mut config = Config::load(config_path)?;
    let name = registration
        .endpoint_name
        .clone()
        .unwrap_or_else(|| default_endpoint_name(&registration.project));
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
            if endpoint.kind != EndpointKind::Vercel {
                return Err(DeployError::EndpointNameConflict { name: name.clone() });
            }
            endpoint.name = name.clone();
            endpoint.endpoint = registration.endpoint_url.clone();
            endpoint.capabilities = vec![Capability::Fetch];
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
                kind: EndpointKind::Vercel,
                endpoint: registration.endpoint_url.clone(),
                capabilities: vec![Capability::Fetch],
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
