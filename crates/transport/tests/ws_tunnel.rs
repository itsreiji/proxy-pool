mod common;

use std::time::Duration;

use common::{Behavior, FakeWorker, WorkerConfig, endpoint, start_echo, start_worker};
use proxy_pool_transport::{Error, WsTunnel, tunnel_url};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::timeout,
};

const WAIT: Duration = Duration::from_secs(10);

/// The fake worker's SSRF override: the bridge target is a local echo, so the
/// harness bypasses the Worker's public-target guard for tests only.
async fn worker_with(behavior: Behavior) -> FakeWorker {
    start_worker(WorkerConfig {
        behavior,
        ..WorkerConfig::default()
    })
    .await
}

async fn open(worker: &FakeWorker) -> proxy_pool_transport::Tunnel {
    let cfg = endpoint(worker.addr, common::TOKEN, 2000);
    WsTunnel::open(&cfg, "echo.test", 80)
        .await
        .expect("tunnel opens")
}

#[test]
fn tunnel_url_normalizes() {
    assert_eq!(
        tunnel_url("https://w.example").unwrap().as_str(),
        "wss://w.example/tunnel"
    );
    assert_eq!(
        tunnel_url("http://w.example:8787").unwrap().as_str(),
        "ws://w.example:8787/tunnel"
    );
    assert_eq!(
        tunnel_url("wss://w.example/x").unwrap().as_str(),
        "wss://w.example/x"
    );
    assert_eq!(
        tunnel_url("ws://w.example/").unwrap().as_str(),
        "ws://w.example/tunnel"
    );
    assert!(matches!(
        tunnel_url("https://user:secret@w.example"),
        Err(Error::InvalidUrl)
    ));
    assert!(matches!(
        tunnel_url("https://w.example?q=1"),
        Err(Error::InvalidUrl)
    ));
    assert!(matches!(
        tunnel_url("https://w.example#frag"),
        Err(Error::InvalidUrl)
    ));
    assert!(matches!(
        tunnel_url("ftp://w.example"),
        Err(Error::InvalidUrl)
    ));
    assert!(matches!(tunnel_url("not a url"), Err(Error::InvalidUrl)));
    assert!(matches!(tunnel_url("https://"), Err(Error::InvalidUrl)));
}

#[tokio::test]
async fn opens_and_echoes() {
    fn assert_send<T: Send>() {}
    assert_send::<proxy_pool_transport::Tunnel>();

    let echo = start_echo().await;
    let worker = worker_with(Behavior::Bridge(echo)).await;

    let mut tunnel = open(&worker).await;
    tunnel.write_all(b"ping").await.expect("write");
    tunnel.flush().await.expect("flush");

    let mut buf = [0u8; 4];
    timeout(WAIT, tunnel.read_exact(&mut buf))
        .await
        .expect("read times out")
        .expect("read");
    assert_eq!(&buf, b"ping");

    let sent = timeout(WAIT, worker.handshake)
        .await
        .expect("handshake captured")
        .expect("handshake channel");
    assert_eq!(sent["version"], 1);
    assert_eq!(sent["host"], "echo.test");
    assert_eq!(sent["port"], 80);
    let nonce = sent["nonce"].as_str().expect("nonce is a string");
    assert!(!nonce.is_empty());
    assert!(nonce.chars().all(|c| c.is_ascii_hexdigit()));
}

#[tokio::test]
async fn wrong_token_is_rejected() {
    let worker = worker_with(Behavior::Silent).await;
    let cfg = endpoint(worker.addr, "wrong-token", 2000);
    let result = WsTunnel::open(&cfg, "echo.test", 80).await;
    assert!(
        matches!(result, Err(Error::WebSocket(_)) | Err(Error::Handshake(_))),
        "wrong token should be rejected"
    );
}

