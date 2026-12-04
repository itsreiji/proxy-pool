use std::{
    convert::Infallible,
    error::Error as StdError,
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use bytes::Bytes;
use futures_util::stream;
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::{
    body::{Body, Frame, Incoming},
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use proxy_pool_core::{
    config::{Capability, EndpointAuth, EndpointConfig},
    fetch::{FetchTarget, OriginPolicy},
};
use proxy_pool_transport::{
    Error,
    fetch::{FetchClient, FetchRequest, RelayFailure, SendError},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::{Mutex, mpsc, oneshot},
    task::JoinHandle,
    time::timeout,
};
use tokio_rustls::{TlsAcceptor, rustls};

const CERT: &[u8] = include_bytes!("fixtures/relay-test-cert.der");
const KEY: &[u8] = include_bytes!("fixtures/relay-test-key.der");
const ROOT: &[u8] = include_bytes!("fixtures/relay-test-root.der");

/// Upper bound for tests that must not hang, never a deadline under test.
const WAIT: Duration = Duration::from_secs(5);

fn endpoint(url: String) -> EndpointConfig {
    EndpointConfig {
        id: "fixture".into(),
        endpoint: url,
        capabilities: vec![Capability::Fetch],
        auth: EndpointAuth::Token {
            token: "synthetic-token".into(),
        },
        allowed_origins: vec!["https://api.example".into()],
        timeout_ms: 2_000,
        ..EndpointConfig::default()
    }
}

fn target() -> FetchTarget {
    FetchTarget::from_wire(&["https://api.example"], &["/v1?q=a%20b&q=2"]).unwrap()
}

fn roots() -> rustls::RootCertStore {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(rustls::pki_types::CertificateDer::from(ROOT.to_vec()))
        .unwrap();
    roots
}

fn client(endpoint: &EndpointConfig, timeout: Duration) -> FetchClient {
    FetchClient::with_root_store(endpoint, timeout, roots()).unwrap()
}

fn client_with_roots(
    endpoint: &EndpointConfig,
    timeout: Duration,
    roots: rustls::RootCertStore,
) -> FetchClient {
    FetchClient::with_root_store(endpoint, timeout, roots).unwrap()
}

type ResponseBody = UnsyncBoxBody<Bytes, Box<dyn StdError + Send + Sync>>;

fn boxed<B>(body: B) -> ResponseBody
where
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: Into<Box<dyn StdError + Send + Sync>>,
{
    body.map_err(Into::into).boxed_unsync()
}

fn server_tls() -> rustls::ServerConfig {
    let cert = rustls::pki_types::CertificateDer::from(CERT.to_vec());
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(rustls::pki_types::PrivatePkcs8KeyDer::from(
        KEY.to_vec(),
    ));
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    #[allow(deprecated)]
    rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .unwrap()
}

/// One-request HTTPS server returning `handler`'s response.
async fn server<F, Fut>(handler: F) -> (String, JoinHandle<()>)
where
    F: FnOnce(Request<Incoming>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Response<ResponseBody>> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(server_tls()));
    let handler = Arc::new(Mutex::new(Some(handler)));
    let task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let stream = match acceptor.accept(stream).await {
            Ok(stream) => stream,
            Err(_) => return,
        };
        let handler = handler.clone();
        let service = service_fn(move |request| {
            let handler = handler.clone();
            async move {
                let handler = handler
                    .lock()
                    .await
                    .take()
                    .expect("test server handles one request");
                Ok::<_, Infallible>(handler(request).await)
            }
        });
        let _ = hyper::server::conn::http1::Builder::new()
            .serve_connection(TokioIo::new(stream), service)
            .await;
    });
    (format!("https://127.0.0.1:{}/base", addr.port()), task)
}

/// Raw HTTPS server used to observe connection release. It reads one request
/// head, applies `reply`, then reports whether the peer closed the connection.
struct RawServer {
    url: String,
    head_seen: oneshot::Receiver<()>,
    task: JoinHandle<bool>,
}

