//! The proxy-pool command library: the deploy command and the `run` wiring,
//! which the binary and the integration tests share.

use std::path::PathBuf;

use proxy_pool_core::config::Config;

pub mod deploy;
pub mod logging;
pub mod run;

/// A CLI failure, printed by the binary as `proxy-pool: <error>`.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Message(String),
    #[error(transparent)]
    Core(#[from] proxy_pool_core::error::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// The config path from `--config`, or the platform default.
pub fn resolve_config_path(config: Option<PathBuf>) -> Result<PathBuf, Error> {
    match config {
        Some(path) => Ok(path),
        None => Ok(Config::default_path()?),
    }
}
