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
