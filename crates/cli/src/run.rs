//! The `run` command: the proxy listener and the web console under one
//! shutdown.

use std::{
    future::Future, io::ErrorKind, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration,
};

use proxy_pool_core::{config::Config, observability::LogBuffer};
use proxy_pool_proxy::{
    health::spawn_health_monitor,
    pool::{PoolRuntime, SharedRuntime},
    server::{Listener, ProxyServer},
};
use proxy_pool_server::{AppState, WebServer};
use tokio::{sync::watch, task::JoinHandle};

use crate::Error;

/// How long a server task may take to drain before it is aborted, matching the
/// proxy's own drain bound.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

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
pub async fn run(args: Args, logs: Arc<LogBuffer>) -> Result<(), Error> {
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

    let serving = serve_with_path(config, path, args.no_web, logs, shutdown_signal()).await?;
    tracing::info!(
        proxy = %serving.proxy,
        web = ?serving.web,
        "shutdown complete"
    );
    Ok(())
}

/// Resolves on Ctrl-C, or on SIGTERM on Unix (the signal systemd sends when
/// a unit stops), so both paths drain through the same shutdown.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = match signal(SignalKind::terminate()) {
            Ok(signal) => signal,
            Err(error) => {
                tracing::error!(%error, "failed to listen for SIGTERM");
                if let Err(error) = tokio::signal::ctrl_c().await {
                    tracing::error!(%error, "failed to listen for Ctrl-C");
                }
                return;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::error!(%error, "failed to listen for Ctrl-C");
        }
    }
}

/// Serves the proxy and, unless `no_web`, the web console until `shutdown`
/// resolves, then drains both and reports their addresses.
///
/// The web console persists config mutations (and a missing JWT secret) to
/// [`Config::default_path`]. A caller with a custom config path must use the
/// path-aware entry point instead: `run` does, with the path from `--config`.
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
    serve_with_path(config, path, no_web, Arc::new(LogBuffer::new()), shutdown).await
}

/// `serve` with the config file path the web console saves mutations to.
pub(crate) async fn serve_with_path(
    config: Config,
    config_path: PathBuf,
    no_web: bool,
    logs: Arc<LogBuffer>,
    shutdown: impl Future<Output = ()> + Send,
) -> Result<Serving, Error> {
    // One shared runtime: the proxy's pool routing and the web console read
    // the same health and counters.
    let shared = SharedRuntime::with_logs(&config, logs);
    let pools = PoolRuntime::from_config_with_runtime(&config, &shared);
    let proxy = ProxyServer::bind_with_shared(
        config.proxy.clone(),
        config.relay.clone(),
        pools.clone(),
        shared.clone(),
    )?;
    let proxy_addr = proxy.local_addr();
    let listeners = [
        (config.proxy.http, Listener::Http),
        (config.proxy.https, Listener::Https),
        (config.proxy.socks5, Listener::Socks5),
    ]
    .into_iter()
    .filter_map(|(enabled, listener)| enabled.then_some(listener.id()))
    .collect::<Vec<_>>()
    .join(",");
    tracing::info!(address = %proxy_addr, "proxy listening ({listeners})");

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let (web_addr, web_task, health_monitor) = if no_web {
        (None, None, None)
    } else {
        let state = AppState::from_config_with_runtime(config, config_path, &shared)?;
        // The proxy monitors endpoints only through a PoolRuntime. With no
        // pools the console would show every endpoint as `unknown` forever, so
        // the web server owns a monitor over all configured endpoints instead.
        // It follows the live config, so endpoints added, edited or removed
        // from the console are probed without a restart. It is joined below
        // with a bound, so a slow in-flight probe never delays the drain for
        // longer than DRAIN_TIMEOUT.
        let health_monitor = if pools.is_none() {
            let store = state.store();
            Some(spawn_health_monitor(
                move || store.snapshot().endpoints,
                Arc::clone(&shared.health),
                shutdown_rx.clone(),
            ))
        } else {
            None
        };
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
        (Some(addr), Some(task), health_monitor)
    };

    // The proxy observes the caller's future directly; once it resolves the
    // accept loop stops and the shutdown is relayed to the web server and the
    // health monitor, which drain while the proxy finishes its connections.
    proxy
        .serve(async move {
            shutdown.await;
            let _ = shutdown_tx.send(true);
        })
        .await?;

    // Both tasks are joined with the same bound, concurrently, so shutdown
    // never waits more than DRAIN_TIMEOUT beyond the proxy's own drain.
    let (web_result, ()) = tokio::join!(
        async {
            match web_task {
                Some(task) => drain_web(task, DRAIN_TIMEOUT).await,
                None => Ok(()),
            }
        },
        async {
            if let Some(monitor) = health_monitor {
                stop_monitor(monitor, DRAIN_TIMEOUT).await;
            }
        },
    );
    web_result?;

    Ok(Serving {
        proxy: proxy_addr,
        web: web_addr,
    })
}