enum RawReply {
    /// Keep the connection open until the peer closes it.
    Hold,
    /// Drop the connection immediately after the request head.
    Close,
    /// Write a canned response, then wait for the peer to close.
    Response(Vec<u8>),
}

async fn raw_server(reply: RawReply) -> RawServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(server_tls()));
    let (head_seen_tx, head_seen) = oneshot::channel();
    let task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = match acceptor.accept(stream).await {
            Ok(stream) => stream,
            Err(_) => return false,
        };
        let mut head = Vec::new();
        let mut chunk = [0u8; 1024];
        while !head.windows(4).any(|window| window == b"\r\n\r\n") {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => return false,
                Ok(read) => head.extend_from_slice(&chunk[..read]),
            }
        }
        let _ = head_seen_tx.send(());
        match reply {
            RawReply::Hold => {}
            RawReply::Close => return true,
            RawReply::Response(response) => {
                if stream.write_all(&response).await.is_err() {
                    return false;
                }
                let _ = stream.flush().await;
            }
        }
        loop {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => return true,
                Ok(_) => {}
            }
        }
    });
    RawServer {
        url: format!("https://127.0.0.1:{}/base", addr.port()),
        head_seen,
        task,
    }
}

/// A body that fails the test if anything polls it before dispatch.
struct UnpolledBody;

impl Body for UnpolledBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        panic!("request body must not be polled before dispatch");
    }
}

/// Freezes time, then moves it past `span` so deadline timers fire.
async fn expire(span: Duration) {
    tokio::time::pause();
    tokio::time::advance(span).await;
    tokio::task::yield_now().await;
}

fn send_error<T>(result: Result<T, SendError>) -> SendError {
    match result {
        Ok(_) => panic!("request unexpectedly succeeded"),
        Err(error) => error,
    }
}

#[tokio::test]
async fn invalid_requests_are_rejected_before_dispatch_without_polling_body() {
    let mut upgrade = HeaderMap::new();
    upgrade.insert("upgrade", HeaderValue::from_static("websocket"));
    let cases = [
        (
            endpoint("http://127.0.0.1:8787".into()),
            Method::GET,
            target(),
            HeaderMap::new(),
        ),
        (
            endpoint("https://127.0.0.1:1".into()),
            Method::GET,
            FetchTarget::from_wire(&["https://api.example.other.example"], &["/"]).unwrap(),
            HeaderMap::new(),
        ),
        (
            endpoint("https://127.0.0.1:1".into()),
            Method::CONNECT,
            target(),
            HeaderMap::new(),
        ),
        (
            endpoint("https://127.0.0.1:1".into()),
            Method::GET,
            target(),
            upgrade,
        ),
    ];
    for (endpoint, method, target, headers) in cases {
        let client = client(&endpoint, WAIT);
        let error = send_error(
            client
                .send(FetchRequest::new(method, target, headers, UnpolledBody))
                .await,
        );
        assert!(
            matches!(error, SendError::PreDispatch(_)),
            "unexpected error: {error:?}"
        );
    }
}

#[test]
fn transport_uses_the_shared_exact_destination_contract() {
    #[derive(serde::Deserialize)]
    struct Contract {
        version: u32,
        allowed_origins: Vec<String>,
        cases: Vec<Case>,
    }
    #[derive(serde::Deserialize)]
    struct Case {
        id: String,
        #[serde(default)]
        parses: bool,
        targets: Vec<String>,
        paths: Vec<String>,
        url: Option<String>,
    }
    let contract: Contract =
        serde_json::from_str(include_str!("../../../tests/fixtures/fetch-contract.json")).unwrap();
    assert_eq!(contract.version, 1);
    let policy = OriginPolicy::new(&contract.allowed_origins).unwrap();
    for case in contract.cases {
        let targets: Vec<_> = case.targets.iter().map(String::as_str).collect();
        let paths: Vec<_> = case.paths.iter().map(String::as_str).collect();
        let result = FetchTarget::from_wire(&targets, &paths);
        assert_eq!(result.is_ok(), case.parses, "syntax case {}", case.id);
        assert_eq!(
            result.as_ref().is_ok_and(|target| policy.allows(target)),
            case.url.is_some(),
            "approval case {}",
            case.id
        );
        if let Some(expected) = case.url {
            assert_eq!(result.unwrap().url(), expected, "URL case {}", case.id);
        }
    }
}

