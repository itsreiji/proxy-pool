//! End-to-end check with a real HTTP client: curl through the proxy in both
//! absolute-form and forced-CONNECT modes.

mod common;

use std::{net::SocketAddr, process::Output};

use common::{start_proxy, start_upstream};
use proxy_pool_core::{auth::hash_password, config::ProxyConfig};
use tokio::process::Command;

/// Test-only credential. It is never printed: assertion messages redact it.
const PASSWORD: &str = "secret";

async fn curl(proxy: SocketAddr, upstream: SocketAddr, force_connect: bool) -> Output {
    let mut command = Command::new("curl");
    command
        // curl bypasses the proxy for localhost unless the no-proxy list is
        // explicitly cleared.
        .args(["--noproxy", ""])
        .args(["--silent", "--show-error"])
        .args(["--max-time", "15"])
        .arg("--proxy")
        .arg(format!("http://user:{PASSWORD}@{proxy}"));
    if force_connect {
        command.arg("-p");
    }
    command
        .arg(format!("http://{upstream}/hello"))
        .output()
        .await
        .expect("curl should run")
}

fn assert_hello(output: Output) {
    let stderr = String::from_utf8_lossy(&output.stderr).replace(PASSWORD, "<redacted>");
    assert!(
        output.status.success(),
        "curl failed with {}: {stderr}",
        output.status
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "hello",
        "unexpected curl body (stderr: {stderr})"
    );
}

#[tokio::test]
async fn curl_absolute_form_and_connect() {
    if Command::new("curl")
        .arg("--version")
        .output()
        .await
        .is_err()
    {
        println!("skipping curl_absolute_form_and_connect: curl is not installed");
        return;
    }

    let (upstream, _upstream_task) = start_upstream().await;
    let cfg = ProxyConfig {
        username: "user".into(),
        password_hash: Some(hash_password(PASSWORD).expect("hash the test password")),
        ..ProxyConfig::default()
    };
    let (proxy, _proxy_task) = start_proxy(cfg).await;

    assert_hello(curl(proxy, upstream, false).await);
    assert_hello(curl(proxy, upstream, true).await);
}