/// Waits for the web server to stop, aborting it once `limit` expires.
async fn drain_web(task: JoinHandle<std::io::Result<()>>, limit: Duration) -> Result<(), Error> {
    let mut task = task;
    match tokio::time::timeout(limit, &mut task).await {
        Ok(joined) => {
            joined
                .map_err(|error| Error::Message(format!("web server task failed: {error}")))??;
            Ok(())
        }
        Err(_) => {
            tracing::warn!(?limit, "web server did not drain in time; aborting");
            task.abort();
            let _ = task.await;
            Ok(())
        }
    }
}

/// Waits for the health monitor to stop, aborting a probe that outlives
/// `limit` so a slow endpoint never holds shutdown open.
async fn stop_monitor(mut monitor: JoinHandle<()>, limit: Duration) {
    if tokio::time::timeout(limit, &mut monitor).await.is_err() {
        tracing::warn!(?limit, "health monitor did not stop in time; aborting");
        monitor.abort();
        let _ = monitor.await;
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::Write,
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };

    use tracing::instrument::WithSubscriber;
    use tracing_subscriber::prelude::*;

    use proxy_pool_core::{
        config::Config,
        observability::{LogBuffer, LogLevel},
    };

    use super::{drain_web, stop_monitor};

    struct LogWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for LogWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn serve_with_path_uses_the_cli_buffer_and_registers_before_startup_events() {
        for no_web in [true, false] {
            let dir = tempfile::tempdir().expect("a temp dir");
            let path = dir.path().join("config.toml");
            let mut config = Config::default();
            config.proxy.bind = ([127, 0, 0, 1], 0).into();
            config.web.bind = ([127, 0, 0, 1], 0).into();
            config.relay.token = ["proxy", "listening"].join(" ");
            let logs = Arc::new(LogBuffer::new());
            logs.push(LogLevel::Info, "test", "before startup");
            let subscriber = tracing_subscriber::registry()
                .with(crate::logging::BufferLayer::new(Arc::clone(&logs)));
            let subscriber = crate::logging::test_dispatch(subscriber);
            let captured = Arc::clone(&logs);
            let persisted = path.clone();
            let serving =
                super::serve_with_path(config, path, no_web, Arc::clone(&logs), async move {
                    let entries = captured.snapshot(None, 10);
                    assert!(
                        entries
                            .iter()
                            .any(|entry| entry.message.contains("[redacted] (http)")),
                        "the supplied buffer captures startup after initial registration"
                    );
                    assert!(
                        entries
                            .iter()
                            .any(|entry| entry.message == "before startup")
                    );
                    if !no_web {
                        let saved = Config::load(&persisted).expect("generated JWT persists");
                        let secret = saved.web.jwt_secret.expect("JWT generated during startup");
                        tracing::info!(note = %secret, "after web startup");
                        let entries = captured.snapshot(None, 1);
                        assert!(
                            entries[0].message.contains("note=[redacted]"),
                            "AppState registers its generated JWT into the CLI buffer"
                        );
                        assert!(
                            !captured.render_text(None).contains(&secret),
                            "no retrospective generated-secret leak"
                        );
                    }
                })
                .with_subscriber(subscriber)
                .await
                .expect("servers start and stop locally");
            assert!(serving.proxy.ip().is_loopback());
            assert_eq!(serving.web.is_none(), no_web);
            assert!(
                !logs
                    .render_text(None)
                    .contains(&["proxy", "listening"].join(" ")),
                "startup values were never stored raw"
            );
        }
    }

    #[tokio::test]
    async fn startup_log_names_only_the_enabled_protocols() {
        for (http, expected) in [
            (false, "proxy listening (socks5)"),
            (true, "proxy listening (http,socks5)"),
        ] {
            let bytes = Arc::new(Mutex::new(Vec::new()));
            let capture = Arc::clone(&bytes);
            let subscriber = tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_writer(move || LogWriter(Arc::clone(&capture)))
                .finish();
            let subscriber = crate::logging::test_dispatch(subscriber);
            let mut cfg = proxy_pool_core::config::Config::default();
            cfg.proxy.bind = ([127, 0, 0, 1], 0).into();
            cfg.proxy.http = http;
            cfg.proxy.socks5 = true;
            super::serve(cfg, true, std::future::ready(()))
                .with_subscriber(subscriber)
                .await
                .unwrap();
            let log = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
            assert!(
                log.contains(expected),
                "startup lists the enabled protocols"
            );
        }
    }

    #[tokio::test]
    async fn drain_web_aborts_a_server_that_does_not_finish() {
        let task = tokio::spawn(async {
            std::future::pending::<()>().await;
            Ok(())
        });
        let started = Instant::now();
        drain_web(task, Duration::from_millis(50))
            .await
            .expect("the bounded drain returns");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the drain bound is enforced"
        );
    }

    #[tokio::test]
    async fn drain_web_propagates_a_serving_error() {
        let task = tokio::spawn(async { Err::<(), _>(std::io::Error::other("boom")) });
        assert!(drain_web(task, Duration::from_secs(1)).await.is_err());
    }

    #[tokio::test]
    async fn stop_monitor_aborts_a_probe_that_outlives_the_bound() {
        let monitor = tokio::spawn(std::future::pending::<()>());
        let started = Instant::now();
        stop_monitor(monitor, Duration::from_millis(50)).await;
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the monitor bound is enforced"
        );
    }
}
