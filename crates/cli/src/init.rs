use std::path::PathBuf;

use proxy_pool_core::{
    auth::hash_password,
    config::{Config, ProxyConfig, WebConfig},
};
use rand::{RngExt, distr::Alphanumeric};

use proxy_pool_cli::{Error, resolve_config_path};

#[derive(clap::Args)]
pub struct Args {
    /// Config file path
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
    /// Overwrite an existing config file
    #[arg(long)]
    force: bool,
}

pub fn run(args: Args) -> Result<(), Error> {
    let path = resolve_config_path(args.config)?;
    if path.exists() && !args.force {
        return Err(Error::Message(format!(
            "{} already exists; pass --force to overwrite",
            path.display()
        )));
    }

    let proxy_password = random_password(16);
    let web_password = random_password(16);
    let jwt_secret = random_hex(32);

    let proxy = ProxyConfig {
        password_hash: Some(hash_password(&proxy_password)?),
        ..ProxyConfig::default()
    };
    let web = WebConfig {
        password_hash: Some(hash_password(&web_password)?),
        jwt_secret: Some(jwt_secret),
        ..WebConfig::default()
    };
    let config = Config {
        web,
        proxy,
        ..Config::default()
    };
    config.save(&path)?;

    println!("config written to {}", path.display());
    println!("web login:  {} / {web_password}", config.web.username);
    println!("proxy auth: {} / {proxy_password}", config.proxy.username);
    println!("store these now: only hashes are saved.");
    Ok(())
}

fn random_password(len: usize) -> String {
    rand::rng()
        .sample_iter(Alphanumeric)
        .take(len)
        .map(char::from)
        .collect()
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::rng().fill(&mut buf[..]);
    buf.iter().map(|byte| format!("{byte:02x}")).collect()
}
