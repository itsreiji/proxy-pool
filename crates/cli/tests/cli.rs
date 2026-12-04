use std::{fs, process::Command};

fn proxy_pool() -> Command {
    Command::new(env!("CARGO_BIN_EXE_proxy-pool"))
}

#[test]
fn init_writes_0600_config_and_refuses_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");

    let output = proxy_pool()
        .args(["init", "--config"])
        .arg(&path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(path.exists());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    let second = proxy_pool()
        .args(["init", "--config"])
        .arg(&path)
        .output()
        .unwrap();
    assert!(!second.status.success(), "second init overwrote the config");

    let forced = proxy_pool()
        .args(["init", "--force", "--config"])
        .arg(&path)
        .output()
        .unwrap();
    assert!(
        forced.status.success(),
        "forced init failed: {}",
        String::from_utf8_lossy(&forced.stderr)
    );
}

#[test]
fn init_prints_credential_lines_by_shape() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");

    let output = proxy_pool()
        .args(["init", "--config"])
        .arg(&path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 4, "init should print exactly four lines");
    assert_eq!(lines[0], format!("config written to {}", path.display()));
    assert_credential_line(lines[1], "web login:  admin / ");
    assert_credential_line(lines[2], "proxy auth: proxy / ");
    assert_eq!(lines[3], "store these now: only hashes are saved.");
}

/// Checks `line` is `prefix` followed by 16 alphanumerics without ever
/// including the credential itself in a failure message.
fn assert_credential_line(line: &str, prefix: &str) {
    let Some(secret) = line.strip_prefix(prefix) else {
        panic!("line does not start with {prefix:?}");
    };
    assert!(
        secret.len() == 16 && secret.chars().all(|c| c.is_ascii_alphanumeric()),
        "credential after {prefix:?} is not 16 alphanumerics"
    );
}

#[test]
fn check_accepts_generated_config() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");

    let init = proxy_pool()
        .args(["init", "--config"])
        .arg(&path)
        .output()
        .unwrap();
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    let output = proxy_pool()
        .args(["check", "--config"])
        .arg(&path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "check failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("config OK"));
}

#[test]
fn check_prints_only_the_relay_host() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    fs::write(
        &path,
        "schema = 1\n\n[relay]\nenabled = true\nurl = \"https://relay.example\"\ntoken = \"test-token\"\n",
    )
    .unwrap();

    let output = proxy_pool()
        .args(["check", "--config"])
        .arg(&path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "check failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("relay: relay.example:443 (tunnel)"),
        "the relay host and port should be printed: {stdout}"
    );
    assert!(
        !stdout.contains("test-token"),
        "the relay token must never be printed"
    );
}

#[test]
fn check_prints_pool_counts_and_never_the_endpoint_token() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let token = "test-endpoint-token";
    fs::write(
        &path,
        format!(
            r#"schema = 1

[[endpoints]]
id = "ep_0123456789abcdef"
name = "primary"
endpoint = "https://relay.example"
capabilities = ["tunnel"]
auth = {{ type = "token", token = "{token}" }}

[[endpoints]]
id = "ep_fedcba9876543210"
name = "secondary"
endpoint = "https://relay2.example"
capabilities = ["tunnel"]
auth = {{ type = "token", token = "{token}" }}

[[pools]]
id = "pool_0123456789abcdef"
name = "default"
members = [{{ endpoint = "ep_0123456789abcdef" }}, {{ endpoint = "ep_fedcba9876543210" }}]

[[bindings]]
client = "*"
pool_ids = ["pool_0123456789abcdef"]

[[bindings]]
client = "http"
pool_ids = ["pool_0123456789abcdef"]

[[bindings]]
client = "socks5"
pool_ids = ["pool_0123456789abcdef"]
"#
        ),
    )
    .unwrap();

    let output = proxy_pool()
        .args(["check", "--config"])
        .arg(&path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "check failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    for expected in ["pool endpoints: 2", "pools: 1", "bindings: 3"] {
        assert!(
            stdout.lines().any(|line| line == expected),
            "missing {expected:?} in: {stdout}"
        );
    }
    assert!(
        !stdout.contains(token),
        "the endpoint token must never be printed"
    );
}

#[test]
fn check_rejects_broken_config() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    fs::write(&path, "schema = [").unwrap();

    let output = proxy_pool()
        .args(["check", "--config"])
        .arg(&path)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&path.display().to_string()) || stderr.contains("parse"),
        "stderr does not mention the path or the error: {stderr}"
    );
}

#[test]
fn run_without_config_fails_clearly() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing.toml");

    let output = proxy_pool()
        .args(["run", "--config"])
        .arg(&path)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("proxy-pool init"),
        "stderr does not point at `proxy-pool init`: {stderr}"
    );
}

#[test]
fn run_rejects_public_bind_override_without_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    fs::write(&path, "schema = 1\n\n[proxy]\nbind = \"127.0.0.1:0\"\n").unwrap();

    let output = proxy_pool()
        .args(["run", "--config"])
        .arg(&path)
        .args(["--bind", "0.0.0.0:0"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("not loopback") || stderr.contains("invalid config"),
        "stderr does not report the invalid bind: {stderr}"
    );
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("proxy listening"),
        "the proxy started despite the unauthenticated public bind"
    );
}