#[tokio::test]
async fn streams_upload_and_passes_origin_redirect_through() {
    let (seen_tx, seen_rx) = oneshot::channel();
    let (first_request_chunk_tx, first_request_chunk_rx) = oneshot::channel();
    let (response_tx, response_rx) = mpsc::channel::<Result<Frame<Bytes>, io::Error>>(4);
    let (relay, task) = server(move |request| {
        let seen_tx = seen_tx;
        let first_request_chunk_tx = first_request_chunk_tx;
        async move {
            let details = (
                request.method().clone(),
                request.uri().to_string(),
                request.headers().clone(),
            );
            let mut body = request.into_body();
            let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
            let _ = first_request_chunk_tx.send(first);
            let _ = seen_tx.send(details);
            let body_stream = stream::unfold(response_rx, |mut rx| async move {
                rx.recv().await.map(|frame| (frame, rx))
            });
            let mut response = Response::new(boxed(StreamBody::new(body_stream)));
            *response.status_mut() = StatusCode::FOUND;
            response.headers_mut().insert(
                "location",
                HeaderValue::from_static("https://elsewhere.example/"),
            );
            response
        }
    })
    .await;

    let client = client(&endpoint(relay), WAIT);
    let (upload_tx, upload_rx) = mpsc::channel::<Result<Frame<Bytes>, io::Error>>(2);
    upload_tx
        .send(Ok(Frame::data(Bytes::from_static(b"chunk-one"))))
        .await
        .unwrap();
    let upload = stream::unfold(upload_rx, |mut rx| async move {
        rx.recv().await.map(|frame| (frame, rx))
    });
    let mut headers = HeaderMap::new();
    headers.insert("authorization", HeaderValue::from_static("origin-token"));
    headers.insert("x-relay-auth", HeaderValue::from_static("caller-forgery"));
    headers.insert(
        "x-relay-target",
        HeaderValue::from_static("https://evil.example"),
    );
    headers.insert("x-relay-error", HeaderValue::from_static("upstream"));
    headers.insert("x-forwarded-for", HeaderValue::from_static("192.0.2.1"));
    headers.insert("connection", HeaderValue::from_static("x-drop, keep-alive"));
    headers.insert("x-drop", HeaderValue::from_static("removed"));
    headers.insert("x-end-to-end", HeaderValue::from_static("kept"));
    headers.insert("host", HeaderValue::from_static("evil.example"));
    headers.insert("content-length", HeaderValue::from_static("999"));
    headers.insert("transfer-encoding", HeaderValue::from_static("identity"));
    response_tx
        .send(Ok(Frame::data(Bytes::from_static(b"first-response"))))
        .await
        .unwrap();
    let mut response = client
        .send(FetchRequest::new(
            Method::POST,
            target(),
            headers,
            StreamBody::new(upload),
        ))
        .await
        .unwrap();

    let (method, uri, headers) = seen_rx.await.unwrap();
    assert_eq!(method, Method::POST);
    assert_eq!(uri, "/base/fetch");
    assert_eq!(
        first_request_chunk_rx.await.unwrap(),
        Bytes::from_static(b"chunk-one"),
        "the first upload chunk is forwarded before the upload completes"
    );
    assert_eq!(headers["x-relay-target"], "https://api.example");
    assert_eq!(headers["x-relay-path"], "/v1?q=a%20b&q=2");
    assert_eq!(headers["x-relay-auth"], "synthetic-token");
    assert_eq!(headers["authorization"], "origin-token");
    assert_eq!(headers["x-end-to-end"], "kept");
    assert!(headers["host"].to_str().unwrap().starts_with("127.0.0.1:"));
    assert_eq!(headers["transfer-encoding"], "chunked");
    assert!(!headers.contains_key("content-length"));
    assert!(!headers.contains_key("x-drop"));
    assert!(!headers.contains_key("connection"));
    assert!(!headers.contains_key("x-relay-error"));
    assert!(!headers.contains_key("x-forwarded-for"));

    assert_eq!(response.status, StatusCode::FOUND);
    assert_eq!(response.headers["location"], "https://elsewhere.example/");
    assert_eq!(
        response
            .body
            .frame()
            .await
            .unwrap()
            .unwrap()
            .into_data()
            .unwrap(),
        Bytes::from_static(b"first-response")
    );
    assert!(
        timeout(Duration::from_millis(50), response.body.frame())
            .await
            .is_err(),
        "the second response chunk is not ready before it is produced"
    );
    response_tx
        .send(Ok(Frame::data(Bytes::from_static(b"second-response"))))
        .await
        .unwrap();
    assert_eq!(
        response
            .body
            .frame()
            .await
            .unwrap()
            .unwrap()
            .into_data()
            .unwrap(),
        Bytes::from_static(b"second-response")
    );
    drop(response_tx);
    assert!(response.body.frame().await.is_none());
    drop(upload_tx);
    task.abort();
}

