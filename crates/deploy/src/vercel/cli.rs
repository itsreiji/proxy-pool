//! CLI parsing and ephemeral provider-token input.
//!
//! The provider token is never a command-line value: it comes from
//! `VERCEL_TOKEN` or, with `--token-stdin`, from stdin.

use std::{io::Read, path::PathBuf, time::Duration};

use proxy_pool_core::config::Config;

use crate::{
    DeployError, Secret, VercelApi,
    vercel::{
        orchestrate::{DeployRequest, RelayHealthProbe, deploy_vercel},
        transport::HttpsTransport,
    },
};

/// How long one provider request may take.
const PROVIDER_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the deployment and its health check may take to become ready.
const READINESS_TIMEOUT: Duration = Duration::from_secs(120);
const POLL_INTERVAL: Duration = Duration::from_secs(2);
const HEALTH_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(clap::Args)]
pub struct Args {
    /// Config file path
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
    /// Vercel project name (created only when the lookup confirms it is absent)
    #[arg(long, value_name = "NAME")]
    project: String,
    /// Approved upstream origin; repeat for each exact HTTPS origin
    #[arg(long = "origin", value_name = "HTTPS_ORIGIN", required = true)]
    origin: Vec<String>,
    /// Local endpoint name (default: vercel-<project>)
    #[arg(long, value_name = "NAME")]
    endpoint_name: Option<String>,
    /// Read the Vercel access token from stdin instead of VERCEL_TOKEN
    #[arg(long)]
    token_stdin: bool,
}

pub fn run(args: Args) -> Result<(), DeployError> {
    let config_path = match args.config {
        Some(path) => path,
        None => Config::default_path()?,
    };
    let request = DeployRequest {
        project: args.project,
        origins: args.origin,
        endpoint_name: args.endpoint_name,
        relay_token: DeployRequest::new_relay_token(),
        readiness_timeout: READINESS_TIMEOUT,
        poll_interval: POLL_INTERVAL,
    };
    // Validate local intent before asking for a credential.
    request.validate()?;

    let token = provider_token(args.token_stdin)?;
    let mut api = VercelApi::new(
        HttpsTransport::new(crate::vercel::transport::API_HOST, PROVIDER_TIMEOUT),
        token,
    );
    let mut health = RelayHealthProbe {
        timeout: HEALTH_TIMEOUT,
    };
    let report = block_on(deploy_vercel(&mut api, &mut health, &config_path, &request))?;
    println!("{report}");
    Ok(())
}

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a Tokio runtime can be built")
        .block_on(future)
}

fn provider_token(from_stdin: bool) -> Result<Secret, DeployError> {
    let value = if from_stdin {
        let mut buffer = String::new();
        std::io::stdin()
            .read_to_string(&mut buffer)
            .map_err(|_| DeployError::MissingProviderToken)?;
        buffer
    } else {
        std::env::var("VERCEL_TOKEN").map_err(|_| DeployError::MissingProviderToken)?
    };
    let value = value.trim();
    if value.is_empty() {
        return Err(DeployError::MissingProviderToken);
    }
    Ok(Secret::new(value.into()))
}
