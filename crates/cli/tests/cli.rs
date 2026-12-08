use std::{
    fs,
    process::{Command, Stdio},
};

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
fn init_honors_the_initial_login_and_jwt_token_from_env() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let password = "test-initial-password";
    let jwt = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    let output = proxy_pool()
        .args(["init", "--config"])
        .arg(&path)
        .env("INITIAL_USER", "operator")
        .env("INITIAL_PASS", password)
        .env("JWT_TOKEN", jwt)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert!(
        lines[1].starts_with("web login:  operator / "),
        "the initial user is used"
    );

    let config = fs::read_to_string(&path).unwrap();
    assert!(config.contains("username = \"operator\""));
    assert!(config.contains(&format!("jwt_secret = \"{jwt}\"")));
    assert!(config.contains("password_hash = \""));
    assert!(
        !config.contains(password),
        "the initial password is stored as a hash only"
    );
}

#[test]
fn init_honors_the_proxy_credentials_from_env() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let password = "test-proxy-password";

    let output = proxy_pool()
        .args(["init", "--config"])
        .arg(&path)
        .env("PROXY_USER", "edge")
        .env("PROXY_PASS", password)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert!(
        lines[2].starts_with("proxy auth: edge / "),
        "the proxy user is used"
    );

    let config = fs::read_to_string(&path).unwrap();
    assert!(config.contains("username = \"edge\""));
    assert!(
        !config.contains(password),
        "the proxy password is stored as a hash only"
    );
}

#[test]
fn init_rejects_a_short_jwt_token_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");

    let output = proxy_pool()
        .args(["init", "--config"])
        .arg(&path)
        .env("JWT_TOKEN", "short")
        .output()
        .unwrap();
    assert!(!output.status.success(), "a short JWT token is rejected");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("JWT_TOKEN"),
        "the error names the variable"
    );
    assert!(!path.exists(), "nothing is written");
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
fn deploy_vercel_help_lists_required_flags_and_no_token_argument() {
    let output = proxy_pool()
        .args(["deploy", "vercel", "--help"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "help failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    for flag in ["--project", "--origin", "--config"] {
        assert!(stdout.contains(flag), "missing {flag} in: {stdout}");
    }
    assert!(
        !stdout.contains("--token <"),
        "the provider token must not be accepted on argv: {stdout}"
    );
}

#[test]
fn deploy_vercel_rejects_a_non_https_origin_before_reading_a_token() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");

    let output = proxy_pool()
        .env_remove("VERCEL_TOKEN")
        .stdin(Stdio::null())
        .args(["deploy", "vercel", "--config"])
        .arg(&path)
        .args(["--project", "demo", "--origin", "http://api.example"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("origin") || stderr.contains("https"),
        "stderr does not report the origin: {stderr}"
    );
    assert!(
        !stderr.contains("token"),
        "origin validation must happen before token input: {stderr}"
    );
}

#[test]
fn deploy_vercel_without_a_provider_token_fails_without_network() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");

    let output = proxy_pool()
        .env_remove("VERCEL_TOKEN")
        .stdin(Stdio::null())
        .args(["deploy", "vercel", "--config"])
        .arg(&path)
        .args(["--project", "demo", "--origin", "https://api.example"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("VERCEL_TOKEN") || stderr.contains("access token"),
        "stderr does not explain the missing token: {stderr}"
    );
}

#[test]
fn deploy_vercel_reads_the_token_from_stdin_without_echoing_it() {
    use std::io::Write;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing.toml");
    let token = "synthetic-provider-token-value";

    let mut child = proxy_pool()
        .env_remove("VERCEL_TOKEN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .args(["deploy", "vercel", "--config"])
        .arg(&path)
        .args(["--project", "demo", "--origin", "https://api.example"])
        .arg("--token-stdin")
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{token}\n").as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stdout.contains(token) && !stderr.contains(token),
        "the provider token must never be printed"
    );
    assert!(
        stderr.contains("cannot load local config") || stderr.contains("cannot read"),
        "the run stops at the missing config before any provider call: {stderr}"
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

const CF_ACCOUNT: &str = "0123456789abcdef0123456789abcdef";

#[test]
fn deploy_cf_help_lists_flags_and_no_token_argument() {
    let output = proxy_pool()
        .args(["deploy", "cf", "--help"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "help failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    for flag in [
        "--account",
        "--worker",
        "--kind",
        "--origin",
        "--endpoint-name",
        "--config",
        "--token-stdin",
    ] {
        assert!(stdout.contains(flag), "missing {flag} in: {stdout}");
    }
    assert!(
        !stdout.contains("--token <"),
        "the provider token must not be accepted on argv: {stdout}"
    );
}

#[test]
fn deploy_cf_rejects_a_tunnel_origin_before_reading_a_token() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");

    let output = proxy_pool()
        .env_remove("CLOUDFLARE_API_TOKEN")
        .stdin(Stdio::null())
        .args(["deploy", "cf", "--config"])
        .arg(&path)
        .args(["--account", CF_ACCOUNT, "--worker", "relay"])
        .args(["--origin", "https://api.example"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("origin") || stderr.contains("https"),
        "stderr does not report the origin: {stderr}"
    );
    assert!(
        !stderr.contains("token"),
        "origin validation must happen before token input: {stderr}"
    );
}

#[test]
fn deploy_cf_fetch_requires_an_origin_before_reading_a_token() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");

    let output = proxy_pool()
        .env_remove("CLOUDFLARE_API_TOKEN")
        .stdin(Stdio::null())
        .args(["deploy", "cf", "--config"])
        .arg(&path)
        .args([
            "--account",
            CF_ACCOUNT,
            "--worker",
            "relay",
            "--kind",
            "fetch",
        ])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("origin") || stderr.contains("https"),
        "stderr does not report the missing origin: {stderr}"
    );
    assert!(
        !stderr.contains("token"),
        "origin validation must happen before token input: {stderr}"
    );
}

#[test]
fn deploy_cf_without_a_provider_token_fails_without_network() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");

    let output = proxy_pool()
        .env_remove("CLOUDFLARE_API_TOKEN")
        .stdin(Stdio::null())
        .args(["deploy", "cf", "--config"])
        .arg(&path)
        .args(["--account", CF_ACCOUNT, "--worker", "relay"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("CLOUDFLARE_API_TOKEN") || stderr.contains("API token"),
        "stderr does not explain the missing token: {stderr}"
    );
}

#[test]
fn deploy_cf_reads_the_token_from_stdin_without_echoing_it() {
    use std::io::Write;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing.toml");
    let token = "synthetic-cloudflare-provider-token-value";

    let mut child = proxy_pool()
        .env_remove("CLOUDFLARE_API_TOKEN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .args(["deploy", "cf", "--config"])
        .arg(&path)
        .args(["--account", CF_ACCOUNT, "--worker", "relay"])
        .arg("--token-stdin")
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{token}\n").as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stdout.contains(token) && !stderr.contains(token),
        "the provider token must never be printed"
    );
    assert!(
        stderr.contains("cannot load local config") || stderr.contains("cannot read"),
        "the run stops at the missing config before any provider call: {stderr}"
    );
}