#[tokio::test]
async fn basic_auth_is_injected_without_forwarding_caller_credentials() {
    let (seen_tx, seen_rx) = oneshot::channel();
    let (relay, task) = server(move |request| {
        let seen_tx = seen_tx;
        async move {
            let _ = seen_tx.send(request.headers().clone());
            Response::builder()
                .status(StatusCode::NO_CONTENT)
                .body(boxed(Full::new(Bytes::new())))
                .unwrap()
        }
    })
    .await;
    let mut endpoint = endpoint(relay);
    endpoint.auth = EndpointAuth::Basic {
        user: "fixture".into(),
        pass: "synthetic".into(),
    };
    let client = client(&endpoint, WAIT);
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::PROXY_AUTHORIZATION,
        HeaderValue::from_static("Basic caller-forgery"),
    );
    let response = client
        .send(FetchRequest::new(
            Method::GET,
            target(),
            headers,
            Full::new(Bytes::new()),
        ))
        .await
        .unwrap();
    assert_eq!(response.status, StatusCode::NO_CONTENT);
    let headers = seen_rx.await.unwrap();
    assert_eq!(
        headers[http::header::PROXY_AUTHORIZATION],
        format!("Basic {}", BASE64.encode("fixture:synthetic"))
    );
    assert!(!headers.contains_key("x-relay-auth"));
    task.abort();
}

#[tokio::test]
async fn head_is_forwarded_as_an_origin_request() {
    let (seen_tx, seen_rx) = oneshot::channel();
    let (relay, task) = server(move |request| {
        let seen_tx = seen_tx;
        async move {
            let _ = seen_tx.send((request.method().clone(), request.uri().to_string()));
            Response::builder()
                .status(StatusCode::OK)
                .header("x-origin", "kept")
                .body(boxed(Full::new(Bytes::from_static(b"not-for-head"))))
                .unwrap()
        }
    })
    .await;
    let client = client(&endpoint(relay), WAIT);
    let mut response = client
        .send(FetchRequest::new(
            Method::HEAD,
            target(),
            HeaderMap::new(),
            Full::new(Bytes::new()),
        ))
        .await
        .unwrap();
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.headers["x-origin"], "kept");
    assert!(response.body.frame().await.is_none());
    assert_eq!(
        seen_rx.await.unwrap(),
        (Method::HEAD, "/base/fetch".to_owned())
    );
    task.abort();
}

