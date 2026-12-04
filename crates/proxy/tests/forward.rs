mod common;

use std::net::SocketAddr;

use common::{start_proxy, start_upstream};
use proxy_pool_core::config::ProxyConfig;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

struct RawResponse {
    status: u16,
    body: Vec<u8>,
}

struct RawClient {
    stream: TcpStream,
    buf: Vec<u8>,
}

impl RawClient {
    async fn connect(addr: SocketAddr) -> Self {
        Self {
            stream: TcpStream::connect(addr)
                .await
                .expect("connect to the proxy"),
            buf: Vec::new(),
        }
    }

    async fn request(&mut self, request: &str) -> RawResponse {
        self.stream
            .write_all(request.as_bytes())
            .await
            .expect("send request");
        let header_end = loop {
            if let Some(pos) = find_subslice(&self.buf, b"\r\n\r\n") {
                break pos + 4;
            }
            self.read_more().await;
        };
        let head = std::str::from_utf8(&self.buf[..header_end]).expect("ascii headers");
        let mut lines = head.split("\r\n");
        let status = lines
            .next()
            .expect("status line")
            .split_whitespace()
            .nth(1)
            .expect("status code")
            .parse()
            .expect("numeric status code");
        let content_length = lines
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .map(|(_, value)| {
                value
                    .trim()
                    .parse::<usize>()
                    .expect("numeric content-length")
            })
            .unwrap_or(0);
        while self.buf.len() < header_end + content_length {
            self.read_more().await;
        }
        let body = self.buf[header_end..header_end + content_length].to_vec();
        self.buf.drain(..header_end + content_length);
        RawResponse { status, body }
    }

    async fn read_more(&mut self) {
        let mut chunk = [0u8; 4096];
        let n = self
            .stream
            .read(&mut chunk)
            .await
            .expect("read from the proxy");
        assert!(n > 0, "proxy closed the connection unexpectedly");
        self.buf.extend_from_slice(&chunk[..n]);
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[tokio::test]
async fn forwards_absolute_form_get() {
    let (upstream, _upstream_task) = start_upstream().await;
    let (proxy, _proxy_task) = start_proxy(ProxyConfig::default()).await;
    let mut client = RawClient::connect(proxy).await;

    let response = client
        .request(&format!(
            "GET http://{upstream}/hello HTTP/1.1\r\nHost: {upstream}\r\n\r\n"
        ))
        .await;

    assert_eq!(response.status, 200);
    assert_eq!(response.body.as_slice(), b"hello");
}

#[tokio::test]
async fn forwards_post_body() {
    let (upstream, _upstream_task) = start_upstream().await;
    let (proxy, _proxy_task) = start_proxy(ProxyConfig::default()).await;
    let mut client = RawClient::connect(proxy).await;

    let response = client
        .request(&format!(
            "POST http://{upstream}/echo HTTP/1.1\r\nHost: {upstream}\r\nContent-Length: 4\r\n\r\nping"
        ))
        .await;

    assert_eq!(response.status, 200);
    assert_eq!(response.body.as_slice(), b"ping");
}

#[tokio::test]
async fn unreachable_upstream_is_502() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a throwaway port");
    let closed = listener.local_addr().expect("throwaway address");
    drop(listener);

    let (proxy, _proxy_task) = start_proxy(ProxyConfig::default()).await;
    let mut client = RawClient::connect(proxy).await;

    let response = client
        .request(&format!(
            "GET http://{closed}/ HTTP/1.1\r\nHost: {closed}\r\n\r\n"
        ))
        .await;

    assert_eq!(response.status, 502);
}

#[tokio::test]
async fn origin_form_is_rejected() {
    let (proxy, _proxy_task) = start_proxy(ProxyConfig::default()).await;
    let mut client = RawClient::connect(proxy).await;

    let response = client
        .request("GET /hello HTTP/1.1\r\nHost: example.com\r\n\r\n")
        .await;

    assert_eq!(response.status, 400);
    assert_eq!(
        response.body.as_slice(),
        b"absolute-form request required (configure this as an HTTP proxy)\n"
    );
}

#[tokio::test]
async fn keep_alive_reuses_one_connection() {
    let (upstream, _upstream_task) = start_upstream().await;
    let (proxy, _proxy_task) = start_proxy(ProxyConfig::default()).await;
    let mut client = RawClient::connect(proxy).await;

    for _ in 0..2 {
        let response = client
            .request(&format!(
                "GET http://{upstream}/hello HTTP/1.1\r\nHost: {upstream}\r\n\r\n"
            ))
            .await;
        assert_eq!(response.status, 200);
        assert_eq!(response.body.as_slice(), b"hello");
    }
}

#[tokio::test]
async fn silent_upstream_is_504_after_connect_timeout() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("silent upstream binds");
    let upstream = listener.local_addr().expect("silent upstream address");
    let _silent = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("silent upstream accepts");
        // Hold the socket without ever writing a response.
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        drop(stream);
    });

    let cfg = ProxyConfig {
        connect_timeout_ms: 1000,
        ..ProxyConfig::default()
    };
    let (proxy, _proxy_task) = start_proxy(cfg).await;
    let mut client = RawClient::connect(proxy).await;

    let started = std::time::Instant::now();
    let response = client
        .request(&format!(
            "GET http://{upstream}/ HTTP/1.1\r\nHost: {upstream}\r\n\r\n"
        ))
        .await;

    assert_eq!(response.status, 504);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(3),
        "504 should arrive shortly after the 1s connect timeout, took {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn hop_by_hop_headers_are_stripped() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("header-echo upstream binds");
    let upstream = listener.local_addr().expect("header-echo upstream address");
    let _echo = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("header-echo accepts");
        let mut head = Vec::new();
        let mut chunk = [0u8; 1024];
        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut chunk).await.expect("read request head");
            assert!(n > 0, "client closed before the request head was complete");
            head.extend_from_slice(&chunk[..n]);
        }
        let head = String::from_utf8(head).expect("ascii request head");
        let names: Vec<String> = head
            .split("\r\n")
            .skip(1)
            .filter_map(|line| line.split_once(':'))
            .map(|(name, _)| name.trim().to_ascii_lowercase())
            .collect();
        let body = names.join("\n");
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream
            .write_all(response.as_bytes())
            .await
            .expect("write header-echo response");
    });

    let (proxy, _proxy_task) = start_proxy(ProxyConfig::default()).await;
    let mut client = RawClient::connect(proxy).await;

    let response = client
        .request(&format!(
            "GET http://{upstream}/ HTTP/1.1\r\nHost: {upstream}\r\n\
             Connection: X-Foo\r\nX-Foo: bar\r\nKeep-Alive: timeout=5\r\n\
             Proxy-Connection: keep-alive\r\nProxy-Authorization: Basic dTpw\r\n\
             TE: trailers\r\nTrailer: X-Trailer\r\nUpgrade: websocket\r\nX-Kept: yes\r\n\r\n"
        ))
        .await;

    assert_eq!(response.status, 200);
    let body = String::from_utf8(response.body).expect("ascii header names");
    let mut names: Vec<&str> = body.lines().collect();
    names.sort_unstable();
    assert_eq!(names, ["host", "x-kept"]);
}
