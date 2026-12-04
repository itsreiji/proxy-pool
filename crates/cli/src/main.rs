mod check;
mod init;
mod run;

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use proxy_pool_cli::deploy;
use proxy_pool_core::config::Config;
use tracing_subscriber::EnvFilter;

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("{0}")]
    Message(String),
    #[error(transparent)]
    Core(#[from] proxy_pool_core::error::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

#[derive(Parser)]
#[command(
    name = "proxy-pool",
    version,
    about = "Local proxy with a pool of Cloudflare/Vercel relays"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Init(init::Args),
    Run(run::Args),
    Check(check::Args),
    Deploy(deploy::Args),
}

fn main() -> std::process::ExitCode {
    let cli = Cli::parse();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    let result = match cli.command {
        Command::Init(args) => init::run(args),
        Command::Run(args) => run::run(args),
        Command::Check(args) => check::run(args),
        Command::Deploy(args) => {
            deploy::run(args).map_err(|error| Error::Message(error.to_string()))
        }
    };
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("proxy-pool: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn resolve_config_path(config: Option<PathBuf>) -> Result<PathBuf, Error> {
    match config {
        Some(path) => Ok(path),
        None => Ok(Config::default_path()?),
    }
}