#[tokio::test]
async fn wrong_trust_root_rejects_before_http_or_credentials() {
    let (called_tx, called_rx) = oneshot::channel();
    let (relay, task) = server(move |_request| {
        let called_tx = called_tx;
        async move {
            let _ = called_tx.send(());
            Response::builder()
                .status(StatusCode::NO_CONTENT)
                .body(boxed(Full::new(Bytes::new())))
                .unwrap()
        }
    })
    .await;
    let client = client_with_roots(&endpoint(relay), WAIT, rustls::RootCertStore::empty());
    let error = send_error(
        client
            .send(FetchRequest::new(
                Method::GET,
                target(),
                HeaderMap::new(),
                Full::new(Bytes::new()),
            ))
            .await,
    );
    assert!(
        matches!(error, SendError::PreDispatch(Error::Handshake(_))),
        "unexpected error: {error:?}"
    );
    assert!(
        timeout(WAIT, called_rx).await.unwrap().is_err(),
        "no HTTP request may arrive before peer TLS verification"
    );
    timeout(WAIT, task).await.unwrap().unwrap();
}

#[tokio::test]
async fn connection_refusal_is_a_typed_pre_dispatch_failure() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let client = client(&endpoint(format!("https://127.0.0.1:{port}")), WAIT);
    let error = send_error(
        client
            .send(FetchRequest::new(
                Method::GET,
                target(),
                HeaderMap::new(),
                Full::new(Bytes::new()),
            ))
            .await,
    );
    assert!(
        matches!(error, SendError::PreDispatch(Error::Io(_))),
        "unexpected error: {error:?}"
    );
}

#[tokio::test]
async fn post_dispatch_disconnect_is_terminal_even_for_get() {
    let RawServer {
        url,
        head_seen,
        task,
    } = raw_server(RawReply::Close).await;
    let client = client(&endpoint(url), WAIT);
    let send = tokio::spawn(async move {
        client
            .send(FetchRequest::new(
                Method::GET,
                target(),
                HeaderMap::new(),
                Full::new(Bytes::new()),
            ))
            .await
    });
    head_seen.await.unwrap();
    // The request head reached the relay; a failure now is ambiguous.
    let error = send_error(send.await.unwrap());
    assert!(
        matches!(error, SendError::Terminal(_)),
        "unexpected error: {error:?}"
    );
    timeout(WAIT, task).await.unwrap().unwrap();
}

#[tokio::test]
async fn reserved_relay_fault_classes_are_never_passed_as_origin_statuses() {
    for (class, expected) in [
        ("safety-unavailable", RelayFailure::SafetyUnavailable),
        ("upstream", RelayFailure::Upstream),
        ("destination", RelayFailure::Rejected),
        ("future-class", RelayFailure::Rejected),
    ] {
        let (relay, task) = server(move |_request| async move {
            Response::builder()
                .status(StatusCode::BAD_GATEWAY)
                .header("x-relay-error", class)
                .body(boxed(Full::new(Bytes::new())))
                .unwrap()
        })
        .await;
        let client = client(&endpoint(relay), WAIT);
        let error = send_error(
            client
                .send(FetchRequest::new(
                    Method::GET,
                    target(),
                    HeaderMap::new(),
                    Full::new(Bytes::new()),
                ))
                .await,
        );
        match error {
            SendError::RelayFailure(failure) => assert_eq!(failure, expected, "{class}"),
            other => panic!("{class} leaked as an origin result: {other:?}"),
        }
        task.abort();
    }
}

#[tokio::test]
async fn deadline_bounds_slow_setup_before_dispatch() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (accepted_tx, accepted_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = accepted_tx.send(());
        // Never answer the TLS handshake; wait for the client to give up.
        let mut chunk = [0u8; 1024];
        while stream.read(&mut chunk).await.is_ok_and(|read| read > 0) {}
    });
    let client = client(
        &endpoint(format!("https://127.0.0.1:{port}")),
        Duration::from_secs(1),
    );
    let send = tokio::spawn(async move {
        client
            .send(FetchRequest::new(
                Method::GET,
                target(),
                HeaderMap::new(),
                Full::new(Bytes::new()),
            ))
            .await
    });
    accepted_rx.await.unwrap();
    expire(Duration::from_secs(2)).await;
    let error = send_error(send.await.unwrap());
    assert!(
        matches!(error, SendError::PreDispatch(Error::Timeout)),
        "unexpected error: {error:?}"
    );
    timeout(WAIT, server).await.unwrap().unwrap();
}

