mod common;

use std::{io, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use base64::{Engine, engine::general_purpose::STANDARD};
use common::{start_proxy, start_proxy_with_shutdown, start_upstream};
use proxy_pool_core::config::{BindingConfig, Config, PoolConfig, ProxyConfig};
use proxy_pool_proxy::{
    pool::{PoolRuntime, SharedRuntime},
    server::ProxyServer,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_rustls::TlsConnector;

const WAIT: Duration = Duration::from_secs(2);
const CERT: &[u8] = include_bytes!("../../transport/tests/fixtures/relay-test-cert.der");
const KEY: &[u8] = include_bytes!("../../transport/tests/fixtures/relay-test-key.der");
const ROOT: &[u8] = include_bytes!("../../transport/tests/fixtures/relay-test-root.der");

struct TestPem {
    _dir: tempfile::TempDir,
    cert: PathBuf,
    key: PathBuf,
}

impl TestPem {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let cert = dir.path().join("cert.pem");
        let key = dir.path().join("key.pem");
        std::fs::write(&cert, encode_pem("CERTIFICATE", CERT)).unwrap();
        std::fs::write(&key, encode_pem("PRIVATE KEY", KEY)).unwrap();
        Self {
            _dir: dir,
            cert,
            key,
        }
    }

    fn config(&self) -> ProxyConfig {
        ProxyConfig {
            bind: ([127, 0, 0, 1], 0).into(),
            https: true,
            tls_cert: Some(self.cert.clone()),
            tls_key: Some(self.key.clone()),
            ..ProxyConfig::default()
        }
    }
}

fn encode_pem(label: &str, der: &[u8]) -> String {
    format!(
        "-----BEGIN {label}-----\n{}\n-----END {label}-----\n",
        STANDARD.encode(der)
    )
}

fn tls_client() -> TlsConnector {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(rustls::pki_types::CertificateDer::from(ROOT.to_vec()))
        .unwrap();
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    #[allow(deprecated)]
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    TlsConnector::from(Arc::new(config))
}

async fn tls_connect(addr: SocketAddr) -> tokio_rustls::client::TlsStream<TcpStream> {
    timeout(
        WAIT,
        tls_client().connect(
            rustls::pki_types::ServerName::try_from("127.0.0.1").unwrap(),
            TcpStream::connect(addr).await.unwrap(),
        ),
    )
    .await
    .expect("TLS negotiation deadline")
    .expect("TLS client connects")
}

async fn over(mut stream: impl AsyncRead + AsyncWrite + Unpin, target: SocketAddr) -> String {
    timeout(WAIT, async {
        stream.write_all(format!(
            "GET http://{target}/hello HTTP/1.1\r\nHost: {target}\r\nConnection: close\r\n\r\n"
        ).as_bytes()).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response
    })
    .await
    .expect("HTTP response deadline")
}

async fn assert_closed(stream: &mut TcpStream) {
    let mut byte = [0];
    let read = timeout(WAIT, stream.read(&mut byte))
        .await
        .expect("socket closes promptly");
    match read {
        Ok(0) => {}
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
            ) => {}
        _ => panic!("expected close without protocol bytes"),
    }
}

#[tokio::test]
async fn the_first_byte_selects_socks5_on_a_shared_bind() {
    let (addr, task) = start_proxy(ProxyConfig {
        socks5: true,
        ..ProxyConfig::default()
    })
    .await;
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(&[5, 1, 0]).await.unwrap();
    let mut reply = [0; 2];
    timeout(WAIT, stream.read_exact(&mut reply))
        .await
        .expect("SOCKS5 response deadline")
        .unwrap();
    assert_eq!(reply, [5, 0]);
    task.abort();
}

