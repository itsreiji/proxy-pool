//! `proxy-pool deploy cf`: parse local intent, read the provider token from a
//! protected input, deploy the packaged relay Worker, verify it and register
//! one endpoint locally.
//!
//! The provider token is never a command-line value: it comes from
//! `CLOUDFLARE_API_TOKEN` or, with `--token-stdin`, from stdin.

use std::{io::Read, path::PathBuf, time::Duration};

use proxy_pool_core::config::Config;

use crate::{
    DeployError, Secret,
    cloudflare::{
        CloudflareApi,
        orchestrate::{CloudflareRequest, RelayKind, deploy_cloudflare},
        transport::HttpsTransport,
    },
    vercel::orchestrate::RelayHealthProbe,
};

/// How long one provider request may take.
const PROVIDER_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the deployment and its health check may take to become ready.
const READINESS_TIMEOUT: Duration = Duration::from_secs(120);
const POLL_INTERVAL: Duration = Duration::from_secs(2);
const HEALTH_TIMEOUT: Duration = Duration::from_secs(10);

/// The environment variable holding the Cloudflare API token.
const TOKEN_ENV: &str = "CLOUDFLARE_API_TOKEN";

#[derive(clap::Args)]
pub struct Args {
    /// Config file path
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
    /// Cloudflare account id
    #[arg(long, value_name = "ID")]
    account: String,
    /// Worker script name (default endpoint name: cloudflare-<worker>)
    #[arg(long, value_name = "NAME")]
    worker: String,
    /// Relay kind
    #[arg(long, value_enum, default_value = "tunnel")]
    kind: Kind,
    /// Approved upstream origin; repeat for each exact HTTPS origin (required
    /// for fetch, rejected for tunnel)
    #[arg(long = "origin", value_name = "HTTPS_ORIGIN")]
    origin: Vec<String>,
    /// Local endpoint name
    #[arg(long, value_name = "NAME")]
    endpoint_name: Option<String>,
    /// Read the Cloudflare API token from stdin instead of CLOUDFLARE_API_TOKEN
    #[arg(long)]
    token_stdin: bool,
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum Kind {
    Tunnel,
    Fetch,
}

impl From<Kind> for RelayKind {
    fn from(kind: Kind) -> Self {
        match kind {
            Kind::Tunnel => Self::Tunnel,
            Kind::Fetch => Self::Fetch,
        }
    }
}

impl Args {
    /// The provider request for this invocation, validated before any
    /// credential is read. A fresh relay token is supplied; the deployment
    /// flow reuses an existing endpoint's stored credential when one matches.
    fn request(&self) -> Result<CloudflareRequest, DeployError> {
        let request = CloudflareRequest {
            account_id: self.account.clone(),
            worker_name: self.worker.clone(),
            kind: self.kind.into(),
            origins: self.origin.clone(),
            endpoint_name: self.endpoint_name.clone(),
            relay_token: CloudflareRequest::new_relay_token(),
            readiness_timeout: READINESS_TIMEOUT,
            poll_interval: POLL_INTERVAL,
        };
        // The origin policy accepts an empty list, but a fetch relay without
        // any approved origin cannot serve a request; the kind decides.
        if request.kind == RelayKind::Fetch && request.origins.is_empty() {
            return Err(DeployError::InvalidOrigin);
        }
        request.validate()?;
        Ok(request)
    }
}

pub fn run(args: Args) -> Result<(), DeployError> {
    let config_path = match &args.config {
        Some(path) => path.clone(),
        None => Config::default_path()?,
    };
    // Validate local intent before asking for a credential.
    let request = args.request()?;

    let token = provider_token(args.token_stdin)?;
    let mut api = CloudflareApi::new(HttpsTransport::new(PROVIDER_TIMEOUT), token);
    let mut health = RelayHealthProbe {
        timeout: HEALTH_TIMEOUT,
    };
    let report = block_on(deploy_cloudflare(
        &mut api,
        &mut health,
        &config_path,
        &request,
    ))?;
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
            .map_err(|_| DeployError::MissingCloudflareToken)?;
        buffer
    } else {
        std::env::var(TOKEN_ENV).map_err(|_| DeployError::MissingCloudflareToken)?
    };
    let value = value.trim();
    if value.is_empty() {
        return Err(DeployError::MissingCloudflareToken);
    }
    Ok(Secret::new(value.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    const ACCOUNT: &str = "0123456789abcdef0123456789abcdef";

    #[derive(clap::Parser)]
    struct Command {
        #[command(flatten)]
        args: Args,
    }

    fn parse(extra: &[&str]) -> Result<Args, clap::Error> {
        let mut argv = vec!["deploy-cf", "--account", ACCOUNT, "--worker", "relay"];
        argv.extend_from_slice(extra);
        Command::try_parse_from(argv).map(|command| command.args)
    }

    #[test]
    fn kind_defaults_to_tunnel_and_origins_are_optional_at_parse_time() {
        let args = parse(&[]).expect("valid arguments");
        assert!(matches!(args.kind, Kind::Tunnel));
        assert!(args.origin.is_empty());
        assert!(args.endpoint_name.is_none());
        assert!(!args.token_stdin);
        assert!(args.config.is_none());
    }

    #[test]
    fn flags_map_to_the_request() {
        let args = parse(&[
            "--kind",
            "fetch",
            "--origin",
            "https://api.example",
            "--origin",
            "https://other.example",
            "--endpoint-name",
            "edge",
            "--config",
            "/tmp/config.toml",
        ])
        .expect("valid arguments");
        let request = args.request().expect("valid intent");
        assert_eq!(request.account_id, ACCOUNT);
        assert_eq!(request.worker_name, "relay");
        assert_eq!(request.kind, RelayKind::Fetch);
        assert_eq!(
            request.origins,
            ["https://api.example", "https://other.example"]
        );
        assert_eq!(request.endpoint_name.as_deref(), Some("edge"));
        assert_eq!(request.relay_token.len(), 64);
        assert_eq!(request.readiness_timeout, READINESS_TIMEOUT);
        assert_eq!(request.poll_interval, POLL_INTERVAL);
        assert_eq!(
            args.config.as_deref(),
            Some(std::path::Path::new("/tmp/config.toml"))
        );
    }

    #[test]
    fn an_unknown_kind_is_rejected() {
        assert!(parse(&["--kind", "socket"]).is_err());
    }

    #[test]
    fn a_tunnel_rejects_origins() {
        let args = parse(&["--origin", "https://api.example"]).expect("parses");
        assert!(matches!(args.request(), Err(DeployError::InvalidOrigin)));
    }

    #[test]
    fn a_fetch_requires_at_least_one_origin() {
        let args = parse(&["--kind", "fetch"]).expect("parses");
        assert!(matches!(args.request(), Err(DeployError::InvalidOrigin)));
    }

    #[test]
    fn a_fetch_accepts_only_exact_canonical_https_origins() {
        for origin in [
            "http://api.example",
            "https://api.example/path",
            "https://api.example:443",
            "https://user@api.example",
        ] {
            let args = parse(&["--kind", "fetch", "--origin", origin]).expect("parses");
            assert!(
                matches!(args.request(), Err(DeployError::InvalidOrigin)),
                "{origin} must be rejected"
            );
        }
    }

    #[test]
    fn an_invalid_account_id_or_worker_name_is_rejected_locally() {
        let command = Command::try_parse_from([
            "deploy-cf",
            "--account",
            "not-an-account",
            "--worker",
            "relay",
        ])
        .expect("parses");
        assert!(matches!(
            command.args.request(),
            Err(DeployError::InvalidAccountId)
        ));

        let command =
            Command::try_parse_from(["deploy-cf", "--account", ACCOUNT, "--worker", "Relay_1"])
                .expect("parses");
        assert!(matches!(
            command.args.request(),
            Err(DeployError::InvalidWorkerName)
        ));
    }

    #[test]
    fn a_missing_provider_token_names_the_environment_variable() {
        // Only the message is under test: the environment is read elsewhere.
        let message = DeployError::MissingCloudflareToken.to_string();
        assert!(message.contains(TOKEN_ENV), "{message}");
    }
}
