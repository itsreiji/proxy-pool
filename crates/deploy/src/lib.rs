//! Deployment orchestration: provider transport, template packaging and
//! local endpoint registration.
//!
//! Provider and endpoint credentials are distinct values. The provider access
//! token only authenticates to the provider API; the relay credential is only
//! sent to a deployment whose identity was verified first.

pub mod args;
pub mod cloudflare;
pub mod registration;
pub mod secret;
pub mod vercel;

mod error;

pub use args::{Args, run};
pub use error::DeployError;
pub use registration::{
    ALLOWED_ORIGINS_ENV, EndpointRegistration, RELAY_TOKEN_ENV, RegisteredEndpoint,
    register_endpoint,
};
pub use secret::Secret;
pub use vercel::api::VercelApi;
pub use vercel::transport::{Method, ProviderRequest, ProviderResponse, Transport};
pub use vercel::{
    DeployReport, DeployRequest, Deployment, DeploymentRequest, EnvTarget, EnvType, HealthProbe,
    Project, Provider, ReadyState, RelayHealthProbe, deploy_vercel,
};