#[tokio::test]
async fn a_plain_http_request_still_parses_when_socks5_shares_the_bind() {
    let (target, upstream) = start_upstream().await;
    let (addr, task) = start_proxy(ProxyConfig {
        socks5: true,
        ..ProxyConfig::default()
    })
    .await;
    let response = over(TcpStream::connect(addr).await.unwrap(), target).await;
    assert!(response.starts_with("HTTP/1.1 200"));
    assert!(response.ends_with("hello"));
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn http_and_tls_share_one_bind_without_consuming_the_first_byte_or_offering_alpn() {
    let pem = TestPem::new();
    let (target, upstream) = start_upstream().await;
    let (addr, task) = start_proxy(pem.config()).await;
    let tls = tls_connect(addr).await;
    assert!(tls.get_ref().1.alpn_protocol().is_none());
    let response = over(tls, target).await;
    assert!(response.starts_with("HTTP/1.1 200"));
    assert!(response.ends_with("hello"));
    let response = over(TcpStream::connect(addr).await.unwrap(), target).await;
    assert!(response.starts_with("HTTP/1.1 200"));
    assert!(response.ends_with("hello"));
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn disabled_tls_and_socks_never_fall_through_to_enabled_http() {
    let (addr, task) = start_proxy(ProxyConfig::default()).await;
    for first in [0x16, 0x05] {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(&[first, 1, 0]).await.unwrap();
        assert_closed(&mut stream).await;
    }
    task.abort();
}

#[tokio::test]
async fn disabled_http_is_closed_while_https_and_socks_are_enabled() {
    let pem = TestPem::new();
    let (addr, task) = start_proxy(ProxyConfig {
        http: false,
        socks5: true,
        ..pem.config()
    })
    .await;
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    assert_closed(&mut stream).await;
    let mut socks = TcpStream::connect(addr).await.unwrap();
    socks.write_all(&[5, 1, 0]).await.unwrap();
    let mut reply = [0; 2];
    timeout(WAIT, socks.read_exact(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply, [5, 0]);
    let (target, upstream) = start_upstream().await;
    let response = over(tls_connect(addr).await, target).await;
    assert!(response.starts_with("HTTP/1.1 200"));
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn silent_and_incomplete_tls_clients_do_not_block_other_accepts_or_shutdown() {
    let pem = TestPem::new();
    let cfg = ProxyConfig {
        max_connections: 3,
        ..pem.config()
    };
    let (addr, stop, task) = start_proxy_with_shutdown(cfg).await;
    let mut silent = TcpStream::connect(addr).await.unwrap();
    let mut incomplete_tls = TcpStream::connect(addr).await.unwrap();
    incomplete_tls.write_all(&[0x16]).await.unwrap();
    let (target, upstream) = start_upstream().await;
    let response = over(tls_connect(addr).await, target).await;
    assert!(response.ends_with("hello"));
    stop.send(()).unwrap();
    timeout(WAIT, task)
        .await
        .expect("negotiating clients cannot delay shutdown")
        .unwrap();
    assert_closed(&mut silent).await;
    assert_closed(&mut incomplete_tls).await;
    upstream.abort();
}

#[tokio::test]
async fn negotiation_timeouts_release_the_connection_slot_for_the_next_client() {
    let pem = TestPem::new();
    let (target, upstream) = start_upstream().await;
    for prefix in [None, Some(0x16)] {
        let cfg = ProxyConfig {
            max_connections: 1,
            connect_timeout_ms: 200,
            ..pem.config()
        };
        let (addr, task) = start_proxy(cfg).await;
        let mut negotiating = TcpStream::connect(addr).await.unwrap();
        if let Some(byte) = prefix {
            negotiating.write_all(&[byte]).await.unwrap();
        }
        let mut waiting = TcpStream::connect(addr).await.unwrap();
        waiting
            .write_all(
                format!(
                    "GET http://{target}/hello HTTP/1.1\r\nHost: {target}\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        // Accepts are FIFO, so the first client owns the only permit while it
        // negotiates. Race its close against the second client's first response
        // byte: service before the close would mean the permit was released
        // before negotiation ended.
        let mut closed_byte = [0];
        let mut served_byte = [0];
        timeout(WAIT, async {
            tokio::select! {
                biased;
                closed = negotiating.read(&mut closed_byte) => match closed {
                    Ok(0) => {}
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                        ) => {}
                    other => panic!("expected close without protocol bytes: {other:?}"),
                },
                served = waiting.read(&mut served_byte) => {
                    panic!("second client was served before the negotiating client released its permit: {served:?}");
                }
            }
        })
        .await
        .expect("negotiation deadline releases the connection slot");
        let mut response = String::new();
        timeout(WAIT, waiting.read_to_string(&mut response))
            .await
            .unwrap()
            .unwrap();
        assert!(response.starts_with("HTTP/1.1 200"));
        assert!(response.ends_with("hello"));
        task.abort();
    }
    upstream.abort();
}

#[tokio::test]
async fn tls_material_is_loaded_once_before_accepting() {
    let pem = TestPem::new();
    let (target, upstream) = start_upstream().await;
    let (addr, task) = start_proxy(pem.config()).await;
    // A completed handshake proves startup loaded both files.
    let response = over(tls_connect(addr).await, target).await;
    assert!(response.ends_with("hello"));
    std::fs::remove_file(&pem.cert).unwrap();
    std::fs::remove_file(&pem.key).unwrap();
    let response = over(tls_connect(addr).await, target).await;
    assert!(response.ends_with("hello"));
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn https_binding_is_used_for_the_tls_proxy_instead_of_the_http_binding() {
    let pem = TestPem::new();
    let (target, upstream) = start_upstream().await;
    let cfg = Config {
        proxy: pem.config(),
        pools: vec![PoolConfig {
            id: "pool_a".into(),
            ..PoolConfig::default()
        }],
        bindings: vec![BindingConfig {
            client: "https".into(),
            pool_ids: vec![],
            allow_legacy_fallback: true,
        }],
        ..Config::default()
    };
    let pools = PoolRuntime::from_config(&cfg).unwrap();
    let shared = pools.shared.clone();
    let server = ProxyServer::bind_with_shared(cfg.proxy, cfg.relay, Some(pools), shared).unwrap();
    let addr = server.local_addr();
    let task = tokio::spawn(server.serve(std::future::pending()));
    let response = over(TcpStream::connect(addr).await.unwrap(), target).await;
    assert!(response.starts_with("HTTP/1.1 502"));
    let response = over(tls_connect(addr).await, target).await;
    assert!(response.starts_with("HTTP/1.1 200"));
    assert!(response.ends_with("hello"));
    task.abort();
    upstream.abort();
}

#[tokio::test]
async fn tls_connect_upgrades_release_listener_permits_and_close_on_shutdown() {
    let pem = TestPem::new();
    let echo = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let target = echo.local_addr().unwrap();
    let echo_task = tokio::spawn(async move {
        let (mut stream, _) = echo.accept().await.unwrap();
        let (mut read, mut write) = stream.split();
        let _ = tokio::io::copy(&mut read, &mut write).await;
    });
    let cfg = ProxyConfig {
        max_connections: 1,
        ..pem.config()
    };
    let shared = SharedRuntime::from_config(&Config {
        proxy: cfg.clone(),
        ..Config::default()
    });
    let server =
        ProxyServer::bind_with_shared(cfg, Default::default(), None, shared.clone()).unwrap();
    let addr = server.local_addr();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(server.serve(async {
        let _ = stopped.await;
    }));
    let mut tls = tls_connect(addr).await;
    tls.write_all(format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut head = Vec::new();
    timeout(WAIT, async {
        while !head.ends_with(b"\r\n\r\n") {
            head.push(tls.read_u8().await.unwrap());
            assert!(head.len() <= 8192);
        }
    })
    .await
    .unwrap();
    assert!(head.starts_with(b"HTTP/1.1 200"));
    tls.write_all(b"ping").await.unwrap();
    let mut reply = [0; 4];
    timeout(WAIT, tls.read_exact(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&reply, b"ping");
    let rows = shared.connections.snapshot();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].listener, "https");
    assert_eq!(rows[0].state, "active");
    assert_eq!(rows[0].target, target.to_string());
    assert_eq!((rows[0].up_bytes, rows[0].down_bytes), (4, 4));
    assert_eq!(shared.overall.snapshot().upload_bytes, 0);
    let (http_target, upstream) = start_upstream().await;
    let response = over(tls_connect(addr).await, http_target).await;
    assert!(
        response.ends_with("hello"),
        "upgraded tunnel no longer owns the listener permit"
    );
    stop.send(()).unwrap();
    let mut byte = [0];
    let closed = timeout(WAIT, tls.read(&mut byte)).await.unwrap();
    assert!(matches!(closed, Ok(0)) || closed.is_err());
    timeout(WAIT, task).await.unwrap().unwrap().unwrap();
    timeout(WAIT, echo_task).await.unwrap().unwrap();
    timeout(WAIT, async {
        while !shared.connections.snapshot().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(shared.overall.snapshot().upload_bytes, 4);
    assert_eq!(shared.overall.snapshot().download_bytes, 9);
    assert_eq!(shared.direct.snapshot(), shared.overall.snapshot());
    upstream.abort();
}

async fn startup_error(cfg: ProxyConfig) -> io::Error {
    let server = ProxyServer::bind(cfg).unwrap();
    timeout(WAIT, server.serve(std::future::pending()))
        .await
        .expect("TLS setup must fail before accepting a client")
        .expect_err("invalid TLS configuration must fail startup")
}

#[tokio::test]
async fn tls_setup_errors_name_paths_without_file_contents() {
    let cases = [
        "missing cert",
        "missing key",
        "empty cert",
        "malformed cert",
        "invalid cert",
        "empty key",
        "malformed key",
        "invalid key",
        "mismatched key",
    ];
    for case in cases {
        let pem = TestPem::new();
        let cfg = pem.config();
        let path = if case.ends_with("cert") {
            &pem.cert
        } else {
            &pem.key
        };
        match case {
            "missing cert" | "missing key" => std::fs::remove_file(path).unwrap(),
            "empty cert" | "empty key" => std::fs::write(path, []).unwrap(),
            "malformed cert" => std::fs::write(
                path,
                "-----BEGIN CERTIFICATE-----\nnot-base64!\n-----END CERTIFICATE-----\n",
            )
            .unwrap(),
            "invalid cert" => {
                std::fs::write(path, encode_pem("CERTIFICATE", b"not a certificate")).unwrap()
            }
            "malformed key" => std::fs::write(
                path,
                format!(
                    "-----BEGIN {0}-----\nnot-base64!\n-----END {0}-----\n",
                    "PRIVATE KEY"
                ),
            )
            .unwrap(),
            "invalid key" => {
                std::fs::write(path, encode_pem("PRIVATE KEY", b"not a private key")).unwrap()
            }
            "mismatched key" => {
                #[allow(deprecated)]
                let supported = rustls::crypto::ring::sign::any_supported_type(
                    &rustls::pki_types::PrivateKeyDer::Pkcs8(
                        rustls::pki_types::PrivatePkcs8KeyDer::from(KEY.to_vec()),
                    ),
                );
                assert!(
                    supported.is_ok(),
                    "the mismatched fixture is still a valid key"
                );
                // Pair the valid leaf key with the test CA's different public key.
                std::fs::write(&pem.cert, encode_pem("CERTIFICATE", ROOT)).unwrap();
            }
            _ => unreachable!(),
        }
        let error = startup_error(cfg).await;
        let expected_kind = if case.starts_with("missing") {
            io::ErrorKind::NotFound
        } else {
            io::ErrorKind::InvalidData
        };
        assert_eq!(error.kind(), expected_kind, "{case}");
        let message = error.to_string();
        assert!(
            message.contains(path.to_str().unwrap()),
            "{case}: path is present"
        );
        assert!(
            !message.contains("not-base64")
                && !message.contains("not a private key")
                && !message.contains("BEGIN"),
            "{case}: content is absent"
        );
        let debug = format!("{error:?}");
        assert!(
            !debug.contains("not-base64")
                && !debug.contains("not a private key")
                && !debug.contains("BEGIN"),
            "{case}: debug content is absent"
        );
    }
}

#[tokio::test]
async fn absent_tls_paths_are_safe_errors_and_disabled_tls_never_loads_files() {
    for (cert, key) in [
        (None, None),
        (Some(PathBuf::from("unused-cert.pem")), None),
        (None, Some(PathBuf::from("unused-key.pem"))),
    ] {
        let error = startup_error(ProxyConfig {
            bind: ([127, 0, 0, 1], 0).into(),
            https: true,
            tls_cert: cert,
            tls_key: key,
            ..ProxyConfig::default()
        })
        .await;
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
    let (target, upstream) = start_upstream().await;
    let (addr, task) = start_proxy(ProxyConfig {
        tls_cert: Some("unused-cert.pem".into()),
        tls_key: Some("unused-key.pem".into()),
        ..ProxyConfig::default()
    })
    .await;
    let response = over(TcpStream::connect(addr).await.unwrap(), target).await;
    assert!(response.ends_with("hello"));
    task.abort();
    upstream.abort();
}
