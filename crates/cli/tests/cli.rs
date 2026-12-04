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
