use std::{convert::Infallible, net::SocketAddr};

use http_body_util::{BodyExt, Full};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Bytes, Incoming},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use proxy_pool_core::config::ProxyConfig;
use proxy_pool_proxy::server::ProxyServer;
use tokio::{sync::oneshot, task::JoinHandle};

pub async fn start_proxy(mut cfg: ProxyConfig) -> (SocketAddr, JoinHandle<()>) {
    cfg.bind = SocketAddr::from(([127, 0, 0, 1], 0));
    let server = ProxyServer::bind(cfg).expect("proxy should bind an ephemeral port");
    let addr = server.local_addr();
    let handle = tokio::spawn(async move {
        server
            .serve(std::future::pending())
            .await
            .expect("proxy should serve until the test ends");
    });
    (addr, handle)
}

/// Like `start_proxy`, but the returned sender triggers a graceful shutdown.
#[allow(dead_code)]
pub async fn start_proxy_with_shutdown(
    mut cfg: ProxyConfig,
) -> (SocketAddr, oneshot::Sender<()>, JoinHandle<()>) {
    cfg.bind = SocketAddr::from(([127, 0, 0, 1], 0));
    let server = ProxyServer::bind(cfg).expect("proxy should bind an ephemeral port");
    let addr = server.local_addr();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let handle = tokio::spawn(async move {
        server
            .serve(async move {
                let _ = shutdown_rx.await;
            })
            .await
            .expect("proxy should shut down cleanly");
    });
    (addr, shutdown_tx, handle)
}

/// Starts an HTTP upstream. Only some integration test binaries use it, so the
/// dead-code lint is silenced for binaries that do not.
#[allow(dead_code)]
pub async fn start_upstream() -> (SocketAddr, JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("upstream should bind an ephemeral port");
    let addr = listener
        .local_addr()
        .expect("bound listener has an address");
    let handle = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.expect("upstream accept");
            tokio::spawn(async move {
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service_fn(upstream))
                    .await;
            });
        }
    });
    (addr, handle)
}

#[allow(dead_code)]
async fn upstream(req: Request<Incoming>) -> Result<Response<Full<Bytes>>, Infallible> {
    let response = match (req.method(), req.uri().path()) {
        (&Method::GET, "/hello") => Response::new(Full::new(Bytes::from_static(b"hello"))),
        (&Method::POST, "/echo") => {
            let body = req
                .into_body()
                .collect()
                .await
                .expect("upstream request body")
                .to_bytes();
            Response::new(Full::new(body))
        }
        _ => Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Full::new(Bytes::from_static(b"not found")))
            .expect("static response is valid"),
    };
    Ok(response)
}
