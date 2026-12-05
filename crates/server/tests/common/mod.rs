//! Shared fixtures for the server integration tests.
//!
//! Every test works against a temporary config file and never touches a real
//! provider or deployment.

#![allow(dead_code)]

use std::path::PathBuf;

use proxy_pool_core::config::Config;
use proxy_pool_server::AppState;
use tempfile::TempDir;

/// A valid config whose web listener binds an ephemeral loopback port.
pub fn test_config() -> Config {
    let mut config = Config::default();
    config.web.bind = "127.0.0.1:0".parse().expect("a loopback address");
    config
}

/// Saves `config` into `dir` and returns the file path.
pub fn write_config(dir: &TempDir, config: &Config) -> PathBuf {
    let path = dir.path().join("config.toml");
    config.save(&path).expect("the test config saves");
    path
}

/// Builds a loaded [`AppState`] over a temporary config file.
///
/// The [`TempDir`] must stay alive for the duration of the test: dropping it
/// removes the config file.
pub fn test_state(config: Config) -> (TempDir, AppState) {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = write_config(&dir, &config);
    let state = AppState::load(path).expect("the test state loads");
    (dir, state)
}