#[tokio::test]
async fn deadline_bounds_stalled_upload_after_dispatch() {
    let (seen_tx, seen_rx) = oneshot::channel();
    let (relay, task) = server(move |_request| {
        let seen_tx = seen_tx;
        async move {
            let _ = seen_tx.send(());
            std::future::pending::<Response<ResponseBody>>().await
        }
    })
    .await;
    let client = client(&endpoint(relay), Duration::from_secs(1));
    let (upload_tx, upload_rx) = mpsc::channel::<Result<Frame<Bytes>, io::Error>>(1);
    let body = StreamBody::new(stream::unfold(upload_rx, |mut rx| async move {
        rx.recv().await.map(|frame| (frame, rx))
    }));
    let send = tokio::spawn(async move {
        client
            .send(FetchRequest::new(
                Method::POST,
                target(),
                HeaderMap::new(),
                body,
            ))
            .await
    });
    seen_rx.await.unwrap();
    expire(Duration::from_secs(2)).await;
    let error = send_error(send.await.unwrap());
    assert!(
        matches!(error, SendError::Terminal(Error::Timeout)),
        "unexpected error: {error:?}"
    );
    drop(upload_tx);
    task.abort();
}

#[tokio::test]
async fn deadline_bounds_delayed_response_headers() {
    let (seen_tx, seen_rx) = oneshot::channel();
    let (relay, task) = server(move |_request| {
        let seen_tx = seen_tx;
        async move {
            let _ = seen_tx.send(());
            std::future::pending::<Response<ResponseBody>>().await
        }
    })
    .await;
    let client = client(&endpoint(relay), Duration::from_secs(1));
    let send = tokio::spawn(async move {
        client
            .send(FetchRequest::new(
                Method::GET,
                target(),
                HeaderMap::new(),
                Full::new(Bytes::new()),
            ))
            .await
    });
    seen_rx.await.unwrap();
    expire(Duration::from_secs(2)).await;
    let error = send_error(send.await.unwrap());
    assert!(
        matches!(error, SendError::Terminal(Error::Timeout)),
        "unexpected error: {error:?}"
    );
    task.abort();
}

#[tokio::test]
async fn deadline_terminates_stalled_response_body_without_polling() {
    let (body_tx, body_rx) = mpsc::channel::<Result<Frame<Bytes>, io::Error>>(4);
    let (relay, task) = server(move |_request| async move {
        let body_stream = stream::unfold(body_rx, |mut rx| async move {
            rx.recv().await.map(|frame| (frame, rx))
        });
        Response::builder()
            .status(StatusCode::OK)
            .body(boxed(StreamBody::new(body_stream)))
            .unwrap()
    })
    .await;
    body_tx
        .send(Ok(Frame::data(Bytes::from_static(b"first"))))
        .await
        .unwrap();
    let client = client(&endpoint(relay), Duration::from_secs(1));
    let mut response = client
        .send(FetchRequest::new(
            Method::GET,
            target(),
            HeaderMap::new(),
            Full::new(Bytes::new()),
        ))
        .await
        .unwrap();
    assert_eq!(
        response
            .body
            .frame()
            .await
            .unwrap()
            .unwrap()
            .into_data()
            .unwrap(),
        Bytes::from_static(b"first")
    );
    // The caller stops polling while the absolute deadline passes.
    expire(Duration::from_secs(2)).await;
    let frame = response.body.frame().await;
    assert!(
        !matches!(frame, Some(Ok(_))),
        "no origin data may follow the deadline: {frame:?}"
    );
    timeout(WAIT, body_tx.closed())
        .await
        .expect("the relay connection and its response body are released");
    timeout(WAIT, task).await.unwrap().unwrap();
}

