mod common;

use std::net::SocketAddr;

use base64::{Engine, engine::general_purpose::STANDARD};
use common::{start_proxy, start_upstream};
use proxy_pool_core::{auth::hash_password, config::ProxyConfig};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

const CHALLENGE: &str = "Basic realm=\"proxy-pool\"";

async fn start_auth_proxy(password: &str) -> (SocketAddr, JoinHandle<()>) {
    let cfg = ProxyConfig {
        username: "user".into(),
        password_hash: Some(hash_password(password).expect("hash the test password")),
        ..ProxyConfig::default()
    };
    start_proxy(cfg).await
}

fn basic(user: &str, password: &str) -> String {
    format!("Basic {}", STANDARD.encode(format!("{user}:{password}")))
}

async fn start_echo() -> (SocketAddr, JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("echo upstream binds");
    let addr = listener.local_addr().expect("echo upstream address");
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
    (addr, handle)
}

struct RawResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl RawResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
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

    async fn send(&mut self, request: &str) {
        self.stream
            .write_all(request.as_bytes())
            .await
            .expect("send request");
    }

    async fn response(&mut self) -> RawResponse {
        let header_end = loop {
            if let Some(pos) = find_subslice(&self.buf, b"\r\n\r\n") {
                break pos + 4;
            }
            self.read_more().await;
        };
        let head = String::from_utf8(self.buf[..header_end].to_vec()).expect("ascii headers");
        let mut lines = head.split("\r\n");
        let status = lines
            .next()
            .expect("status line")
            .split_whitespace()
            .nth(1)
            .expect("status code")
            .parse()
            .expect("numeric status code");
        let headers: Vec<(String, String)> = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.to_string(), value.trim().to_string()))
            .collect();
        let content_length = headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .map(|(_, value)| value.parse::<usize>().expect("numeric content-length"))
            .unwrap_or(0);
        while self.buf.len() < header_end + content_length {
            self.read_more().await;
        }
        let body = self.buf[header_end..header_end + content_length].to_vec();
        self.buf.drain(..header_end + content_length);
        RawResponse {
            status,
            headers,
            body,
        }
    }

    async fn read_exact(&mut self, out: &mut [u8]) {
        let from_buf = self.buf.len().min(out.len());
        out[..from_buf].copy_from_slice(&self.buf[..from_buf]);
        self.buf.drain(..from_buf);
        if from_buf < out.len() {
            self.stream
                .read_exact(&mut out[from_buf..])
                .await
                .expect("read tunnel bytes");
        }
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

async fn connect(proxy: SocketAddr, target: &str, authorization: Option<&str>) -> RawClient {
    let mut client = RawClient::connect(proxy).await;
    let auth = authorization
        .map(|value| format!("Proxy-Authorization: {value}\r\n"))
        .unwrap_or_default();
    client
        .send(&format!(
            "CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n{auth}\r\n"
        ))
        .await;
    client
}

async fn assert_echo(client: &mut RawClient) {
    client.send("ping").await;
    let mut echoed = [0u8; 4];
    client.read_exact(&mut echoed).await;
    assert_eq!(&echoed, b"ping");
}

#[tokio::test]
async fn connect_without_credentials_is_407_with_challenge() {
    let (proxy, _proxy_task) = start_auth_proxy("secret").await;
    let mut client = connect(proxy, "example.com:443", None).await;

    let response = client.response().await;

    assert_eq!(response.status, 407);
    assert_eq!(response.header("proxy-authenticate"), Some(CHALLENGE));
    assert!(response.body.is_empty());
}

#[tokio::test]
async fn wrong_password_is_407() {
    let (proxy, _proxy_task) = start_auth_proxy("secret").await;
    let header = basic("user", "wrong");
    let mut client = connect(proxy, "example.com:443", Some(&header)).await;

    let response = client.response().await;

    assert_eq!(response.status, 407);
    assert_eq!(response.header("proxy-authenticate"), Some(CHALLENGE));
}

#[tokio::test]
async fn correct_credentials_tunnel() {
    let (upstream, _upstream_task) = start_echo().await;
    let (proxy, _proxy_task) = start_auth_proxy("secret").await;
    let header = basic("user", "secret");
    let mut client = connect(proxy, &upstream.to_string(), Some(&header)).await;

    let response = client.response().await;
    assert_eq!(response.status, 200);

    assert_echo(&mut client).await;
}

#[tokio::test]
async fn absolute_form_without_credentials_is_407() {
    let (upstream, _upstream_task) = start_upstream().await;
    let (proxy, _proxy_task) = start_auth_proxy("secret").await;
    let mut client = RawClient::connect(proxy).await;

    client
        .send(&format!(
            "GET http://{upstream}/hello HTTP/1.1\r\nHost: {upstream}\r\n\r\n"
        ))
        .await;
    let response = client.response().await;

    assert_eq!(response.status, 407);
    assert_eq!(response.header("proxy-authenticate"), Some(CHALLENGE));
    assert!(response.body.is_empty());
}

#[tokio::test]
async fn password_with_colon_authenticates() {
    let (upstream, _upstream_task) = start_echo().await;
    let (proxy, _proxy_task) = start_auth_proxy("pa:ss").await;
    let header = basic("user", "pa:ss");
    let mut client = connect(proxy, &upstream.to_string(), Some(&header)).await;

    let response = client.response().await;
    assert_eq!(response.status, 200);

    assert_echo(&mut client).await;
}
