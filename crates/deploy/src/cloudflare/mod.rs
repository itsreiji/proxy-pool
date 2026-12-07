//! `proxy-pool deploy cf`: deploy a Cloudflare relay Worker, verify it and
//! register one endpoint locally.
//!
//! The provider token authenticates only to `api.cloudflare.com`; the relay
//! credential reaches the Worker as a binding and is sent to its public
//! endpoint only after the resolved host has answered an authenticated health
//! check.

pub mod api;
pub mod cli;
pub mod orchestrate;
pub mod template;
pub mod transport;

pub use api::CloudflareApi;
pub use orchestrate::{CloudflareProvider, CloudflareRequest, RelayKind, deploy_cloudflare};
pub use transport::{HttpsTransport, Method, ProviderRequest, ProviderResponse, Transport};
