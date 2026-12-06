mod check;
mod init;

use std::sync::Arc;

use clap::{Parser, Subcommand};
use proxy_pool_cli::{deploy, logging, run};
use proxy_pool_core::observability::LogBuffer;
use tracing_subscriber::{EnvFilter, filter::LevelFilter, prelude::*};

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
    let logs = Arc::new(LogBuffer::new());
    let env = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_filter(env),
        )
        .with(logging::BufferLayer::new(Arc::clone(&logs)).with_filter(LevelFilter::DEBUG))
        .init();
    let result = match cli.command {
        Command::Init(args) => init::run(args),
        Command::Run(args) => run::run(args, logs),
        Command::Check(args) => check::run(args),
        Command::Deploy(args) => {
            deploy::run(args).map_err(|error| proxy_pool_cli::Error::Message(error.to_string()))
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