#[tokio::test]
async fn basic_auth_is_sent_when_configured() {
    let echo = start_echo().await;
    let worker = start_worker(WorkerConfig {
        token: String::new(),
        basic: Some(("user".to_string(), "pass".to_string())),
        behavior: Behavior::Bridge(echo),
    })
    .await;
    let mut cfg = endpoint(worker.addr, "", 2000);
    cfg.username = "user".to_string();
    cfg.password = "pass".to_string();

    let mut tunnel = WsTunnel::open(&cfg, "echo.test", 80)
        .await
        .expect("basic auth tunnel opens");
    tunnel.write_all(b"ping").await.expect("write");
    tunnel.flush().await.expect("flush");
    let mut buf = [0u8; 4];
    timeout(WAIT, tunnel.read_exact(&mut buf))
        .await
        .expect("read times out")
        .expect("read");
    assert_eq!(&buf, b"ping");
}

#[tokio::test]
async fn version_mismatch_is_clear() {
    let worker = worker_with(Behavior::RejectVersion {
        detail: Some("client 2, worker 1".to_string()),
    })
    .await;
    let cfg = endpoint(worker.addr, common::TOKEN, 2000);
    let err = match WsTunnel::open(&cfg, "echo.test", 80).await {
        Ok(_) => panic!("expected a version mismatch"),
        Err(err) => err,
    };
    match &err {
        Error::VersionMismatch { client, worker } => {
            assert_eq!(*client, 1);
            assert_eq!(worker, "client 2, worker 1");
            let message = err.to_string();
            assert!(message.contains('1'), "message names the client version");
            assert!(
                message.contains("worker 1"),
                "message names the worker version"
            );
        }
        other => panic!("expected VersionMismatch, got {other:?}"),
    }
}

#[tokio::test]
async fn target_rejected_is_reported() {
    let worker = worker_with(Behavior::RejectTarget).await;
    let cfg = endpoint(worker.addr, common::TOKEN, 2000);
    let err = match WsTunnel::open(&cfg, "echo.test", 80).await {
        Ok(_) => panic!("expected the target to be rejected"),
        Err(err) => err,
    };
    assert!(matches!(err, Error::TargetRejected(_)), "got {err:?}");
}

#[tokio::test]
async fn handshake_timeout() {
    let worker = worker_with(Behavior::Silent).await;
    let cfg = endpoint(worker.addr, common::TOKEN, 200);
    let err = match WsTunnel::open(&cfg, "echo.test", 80).await {
        Ok(_) => panic!("expected a handshake timeout"),
        Err(err) => err,
    };
    assert!(matches!(err, Error::Timeout), "got {err:?}");
}

#[tokio::test]
async fn streams_large_payload_without_buffering() {
    let echo = start_echo().await;
    let worker = worker_with(Behavior::Bridge(echo)).await;
    let tunnel = open(&worker).await;

    const TOTAL: usize = 2 * 1024 * 1024;
    const CHUNK: usize = 16 * 1024;
    let payload: Vec<u8> = (0..TOTAL).map(|i| (i % 251) as u8).collect();

    let (mut reader, mut writer) = tokio::io::split(tunnel);
    let expected = payload.clone();
    let read_task = tokio::spawn(async move {
        let mut got = vec![0u8; expected.len()];
        timeout(WAIT, reader.read_exact(&mut got))
            .await
            .expect("read times out")
            .expect("read all");
        assert_eq!(got, expected, "echoed payload matches");
    });

    for chunk in payload.chunks(CHUNK) {
        writer.write_all(chunk).await.expect("write chunk");
    }
    writer.flush().await.expect("flush");
    read_task.await.expect("read task");
}

#[tokio::test]
async fn partial_reads_return_frame_remainder() {
    let frame = vec![7u8; 100];
    let worker = worker_with(Behavior::SendFrame(frame.clone())).await;
    let mut tunnel = open(&worker).await;

    let mut buf = [0u8; 10];
    for index in 0..10 {
        let n = timeout(WAIT, tunnel.read(&mut buf))
            .await
            .expect("read times out")
            .expect("read");
        assert_eq!(n, 10, "read {index} returns a 10-byte slice");
        assert_eq!(buf, [7u8; 10], "read {index} keeps frame order");
    }
    let n = timeout(WAIT, tunnel.read(&mut buf))
        .await
        .expect("read times out")
        .expect("read");
    assert_eq!(n, 0, "frame exhausted, then EOF");
}
