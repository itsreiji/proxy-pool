//! `proxy-pool deploy vercel`: parse local intent, read the provider token from
//! a protected input, deploy the packaged fetch relay, verify it and register
//! one fetch-only endpoint locally.

pub mod api;
pub mod cli;
pub mod orchestrate;
pub mod template;
pub mod transport;

pub use api::{
    Deployment, DeploymentRequest, EnvTarget, EnvType, Project, Provider, ReadyState, VercelApi,
};
pub use cli::run;
pub use orchestrate::{DeployReport, DeployRequest, HealthProbe, RelayHealthProbe, deploy_vercel};
pub use transport::{Method, ProviderRequest, ProviderResponse, Transport};
