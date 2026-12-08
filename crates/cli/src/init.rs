use std::path::PathBuf;

use proxy_pool_core::{
    auth::hash_password,
    config::{Config, ProxyConfig, WebConfig},
};
use rand::{RngExt, distr::Alphanumeric};

use proxy_pool_cli::{Error, resolve_config_path};

/// Environment overrides for the generated credentials. An empty value counts
/// as unset, and each variable is applied independently.
const JWT_TOKEN_ENV: &str = "JWT_TOKEN";
const INITIAL_USER_ENV: &str = "INITIAL_USER";
const INITIAL_PASS_ENV: &str = "INITIAL_PASS";
const PROXY_USER_ENV: &str = "PROXY_USER";
const PROXY_PASS_ENV: &str = "PROXY_PASS";

/// A shorter token weakens the HS256 session signatures.
const MIN_JWT_TOKEN_LEN: usize = 32;

/// Writes a new config. `JWT_TOKEN`, `INITIAL_USER` and `INITIAL_PASS` in the
/// environment replace the generated web session secret and web login, and
/// `PROXY_USER` and `PROXY_PASS` replace the generated proxy credentials.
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

    let proxy_password = env_value(PROXY_PASS_ENV).unwrap_or_else(|| random_password(16));
    let proxy_username =
        env_value(PROXY_USER_ENV).unwrap_or_else(|| ProxyConfig::default().username);
    let web_password = env_value(INITIAL_PASS_ENV).unwrap_or_else(|| random_password(16));
    let jwt_secret = match env_value(JWT_TOKEN_ENV) {
        Some(token) => {
            if token.chars().count() < MIN_JWT_TOKEN_LEN {
                return Err(Error::Message(format!(
                    "{JWT_TOKEN_ENV} must be at least {MIN_JWT_TOKEN_LEN} characters"
                )));
            }
            token
        }
        None => random_hex(32),
    };
    let web_username = env_value(INITIAL_USER_ENV).unwrap_or_else(|| WebConfig::default().username);

    let proxy = ProxyConfig {
        username: proxy_username,
        password_hash: Some(hash_password(&proxy_password)?),
        ..ProxyConfig::default()
    };
    let web = WebConfig {
        username: web_username,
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

fn env_value(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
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
