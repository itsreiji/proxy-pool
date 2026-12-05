use std::path::PathBuf;

use proxy_pool_core::config::Config;

use proxy_pool_cli::{Error, resolve_config_path};

#[derive(clap::Args)]
pub struct Args {
    /// Config file path
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
}

pub fn run(args: Args) -> Result<(), Error> {
    let path = resolve_config_path(args.config)?;
    let config = Config::load(&path)
        .map_err(|error| Error::Message(format!("{}: {error}", path.display())))?;

    println!("config OK: {}", path.display());
    if config.proxy.http {
        println!("http {}", config.proxy.bind);
    }
    if config.proxy.https {
        println!("https {}", config.proxy.bind);
    }
    if config.proxy.socks5 {
        println!("socks5 {}", config.proxy.bind);
    }
    println!("pool endpoints: {}", config.endpoints.len());
    println!("pools: {}", config.pools.len());
    println!("bindings: {}", config.bindings.len());
    println!("proxy bind: {}", config.proxy.bind);
    println!("web bind: {}", config.web.bind);
    if config.relay.enabled {
        // Only the endpoint host: the url may carry userinfo or a token-like
        // path, and this output is meant to be pasted into a bug report.
        match url::Url::parse(&config.relay.url) {
            Ok(url) => {
                let host = url.host().map(|host| host.to_string()).unwrap_or_default();
                match url.port_or_known_default() {
                    Some(port) => println!("relay: {host}:{port} (tunnel)"),
                    None => println!("relay: {host} (tunnel)"),
                }
            }
            Err(_) => println!("relay: invalid url (tunnel)"),
        }
    } else {
        println!("relay: disabled");
    }
    Ok(())
}
