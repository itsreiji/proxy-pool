//! `proxy-pool deploy <provider>`.

use crate::deploy::{DeployError, vercel};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    provider: Provider,
}

#[derive(clap::Subcommand)]
enum Provider {
    Vercel(vercel::cli::Args),
}

pub fn run(args: Args) -> Result<(), DeployError> {
    match args.provider {
        Provider::Vercel(args) => vercel::cli::run(args),
    }
}
