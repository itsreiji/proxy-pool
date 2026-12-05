//! The `run` command: the proxy listener and the web console under one
//! shutdown.

use std::{future::Future, io::ErrorKind, net::SocketAddr, path::PathBuf, sync::Arc};

use proxy_pool_core::{config::Config, pool::Registry};
use proxy_pool_proxy::{
    health::spawn_health_monitor,
    pool::{PoolRuntime, SharedRuntime},
    server::ProxyServer,
};
use proxy_pool_server::{AppState, WebServer};
use tokio::sync::watch;

use crate::Error;

#[derive(clap::Args)]
pub struct Args {
    /// Config file path
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
    /// Override the proxy bind address
    #[arg(long, value_name = "ADDR")]
    bind: Option<SocketAddr>,
    /// Do not start the web console
    #[arg(long)]
    no_web: bool,
}

/// The addresses the servers bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Serving {
    pub proxy: SocketAddr,
    pub web: Option<SocketAddr>,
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

    let serving = serve_with_path(config, path, args.no_web, async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::error!(%error, "failed to listen for Ctrl-C");
        }
    })
    .await?;
    tracing::info!(
        proxy = %serving.proxy,
        web = ?serving.web,
        "shutdown complete"
    );
    Ok(())
}

/// Serves the proxy and, unless `no_web`, the web console until `shutdown`
/// resolves, then drains both and reports their addresses.
///
/// The console persists through the default config path, like `run` without
/// `--config`; `run` passes an explicit path through the path-aware variant.
pub async fn serve(
    config: Config,
    no_web: bool,
    shutdown: impl Future<Output = ()> + Send,
) -> Result<Serving, Error> {
    let path = if no_web {
        PathBuf::new()
    } else {
        Config::default_path()?
    };
    serve_with_path(config, path, no_web, shutdown).await
}

/// `serve` with the config file path the web console saves mutations to.
pub(crate) async fn serve_with_path(
    config: Config,
    config_path: PathBuf,
    no_web: bool,
    shutdown: impl Future<Output = ()> + Send,
) -> Result<Serving, Error> {
    // One shared runtime: the proxy's pool routing and the web console read
    // the same health and counters.
    let shared = SharedRuntime::from_config(&config);
    let pools = PoolRuntime::from_config_with_runtime(&config, &shared);
    let proxy =
        ProxyServer::bind_with_options(config.proxy.clone(), config.relay.clone(), pools.clone())?;
    let proxy_addr = proxy.local_addr();
    tracing::info!(address = %proxy_addr, "proxy listening (http)");

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // The proxy monitors endpoints only through a PoolRuntime. With no pools
    // the console would show every endpoint as `unknown` forever, so the web
    // server owns a monitor over all configured endpoints instead. It is
    // detached like the proxy's: it observes the shutdown channel and exits on
    // its own, so a slow probe never delays the drain.
    if !no_web && pools.is_none() {
        spawn_health_monitor(
            Arc::new(Registry::from_config(&config)),
            Arc::clone(&shared.health),
            shutdown_rx.clone(),
        );
    }

    let (web_addr, web_task) = if no_web {
        (None, None)
    } else {
        let state = AppState::from_config_with_runtime(config, config_path, &shared)?;
        let web = WebServer::bind(state)?;
        let addr = web.local_addr();
        tracing::info!(address = %addr, "web console listening");
        let mut web_shutdown = shutdown_rx.clone();
        let task = tokio::spawn(async move {
            web.serve(async move {
                if *web_shutdown.borrow() {
                    return;
                }
                let _ = web_shutdown.changed().await;
            })
            .await
        });
        (Some(addr), Some(task))
    };

    // Both servers observe this one future; the proxy drains before the
    // shutdown is relayed to the web server and the health monitor.
    proxy
        .serve(async move {
            shutdown.await;
            let _ = shutdown_tx.send(true);
        })
        .await?;

    if let Some(task) = web_task {
        task.await
            .map_err(|error| Error::Message(format!("web server task failed: {error}")))??;
    }

    Ok(Serving {
        proxy: proxy_addr,
        web: web_addr,
    })
}