#[tokio::test]
async fn deadline_does_not_reset_for_trickled_response_data() {
    let (body_tx, body_rx) = mpsc::channel::<Result<Frame<Bytes>, io::Error>>(8);
    let (relay, task) = server(move |_request| async move {
        let body_stream = stream::unfold(body_rx, |mut rx| async move {
            rx.recv().await.map(|frame| (frame, rx))
        });
        Response::builder()
            .status(StatusCode::OK)
            .body(boxed(StreamBody::new(body_stream)))
            .unwrap()
    })
    .await;
    body_tx
        .send(Ok(Frame::data(Bytes::from_static(b"chunk-one"))))
        .await
        .unwrap();
    let client = client(&endpoint(relay), Duration::from_secs(2));
    let mut response = client
        .send(FetchRequest::new(
            Method::GET,
            target(),
            HeaderMap::new(),
            Full::new(Bytes::new()),
        ))
        .await
        .unwrap();
    assert_eq!(
        response
            .body
            .frame()
            .await
            .unwrap()
            .unwrap()
            .into_data()
            .unwrap(),
        Bytes::from_static(b"chunk-one")
    );

    // Trickle: data arriving mid-deadline is delivered, but the absolute
    // deadline still ends the stream instead of being renewed by each chunk.
    // This case keeps real time with wide margins: pausing the clock makes
    // tokio auto-advance to the deadline whenever the runtime goes idle, which
    // is exactly the race the other paused tests carefully avoid.
    tokio::time::sleep(Duration::from_millis(300)).await;
    body_tx
        .send(Ok(Frame::data(Bytes::from_static(b"chunk-two"))))
        .await
        .unwrap();
    assert_eq!(
        response
            .body
            .frame()
            .await
            .unwrap()
            .unwrap()
            .into_data()
            .unwrap(),
        Bytes::from_static(b"chunk-two"),
        "data arriving before the deadline is still delivered"
    );

    // The chunk arrived around 300ms; the original 2s deadline is still the
    // one that ends the stream, not a renewed 300ms + 2s. The bounded poll
    // below is what makes this non-vacuous: a renewed deadline would still be
    // pending inside the window and fail the expect, while the original
    // deadline has already aborted the exchange.
    tokio::time::sleep(Duration::from_millis(1600)).await;
    let frame = timeout(Duration::from_millis(250), response.body.frame())
        .await
        .expect("the deadline must not be renewed by the trickled chunk");
    assert!(
        !matches!(frame, Some(Ok(_))),
        "the deadline is absolute across trickled chunks: {frame:?}"
    );
    drop(body_tx);
    task.abort();
}

#[tokio::test]
async fn dropping_response_body_releases_the_connection() {
    let RawServer { url, task, .. } = raw_server(RawReply::Response(
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nfirst\r\n".to_vec(),
    ))
    .await;
    let client = client(&endpoint(url), WAIT);
    let mut response = client
        .send(FetchRequest::new(
            Method::GET,
            target(),
            HeaderMap::new(),
            Full::new(Bytes::new()),
        ))
        .await
        .unwrap();
    assert_eq!(
        response
            .body
            .frame()
            .await
            .unwrap()
            .unwrap()
            .into_data()
            .unwrap(),
        Bytes::from_static(b"first")
    );
    drop(response);
    assert!(
        timeout(WAIT, task).await.unwrap().unwrap(),
        "the relay observed the released connection"
    );
}

#[tokio::test]
async fn cancelling_dispatch_before_headers_releases_the_connection() {
    let RawServer {
        url,
        head_seen,
        task,
    } = raw_server(RawReply::Hold).await;
    let client = client(&endpoint(url), WAIT);
    let send = tokio::spawn(async move {
        client
            .send(FetchRequest::new(
                Method::GET,
                target(),
                HeaderMap::new(),
                Full::new(Bytes::new()),
            ))
            .await
    });
    head_seen.await.unwrap();
    send.abort();
    let _ = send.await;
    assert!(
        timeout(WAIT, task).await.unwrap().unwrap(),
        "cancelling the exchange closes the relay connection"
    );
}
