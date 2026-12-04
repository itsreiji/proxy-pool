use std::{convert::Infallible, future::Future, net::SocketAddr, sync::Arc, time::Duration};

use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Bytes, Incoming},
    header,
    server::conn::http1,
    service::service_fn,
};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::{TokioExecutor, TokioIo},
};
use proxy_pool_core::{
    auth::{constant_time_eq, parse_basic_auth, verify_password},
    config::{ProxyConfig, RelayConfig},
};
use tokio::{
    net::TcpListener,
    sync::{Semaphore, watch},
    task::JoinSet,
};

use crate::{health::spawn_health_monitor, http_forward, pool::PoolRuntime};

pub(crate) type ProxyBody = BoxBody<Bytes, hyper::Error>;

const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub(crate) struct ProxyState {
    pub(crate) cfg: ProxyConfig,
    pub(crate) relay: RelayConfig,
    pub(crate) client: Client<HttpConnector, Incoming>,
    pub(crate) semaphore: Arc<Semaphore>,
    pub(crate) shutdown: watch::Sender<bool>,
    pub(crate) pools: Option<Arc<PoolRuntime>>,
    /// The address of the client this request arrived from.
    pub(crate) peer: SocketAddr,
}

pub struct ProxyServer {
    listener: TcpListener,
    cfg: ProxyConfig,
    relay: RelayConfig,
    pools: Option<Arc<PoolRuntime>>,
    addr: SocketAddr,
}

impl ProxyServer {
    pub fn bind(cfg: ProxyConfig) -> std::io::Result<ProxyServer> {
        ProxyServer::bind_with_options(cfg, RelayConfig::default(), None)
    }

    pub fn bind_with_relay(cfg: ProxyConfig, relay: RelayConfig) -> std::io::Result<ProxyServer> {
        ProxyServer::bind_with_options(cfg, relay, None)
    }

    /// Binds the listener with the full routing configuration: the legacy
    /// relay and, when pools are configured, their runtime.
    pub fn bind_with_options(
        cfg: ProxyConfig,
        relay: RelayConfig,
        pools: Option<Arc<PoolRuntime>>,
    ) -> std::io::Result<ProxyServer> {
        let listener = std::net::TcpListener::bind(cfg.bind)?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let listener = TcpListener::from_std(listener)?;
        Ok(ProxyServer {
            listener,
            cfg,
            relay,
            pools,
            addr,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    pub async fn serve(self, shutdown: impl Future<Output = ()> + Send) -> std::io::Result<()> {
        let ProxyServer {
            listener,
            cfg,
            relay,
            pools,
            addr: _,
        } = self;
        let max_connections = cfg.max_connections;
        let (shutdown_tx, _) = watch::channel(false);
        if let Some(pools) = &pools {
            // Detached on purpose: it observes the same shutdown channel and
            // exits on its own, so a slow probe never delays the drain.
            spawn_health_monitor(
                Arc::clone(&pools.registry),
                Arc::clone(&pools.health),
                shutdown_tx.subscribe(),
            );
        }
        let client = Client::builder(TokioExecutor::new()).build_http();
        let semaphore = Arc::new(Semaphore::new(max_connections));

        tokio::pin!(shutdown);
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let (stream, peer) = accepted?;
                    if let Err(error) = stream.set_nodelay(true) {
                        tracing::debug!(%peer, %error, "failed to set TCP_NODELAY");
                    }
                    let state = ProxyState {
                        cfg: cfg.clone(),
                        relay: relay.clone(),
                        client: client.clone(),
                        semaphore: Arc::clone(&semaphore),
                        shutdown: shutdown_tx.clone(),
                        pools: pools.clone(),
                        peer,
                    };
                    connections.spawn(async move {
                        let _permit = match state.semaphore.clone().acquire_owned().await {
                            Ok(permit) => permit,
                            Err(_) => return,
                        };
                        let service = service_fn(move |req| {
                            let state = state.clone();
                            async move { Ok::<_, Infallible>(handle(req, state).await) }
                        });
                        let served = http1::Builder::new()
                            .keep_alive(true)
                            .serve_connection(TokioIo::new(stream), service)
                            .with_upgrades()
                            .await;
                        if let Err(error) = served {
                            tracing::debug!(%peer, %error, "connection error");
                        }
                    });
                }
                _ = &mut shutdown => break,
            }
        }

        let _ = shutdown_tx.send(true);
        let drain = async { while connections.join_next().await.is_some() {} };
        if tokio::time::timeout(DRAIN_TIMEOUT, drain).await.is_err() {
            connections.abort_all();
            while connections.join_next().await.is_some() {}
        }
        Ok(())
    }
}

async fn handle(req: Request<Incoming>, state: ProxyState) -> Response<ProxyBody> {
    if let Err(challenge) = authorize(&state.cfg, &req) {
        return challenge;
    }
    if req.method() == Method::CONNECT {
        return crate::connect::handle_connect(req, state).await;
    }
    if req.uri().scheme().is_some() {
        if let Some(unavailable) = crate::connect::fetch_unavailable(&state) {
            return unavailable;
        }
        return http_forward::handle(req, &state).await;
    }
    text_response(
        StatusCode::BAD_REQUEST,
        "absolute-form request required (configure this as an HTTP proxy)\n",
    )
}

fn authorize(cfg: &ProxyConfig, req: &Request<Incoming>) -> Result<(), Response<ProxyBody>> {
    let Some(hash) = cfg.password_hash.as_deref() else {
        return Ok(());
    };
    let authorized = req
        .headers()
        .get(header::PROXY_AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_basic_auth)
        .is_some_and(|credentials| {
            // Both checks always run so timing does not reveal which part failed.
            let user_ok = constant_time_eq(credentials.user.as_bytes(), cfg.username.as_bytes());
            let pass_ok = matches!(verify_password(hash, &credentials.password), Ok(true));
            user_ok & pass_ok
        });
    if authorized {
        return Ok(());
    }
    Err(Response::builder()
        .status(StatusCode::PROXY_AUTHENTICATION_REQUIRED)
        .header(header::PROXY_AUTHENTICATE, "Basic realm=\"proxy-pool\"")
        .body(full_body(Bytes::new()))
        .expect("static response is valid"))
}

pub(crate) fn text_response(status: StatusCode, body: &'static str) -> Response<ProxyBody> {
    Response::builder()
        .status(status)
        .body(full_body(body))
        .expect("static response is valid")
}

pub(crate) fn full_body(bytes: impl Into<Bytes>) -> ProxyBody {
    Full::new(bytes.into()).map_err(infallible).boxed()
}

fn infallible(never: Infallible) -> hyper::Error {
    match never {}
}
