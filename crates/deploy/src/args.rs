//! `proxy-pool deploy <provider>`.

use crate::{DeployError, cloudflare, vercel};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    provider: Provider,
}

#[derive(clap::Subcommand)]
enum Provider {
    Cf(cloudflare::cli::Args),
    Vercel(vercel::cli::Args),
}

pub fn run(args: Args) -> Result<(), DeployError> {
    match args.provider {
        Provider::Cf(args) => cloudflare::cli::run(args),
        Provider::Vercel(args) => vercel::cli::run(args),
    }
}
