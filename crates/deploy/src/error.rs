use proxy_pool_core::error::Error as CoreError;

/// A deployment failure.
///
/// Messages name only identifiers and states. Provider response bodies, request
/// headers, endpoint URLs with userinfo and both credential kinds are never
/// included.
#[derive(Debug, thiserror::Error)]
pub enum DeployError {
    #[error("provider access denied")]
    AccessDenied,
    #[error("provider request failed")]
    Provider,
    #[error("provider returned an unexpected response")]
    ProviderResponse,
    #[error(
        "provider request outcome is unknown; it was not retried and nothing was registered locally"
    )]
    AmbiguousProvider,
    #[error("invalid project name")]
    InvalidProject,
    #[error("invalid Cloudflare account id")]
    InvalidAccountId,
    #[error("invalid Cloudflare worker name")]
    InvalidWorkerName,
    #[error("Cloudflare returned HTTP {status}{}", cf_codes(.codes))]
    CloudflareResponse { status: u16, codes: Vec<u64> },
    #[error("Cloudflare did not return a usable workers.dev subdomain")]
    CloudflareSubdomain,
    #[error("invalid endpoint name")]
    InvalidEndpointName,
    #[error("approved origins must be exact canonical HTTPS origins")]
    InvalidOrigin,
    #[error("the relay credential must be at least 32 characters")]
    InvalidRelayToken,
    #[error("no Vercel access token: set VERCEL_TOKEN or pipe one on stdin")]
    MissingProviderToken,
    #[error("no Cloudflare API token: set CLOUDFLARE_API_TOKEN or pipe one on stdin")]
    MissingCloudflareToken,
    #[error("deployment {deployment_id} ended in state {state}; nothing was registered locally")]
    DeploymentFailed {
        deployment_id: String,
        state: &'static str,
    },
    #[error(
        "deployment {deployment_id} did not become ready before the deadline; it may exist remotely and was not registered locally"
    )]
    ReadinessTimeout { deployment_id: String },
    #[error(
        "deployment {deployment_id} returned an invalid endpoint URL; no credential was sent and nothing was registered locally"
    )]
    InvalidDeploymentUrl { deployment_id: String },
    #[error(
        "deployment {deployment_id} does not belong to the expected project; no credential was sent and nothing was registered locally"
    )]
    ProjectMismatch { deployment_id: String },
    #[error(
        "deployment {deployment_id} is protected or redirected; no credential was forwarded and nothing was registered locally"
    )]
    Protected { deployment_id: String },
    #[error(
        "deployment {deployment_id} health check returned {status}; nothing was registered locally"
    )]
    Health { deployment_id: String, status: u16 },
    #[error("deployment {deployment_id} health check failed; nothing was registered locally")]
    HealthFailed { deployment_id: String },
    #[error(
        "endpoint '{name}' already exists with another provider or relay type; refusing to overwrite it"
    )]
    EndpointNameConflict { name: String },
    #[error(
        "endpoint '{name}' uses a credential form this command cannot safely reuse; refusing to overwrite it"
    )]
    EndpointCredentialConflict { name: String },
    #[error("cannot load local config: {reason}")]
    ConfigLoad { reason: String },
    #[error(
        "remote deployment {deployment_id} was verified but local registration failed: {reason}"
    )]
    RegistrationFailed {
        deployment_id: String,
        reason: String,
    },
    #[error(transparent)]
    Config(#[from] CoreError),
}

/// Cloudflare's numeric error codes, never its message text.
fn cf_codes(codes: &[u64]) -> String {
    if codes.is_empty() {
        return String::new();
    }
    let codes: Vec<String> = codes.iter().map(u64::to_string).collect();
    format!(" (error codes {})", codes.join(", "))
}
