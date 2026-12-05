use std::{io::ErrorKind, net::SocketAddr, path::PathBuf};

use proxy_pool_core::config::Config;
use proxy_pool_proxy::{
    pool::{PoolRuntime, SharedRuntime},
    server::ProxyServer,
};

use crate::Error;

#[derive(clap::Args)]
pub struct Args {
    /// Config file path
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
    /// Override the proxy bind address
    #[arg(long, value_name = "ADDR")]
    bind: Option<SocketAddr>,
}

#[tokio::main]
pub async fn run(args: Args) -> Result<(), Error> {
    let path = crate::resolve_config_path(args.config)?;
    let mut config = Config::load(&path).map_err(|error| match error {
        proxy_pool_core::error::Error::Io(io) if io.kind() == ErrorKind::NotFound => {
            Error::Message(format!(
                "cannot read {}: {io}; run `proxy-pool init` first",
                path.display()
            ))
        }
        other => Error::Core(other),
    })?;
    if let Some(bind) = args.bind {
        config.proxy.bind = bind;
    }
    config.validate()?;

    let shared = SharedRuntime::from_config(&config);
    let pools = PoolRuntime::from_config_with_runtime(&config, &shared);
    let server = ProxyServer::bind_with_options(config.proxy.clone(), config.relay.clone(), pools)?;
    tracing::info!("proxy listening on {} (http)", server.local_addr());
    server
        .serve(async {
            if let Err(error) = tokio::signal::ctrl_c().await {
                tracing::error!(%error, "failed to listen for Ctrl-C");
            }
        })
        .await?;
    tracing::info!("shutdown complete");
    Ok(())
}
