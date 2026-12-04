mod common;

use std::{net::SocketAddr, time::Duration};

use common::{start_proxy, start_proxy_with_shutdown};
use proxy_pool_core::config::ProxyConfig;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::JoinHandle,
};

async fn start_echo(bind: &str) -> std::io::Result<(SocketAddr, JoinHandle<()>)> {
    let listener = TcpListener::bind(bind).await?;
    let addr = listener.local_addr()?;
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                loop {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            if stream.write_all(&buf[..n]).await.is_err() {
                                return;
                            }
                        }
                    }
                }
            });
        }
    });
    Ok((addr, handle))
}

async fn start_eof_signal_echo() -> (SocketAddr, oneshot::Receiver<()>, JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("echo upstream binds");
    let addr = listener.local_addr().expect("echo upstream address");
    let (eof_tx, eof_rx) = oneshot::channel();
    let handle = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("echo upstream accept");
        let mut buf = [0u8; 4096];
        loop {
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if stream.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            }
        }
        let _ = eof_tx.send(());
    });
    (addr, eof_rx, handle)
}

async fn connect_tunnel(proxy: SocketAddr, target: &str) -> TcpStream {
    let mut client = TcpStream::connect(proxy).await.expect("connect to proxy");
    client
        .write_all(format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n").as_bytes())
        .await
        .expect("send CONNECT");
    let status = read_status(&mut client).await;
    assert_eq!(status, 200, "CONNECT should be accepted");
    client
}

async fn read_status(stream: &mut TcpStream) -> u16 {
    let mut head = Vec::new();
    loop {
        if let Some(pos) = head.windows(4).position(|w| w == b"\r\n\r\n") {
            head.truncate(pos);
            break;
        }
        let mut chunk = [0u8; 1024];
        let n = stream.read(&mut chunk).await.expect("read response head");
        assert!(n > 0, "proxy closed before sending a response head");
        head.extend_from_slice(&chunk[..n]);
    }
    let head = String::from_utf8(head).expect("ascii response head");
    head.split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status code")
}

#[tokio::test]
async fn tunnels_bytes_both_ways() {
    let (upstream, _upstream_task) = start_echo("127.0.0.1:0").await.expect("echo binds");
    let (proxy, _proxy_task) = start_proxy(ProxyConfig::default()).await;
    let mut tunnel = connect_tunnel(proxy, &upstream.to_string()).await;

    tunnel
        .write_all(b"ping")
        .await
        .expect("send through tunnel");
    let mut echoed = [0u8; 4];
    tunnel
        .read_exact(&mut echoed)
        .await
        .expect("read from tunnel");
    assert_eq!(&echoed, b"ping");
}

#[tokio::test]
async fn refused_upstream_is_502() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a throwaway port");
    let closed = listener.local_addr().expect("throwaway address");
    drop(listener);

    let (proxy, _proxy_task) = start_proxy(ProxyConfig::default()).await;
    let mut client = TcpStream::connect(proxy).await.expect("connect to proxy");
    client
        .write_all(format!("CONNECT {closed} HTTP/1.1\r\nHost: {closed}\r\n\r\n").as_bytes())
        .await
        .expect("send CONNECT");

    assert_eq!(read_status(&mut client).await, 502);
}

#[tokio::test]
async fn malformed_authority_is_400() {
    let (proxy, _proxy_task) = start_proxy(ProxyConfig::default()).await;
    let mut client = TcpStream::connect(proxy).await.expect("connect to proxy");
    client
        .write_all(b"CONNECT noport HTTP/1.1\r\nHost: noport\r\n\r\n")
        .await
        .expect("send CONNECT");

    assert_eq!(read_status(&mut client).await, 400);
}

#[tokio::test]
async fn ipv6_literal_target_works() {
    let Ok((upstream, _upstream_task)) = start_echo("[::1]:0").await else {
        println!("skipping ipv6_literal_target_works: IPv6 loopback is unavailable");
        return;
    };
    let (proxy, _proxy_task) = start_proxy(ProxyConfig::default()).await;
    let mut tunnel = connect_tunnel(proxy, &format!("[::1]:{}", upstream.port())).await;

    tunnel
        .write_all(b"ping")
        .await
        .expect("send through tunnel");
    let mut echoed = [0u8; 4];
    tunnel
        .read_exact(&mut echoed)
        .await
        .expect("read from tunnel");
    assert_eq!(&echoed, b"ping");
}

#[tokio::test]
async fn client_disconnect_closes_upstream() {
    let (upstream, eof, _upstream_task) = start_eof_signal_echo().await;
    let (proxy, _proxy_task) = start_proxy(ProxyConfig::default()).await;
    let tunnel = connect_tunnel(proxy, &upstream.to_string()).await;

    drop(tunnel);

    tokio::time::timeout(Duration::from_secs(2), eof)
        .await
        .expect("upstream should see EOF within 2s after the client disconnects")
        .expect("EOF signal");
}

#[tokio::test]
async fn shutdown_closes_an_active_tunnel_and_drains() {
    let (upstream, _upstream_task) = start_echo("127.0.0.1:0").await.expect("echo binds");
    let (proxy, shutdown, serve) = start_proxy_with_shutdown(ProxyConfig::default()).await;
    let mut tunnel = connect_tunnel(proxy, &upstream.to_string()).await;
    tunnel
        .write_all(b"ping")
        .await
        .expect("send through tunnel");
    let mut echoed = [0u8; 4];
    tunnel
        .read_exact(&mut echoed)
        .await
        .expect("read from tunnel");
    assert_eq!(&echoed, b"ping");

    shutdown.send(()).expect("shutdown receiver is alive");

    // The client side must observe the tunnel closing, not hang until the drain timeout.
    let mut buf = [0u8; 1];
    let closed = tokio::time::timeout(Duration::from_secs(2), tunnel.read(&mut buf))
        .await
        .expect("client socket should close within 2s of shutdown")
        .expect("read returns EOF, not an error");
    assert_eq!(closed, 0, "expected EOF on the client socket");

    tokio::time::timeout(Duration::from_secs(5), serve)
        .await
        .expect("serve should finish within the 5s drain timeout")
        .expect("serve task should not panic");
}
